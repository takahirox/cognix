//! Lightpanda has only a private CDP listener. Cognix performs each permitted
//! GET itself, without forwarding browser headers or opening a TLS tunnel.
use super::{ACCESS_CHALLENGE, Engine, google};
use crate::{
    Cancellation,
    commands::{self, CapturedGet, PreparedCommand},
    network::{Fetch, MAX_BROKER_BODY, MAX_BROKER_OUTPUT},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    thread,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket, client::client_with_config, protocol::WebSocketConfig};

pub(crate) const MAX_REQUESTS: usize = 16;
const MAX_CDP_INPUT: usize = MAX_BROKER_OUTPUT * 4 / 3 + 4096;
const CONTROL_TICK: Duration = Duration::from_millis(20);
const SETTLE_TIME: Duration = Duration::from_millis(500);
const UNSUPPORTED: &str = "Lightpanda could not establish isolated request interception";
const CONTROL_ERROR: &str =
    "Lightpanda could not render the Google search within the action limits";

struct ControlStream {
    socket: UnixStream,
    deadline: Instant,
    cancel: Cancellation,
}

impl ControlStream {
    fn active(&self) -> io::Result<()> {
        if self.cancel.is_canceled() || Instant::now() >= self.deadline {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }
}

impl Read for ControlStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.active()?;
        self.socket.read(bytes)
    }
}

impl Write for ControlStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.active()?;
        self.socket.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.active()?;
        self.socket.flush()
    }
}

struct Cdp {
    socket: WebSocket<ControlStream>,
    next_id: u32,
    session: Option<String>,
}

impl Cdp {
    fn send(&mut self, method: &str, params: Value) -> Result<u32, &'static str> {
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({"id":id,"method":method,"params":params});
        if let Some(session) = &self.session {
            message["sessionId"] = json!(session);
        }
        self.socket
            .send(Message::Text(message.to_string().into()))
            .map_err(|_| CONTROL_ERROR)?;
        Ok(id)
    }

    fn read(&mut self) -> Result<Option<Value>, &'static str> {
        self.socket.get_ref().active().map_err(|_| CONTROL_ERROR)?;
        match self.socket.read() {
            Ok(Message::Text(text)) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|_| CONTROL_ERROR),
            Ok(Message::Ping(_) | Message::Pong(_)) => Ok(None),
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            _ => Err(CONTROL_ERROR),
        }
    }

    fn setup(&mut self, method: &str, params: Value) -> Result<Value, &'static str> {
        let id = self.send(method, params).map_err(|_| UNSUPPORTED)?;
        loop {
            if let Some(message) = self.read().map_err(|_| UNSUPPORTED)?
                && message["id"] == id
            {
                return message.get("result").cloned().ok_or(UNSUPPORTED);
            }
        }
    }

    fn block(&mut self, request_id: &str) -> Result<(), &'static str> {
        self.send(
            "Fetch.failRequest",
            json!({"requestId":request_id,"errorReason":"BlockedByClient"}),
        )?;
        Ok(())
    }
}

type SearchResult = (Value, Option<&'static str>);

struct Search<'a> {
    initial: &'a Fetch,
    origin: String,
    deadline: Instant,
    sent: usize,
    remaining_bytes: usize,
    document_status: Option<u16>,
    next_document: Option<String>,
}

