//! Lightpanda navigates through the grant proxy and reports responses over private CDP.
use super::{ACCESS_CHALLENGE, Engine, google};
use crate::{
    Cancellation,
    commands::{self, PreparedCommand, RendererControl},
    network::{BrokerResponse, Fetch, MAX_BROKER_BODY, MAX_BROKER_OUTPUT},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, atomic::Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket, client::client_with_config, protocol::WebSocketConfig};

mod proxy;

pub(crate) use proxy::{MAX_CONNECTIONS, MAX_TUNNEL_BYTES};
pub(crate) const MAX_REQUESTS: usize = 16;
const MAX_CDP_INPUT: usize = MAX_BROKER_OUTPUT * 4 / 3 + 4096;
const CONTROL_TICK: Duration = Duration::from_millis(20);
const SETTLE_TIME: Duration = Duration::from_millis(500);
const UNSUPPORTED: &str = "Lightpanda could not establish isolated HTTPS rendering";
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
const OUT_OF_SCOPE: &str = "Google redirected the search outside its approved destination";
const LIMIT: &str = "Google search reached its request, connection, or transfer limit";

struct Search<'a> {
    initial: &'a Fetch,
    check_request: &'a dyn Fn(&Fetch) -> Result<(), String>,
    authority: String,
    requests: usize,
    document_status: Option<u16>,
    next_document: Option<String>,
}

impl Search<'_> {
    fn failure(&self, reason: &str) -> Value {
        let mut result = json!({"status":"failed","error":reason});
        if let Some(status) = self.document_status {
            result["http_status"] = json!(status);
        }
        result
    }

    fn stop(&self, reason: &'static str, status: Option<u16>) -> SearchResult {
        let mut result = self.failure(reason);
        if let Some(status) = status {
            result["http_status"] = json!(status);
        }
        (result, Some(reason))
    }

    fn respond(
        &mut self,
        cdp: &mut Cdp,
        event: &Value,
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
        let document = params["resourceType"] == "Document";
        if let Some(status) = params["responseStatusCode"].as_u64() {
            let status = u16::try_from(status).map_err(|_| CONTROL_ERROR)?;
            let location = params["responseHeaders"].as_array().and_then(|headers| {
                let mut locations = headers.iter().filter(|header| {
                    header["name"]
                        .as_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case("location"))
                });
                let location = locations.next()?["value"].as_str()?;
                if locations.next().is_some() {
                    return None;
                }
                fetch.resolve_redirect(location)
            });
            if let Some(reason) = Engine::Google.response_restriction(status, location.as_ref()) {
                return Ok(Some(self.stop(reason, Some(status))));
            }
            if (300..400).contains(&status) {
                if location
                    .as_ref()
                    .and_then(Fetch::https_authority)
                    .as_deref()
                    != Some(&self.authority)
                {
                    if document {
                        return Ok(Some(self.stop(OUT_OF_SCOPE, Some(status))));
                    }
                    cdp.block(request_id)?;
                    return Ok(None);
                }
                if document {
                    self.next_document = location.map(|target| target.url().to_owned());
                }
            } else if document {
                self.document_status = Some(status);
                self.next_document = None;
                if !(200..300).contains(&status) {
                    return Ok(Some(self.result(&[])));
                }
                // This document is still paused, before any of its scripts run.
                let body = cdp
                    .setup("Fetch.getResponseBody", json!({"requestId":request_id}))
                    .map_err(|_| CONTROL_ERROR)?;
                let bytes = STANDARD
                    .decode(body["body"].as_str().ok_or(CONTROL_ERROR)?)
                    .map_err(|_| CONTROL_ERROR)?;
                if bytes.len() > MAX_BROKER_BODY {
                    return Err(CONTROL_ERROR);
                }
                if let Some(summary) = google::verification_summary(&bytes) {
                    let (mut outcome, stop) = self.stop(ACCESS_CHALLENGE, Some(status));
                    outcome["page_structure"] = summary;
                    return Ok(Some((outcome, stop)));
                }
            }
            cdp.send("Fetch.continueResponse", json!({"requestId":request_id}))?;
        } else if params["responseErrorReason"].is_string() {
            if document {
                return Err("Lightpanda could not complete the approved HTTPS navigation");
            }
            cdp.send("Fetch.continueResponse", json!({"requestId":request_id}))?;
        } else {
            if google::is_challenge_redirect(&fetch) {
                return Ok(Some(self.stop(ACCESS_CHALLENGE, None)));
            }
            if fetch.https_authority().as_deref() != Some(&self.authority)
                || request["method"] != "GET"
                || request["hasPostData"] == true
                || request.get("postData").is_some()
                || (document && self.next_document.as_deref() != Some(fetch.url()))
            {
                cdp.block(request_id)?;
                return Ok(None);
            }
            if let Err(reason) = (self.check_request)(&fetch) {
                return Ok(Some((self.failure(&reason), None)));
            }
            if self.requests == MAX_REQUESTS {
                return Ok(Some((self.failure(LIMIT), None)));
            }
            self.requests += 1;
            cdp.send("Fetch.continueRequest", json!({"requestId":request_id}))?;
        }
        Ok(None)
    }

    fn result(&self, bytes: &[u8]) -> SearchResult {
        Engine::Google.result(&BrokerResponse {
            status: self.document_status.expect("document response observed"),
            body: bytes.to_vec(),
            location: None,
        })
    }

    fn render(&mut self, cdp: &mut Cdp) -> Result<SearchResult, &'static str> {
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
            json!({"patterns":[
                {"urlPattern":"*","requestStage":"Request"},
                {"urlPattern":"*","requestStage":"Response"}
            ]}),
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
                if let Some(outcome) = self.respond(cdp, &message)? {
                    return Ok(outcome);
                }
            } else if message["method"] == "Page.loadEventFired"
                && message["sessionId"].as_str() == cdp.session.as_deref()
                && self.document_status.is_some()
            {
                inspect_at.get_or_insert_with(|| Instant::now() + SETTLE_TIME);
            } else if message["id"].as_u64() == inspect_id.map(u64::from) && inspect_id.is_some() {
                let html = message["result"]["result"]["value"]
                    .as_str()
                    .ok_or(CONTROL_ERROR)?;
                if html.len() > MAX_BROKER_BODY {
                    return Err("Google search exceeded its rendered output limit");
                }
                return Ok(self.result(html.as_bytes()));
            } else if message.get("error").is_some() {
                return Err(CONTROL_ERROR);
            } else if message["id"] == nav && message["result"].get("errorText").is_some() {
                return Err("Lightpanda could not complete the approved HTTPS navigation");
            }
        }
    }
}