impl Search<'_> {
    fn failure(&self, reason: &str, status: Option<u16>) -> Value {
        let mut result = json!({"status":"failed","executed":self.sent != 0,"error":reason});
        if let Some(status) = status.or(self.document_status) {
            result["http_status"] = json!(status);
        }
        result
    }

    fn respond(
        &mut self,
        cdp: &mut Cdp,
        event: &Value,
        get: &mut impl FnMut(&Fetch, &Cancellation, Duration) -> Result<CapturedGet, String>,
    ) -> Result<Option<SearchResult>, &'static str> {
        if event["sessionId"].as_str() != cdp.session.as_deref() {
            return Err(CONTROL_ERROR);
        }
        let params = &event["params"];
        let request_id = params["requestId"].as_str().ok_or(CONTROL_ERROR)?;
        let request = &params["request"];
        let Some(fetch) = request["url"]
            .as_str()
            .and_then(|url| Fetch::parse(url).ok())
        else {
            cdp.block(request_id)?;
            return Ok(None);
        };
        if google::is_challenge_redirect(&fetch) {
            return Ok(Some((
                self.failure(ACCESS_CHALLENGE, None),
                Some(ACCESS_CHALLENGE),
            )));
        }
        let document = params["resourceType"] == "Document";
        if !fetch.is_https()
            || fetch.origin() != self.origin
            || request["method"] != "GET"
            || request["hasPostData"] == true
            || request.get("postData").is_some()
            || (self.sent == 0 && !document)
            || (document && self.next_document.as_deref() != Some(fetch.url()))
        {
            cdp.block(request_id)?;
            return Ok(None);
        }
        if self.sent == MAX_REQUESTS || self.remaining_bytes == 0 {
            return Ok(Some((
                self.failure("Google search reached its request or response limit", None),
                None,
            )));
        }
        cdp.socket.get_ref().active().map_err(|_| CONTROL_ERROR)?;
        self.sent += 1;
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        let captured = match get(&fetch, &cdp.socket.get_ref().cancel, remaining) {
            Ok(captured) => captured,
            Err(error) => return Ok(Some((self.failure(&error, None), None))),
        };
        let Some(reply) = captured.reply else {
            let result = if let Some(response) = captured.incomplete
                && let Some(reason) = Engine::Google.incomplete_response_restriction(
                    response.status,
                    response.location.as_ref(),
                    &response.body_prefix,
                ) {
                (self.failure(reason, Some(response.status)), Some(reason))
            } else {
                (
                    self.failure(
                        "Could not complete the scoped Google GET within the action limits",
                        None,
                    ),
                    None,
                )
            };
            return Ok(Some(result));
        };
        let is_document = self.next_document.as_deref() == Some(fetch.url()) && document;
        let restriction =
            Engine::Google.response_restriction(reply.status, reply.location.as_ref());
        if let Some(reason) = restriction {
            return Ok(Some((
                self.failure(reason, Some(reply.status)),
                Some(reason),
            )));
        }
        let parsed = reply.is_html.then(|| Engine::Google.result(&reply));
        if let Some((_, Some(_))) = &parsed {
            return Ok(parsed);
        }
        self.remaining_bytes = match self.remaining_bytes.checked_sub(reply.body.len()) {
            Some(remaining) => remaining,
            None => {
                return Ok(Some((
                    self.failure("Google search reached its response limit", None),
                    None,
                )));
            }
        };
        let mut headers: Vec<_> = reply
            .headers
            .iter()
            .map(|(name, value)| json!({"name":name,"value":value}))
            .collect();
        if (300..400).contains(&reply.status) {
            let approved = reply
                .location
                .as_ref()
                .filter(|location| location.origin() == self.origin);
            let Some(location) = approved else {
                cdp.block(request_id)?;
                return Ok(is_document.then(|| Engine::Google.result(&reply)));
            };
            if is_document {
                self.next_document = Some(location.url().to_owned());
            }
            headers.push(json!({"name":"location","value":location.url()}));
        } else if is_document {
            let Some((result, stop)) = parsed else {
                return Ok(Some(Engine::Google.result(&reply)));
            };
            if !(200..300).contains(&reply.status) || result.get("results").is_some() {
                return Ok(Some((result, stop)));
            }
            self.next_document = None;
            self.document_status = Some(reply.status);
        }
        cdp.send(
            "Fetch.fulfillRequest",
            json!({
                "requestId":request_id, "responseCode":reply.status,
                "responseHeaders":headers, "body":STANDARD.encode(reply.body),
            }),
        )?;
        Ok(None)
    }

    fn render(
        &mut self,
        cdp: &mut Cdp,
        mut get: impl FnMut(&Fetch, &Cancellation, Duration) -> Result<CapturedGet, String>,
    ) -> Result<SearchResult, &'static str> {
        let target = cdp.setup("Target.createTarget", json!({"url":"about:blank"}))?;
        let target_id = target["targetId"].as_str().ok_or(UNSUPPORTED)?;
        let session = cdp.setup(
            "Target.attachToTarget",
            json!({"targetId":target_id,"flatten":true}),
        )?;
        cdp.session = Some(session["sessionId"].as_str().ok_or(UNSUPPORTED)?.into());
        cdp.setup("Page.enable", json!({}))?;
        cdp.setup(
            "Fetch.enable",
            json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]}),
        )?;
        let nav = cdp.send("Page.navigate", json!({"url":self.initial.url()}))?;
        let mut inspect_at = None;
        let mut inspect_id = None;
        loop {
            if let Some(at) = inspect_at
                && Instant::now() >= at
                && inspect_id.is_none()
            {
                inspect_id = Some(cdp.send(
                    "Runtime.evaluate",
                    json!({
                        "expression":"document.documentElement.outerHTML",
                        "returnByValue":true
                    }),
                )?);
            }
            let Some(message) = cdp.read()? else { continue };
            if message["method"] == "Fetch.requestPaused" {
                if let Some(outcome) = self.respond(cdp, &message, &mut get)? {
                    return Ok(outcome);
                }
            } else if message["method"] == "Page.loadEventFired" && self.document_status.is_some() {
                inspect_at.get_or_insert_with(|| Instant::now() + SETTLE_TIME);
            } else if message["id"].as_u64() == inspect_id.map(u64::from) && inspect_id.is_some() {
                let html = message["result"]["result"]["value"]
                    .as_str()
                    .ok_or(CONTROL_ERROR)?;
                if html.len() > MAX_BROKER_BODY {
                    return Err(CONTROL_ERROR);
                }
                return Ok(Engine::Google.result(&crate::network::BrokerResponse {
                    status: self.document_status.ok_or(CONTROL_ERROR)?,
                    body: html.as_bytes().to_vec(),
                    is_html: true,
                    location: None,
                    headers: Vec::new(),
                }));
            } else if message.get("error").is_some()
                || (message["id"] == nav && message["result"].get("errorText").is_some())
            {
                return Err(CONTROL_ERROR);
            }
        }
    }
}

pub(crate) fn run(
    renderer: &PreparedCommand,
    initial: &Fetch,
    cancel: &Cancellation,
    timeout: Duration,
    get: impl FnMut(&Fetch, &Cancellation, Duration) -> Result<CapturedGet, String>,
) -> SearchResult {
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return (
            json!({"status":"failed","executed":false,"error":CONTROL_ERROR}),
            None,
        );
    };
    let mut search = Search {
        initial,
        origin: initial.origin(),
        deadline,
        sent: 0,
        remaining_bytes: MAX_BROKER_BODY,
        document_status: None,
        next_document: Some(initial.url().to_owned()),
    };
    let result = (|| {
        let directory = tempfile::Builder::new()
            .prefix("cognix-cdp-")
            .tempdir_in("/private/tmp")
            .map_err(|_| UNSUPPORTED)?;
        let path = directory.path().join("cdp");
        let stop = cancel.child();
        thread::scope(|scope| {
            let job = scope.spawn(|| {
                let result =
                    commands::run_lightpanda(renderer, &path, &stop, timeout, MAX_CDP_INPUT);
                stop.cancel();
                result
            });
            let result = (|| {
                let socket = loop {
                    if stop.is_canceled() || Instant::now() >= deadline || job.is_finished() {
                        return Err(UNSUPPORTED);
                    }
                    if let Ok(socket) = UnixStream::connect(&path) {
                        break socket;
                    }
                    thread::sleep(CONTROL_TICK);
                };
                socket
                    .set_read_timeout(Some(CONTROL_TICK))
                    .map_err(|_| UNSUPPORTED)?;
                socket
                    .set_write_timeout(Some(CONTROL_TICK))
                    .map_err(|_| UNSUPPORTED)?;
                let stream = ControlStream {
                    socket,
                    deadline,
                    cancel: stop.clone(),
                };
                let config = WebSocketConfig::default()
                    .max_message_size(Some(MAX_BROKER_OUTPUT))
                    .max_frame_size(Some(MAX_BROKER_OUTPUT))
                    .max_write_buffer_size(MAX_CDP_INPUT);
                let (socket, _) = client_with_config("ws://localhost/", stream, Some(config))
                    .map_err(|_| UNSUPPORTED)?;
                let mut cdp = Cdp {
                    socket,
                    next_id: 1,
                    session: None,
                };
                search.render(&mut cdp, get)
            })();
            stop.cancel();
            job.join()
                .map_err(|_| CONTROL_ERROR)?
                .map_err(|_| UNSUPPORTED)?;
            result
        })
    })();
    let (mut outcome, stop) = result.unwrap_or_else(|error| (search.failure(error, None), None));
    outcome["renderer"] = json!("Lightpanda");
    outcome["requests"] = json!(search.sent);
    (outcome, stop)
}