pub(crate) fn run(
    renderer: &PreparedCommand,
    initial: &Fetch,
    cancel: &Cancellation,
    timeout: Duration,
    fixture_ca: Option<&Path>,
    check_request: impl Fn(&Fetch) -> Result<(), String>,
) -> SearchResult {
    let unavailable = || {
        (
            json!({"status":"failed","executed":false,"error":UNSUPPORTED}),
            None,
        )
    };
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return unavailable();
    };
    let Some(authority) = initial.https_authority() else {
        return unavailable();
    };
    let mut search = Search {
        initial,
        check_request: &check_request,
        authority: authority.clone(),
        requests: 0,
        document_status: None,
        next_document: Some(initial.url().to_owned()),
    };
    let usage = Arc::new(proxy::Usage::default());
    let result = (|| {
        let directory = tempfile::Builder::new()
            .prefix("cognix-cdp-")
            .tempdir_in("/private/tmp")
            .map_err(|_| UNSUPPORTED)?;
        let path = directory.path().join("cdp");
        let stop = cancel.child();
        let proxy = proxy::Proxy::bind(authority).map_err(|_| UNSUPPORTED)?;
        let port = proxy.port().map_err(|_| UNSUPPORTED)?;
        let proxy_url = proxy.url().to_owned();
        thread::scope(|scope| {
            let tunnel_usage = usage.clone();
            let proxy_stop = &stop;
            let tunnel = scope.spawn(move || {
                let result = proxy.serve(deadline, proxy_stop, tunnel_usage);
                proxy_stop.cancel();
                result
            });
            let job = scope.spawn(|| {
                let result = commands::run_lightpanda(
                    renderer,
                    RendererControl {
                        socket: &path,
                        message_limit: MAX_CDP_INPUT,
                        proxy_port: port,
                        proxy_url: &proxy_url,
                        ca: fixture_ca,
                    },
                    &stop,
                    deadline.saturating_duration_since(Instant::now()),
                );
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
                    .max_message_size(Some(MAX_CDP_INPUT))
                    .max_frame_size(Some(MAX_CDP_INPUT))
                    .max_write_buffer_size(MAX_CDP_INPUT);
                let (socket, _) = client_with_config("ws://localhost/", stream, Some(config))
                    .map_err(|_| UNSUPPORTED)?;
                let mut cdp = Cdp {
                    socket,
                    next_id: 1,
                    session: None,
                };
                search.render(&mut cdp)
            })();
            stop.cancel();
            job.join()
                .map_err(|_| CONTROL_ERROR)?
                .map_err(|_| UNSUPPORTED)?;
            tunnel
                .join()
                .map_err(|_| CONTROL_ERROR)?
                .map_err(|_| UNSUPPORTED)?;
            result
        })
    })();
    let (mut outcome, stop) = if usage.limited.load(Relaxed) {
        (search.failure(LIMIT), None)
    } else {
        result.unwrap_or_else(|error| (search.failure(error), None))
    };
    let connections = usage.connections.load(Relaxed);
    outcome["executed"] = json!(connections > 0);
    outcome["renderer"] = json!("Lightpanda");
    outcome["https_client"] = json!("Lightpanda");
    outcome["requests"] = json!(search.requests);
    outcome["connections"] = json!(connections);
    outcome["tunnel_bytes"] = json!(usage.bytes.load(Relaxed));
    (outcome, stop)
}
