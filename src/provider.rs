use crate::{Cancellation, Error};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::{collections::HashSet, future::Future, time::Duration};

mod stream;

const RESPONSE_LIMIT: usize = 1024 * 1024;

// Value silently keeps the last occurrence of a JSON field. Check the wire
// representation before a duplicate can turn a malformed patch call into a valid
// patch, including duplicates in envelopes and nested edits.
struct UniqueFields;
impl<'de> serde::Deserialize<'de> for UniqueFields {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Self)
    }
}
impl<'de> serde::de::Visitor<'de> for UniqueFields {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique object fields")
    }
    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Self, M::Error> {
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(serde::de::Error::custom("duplicate JSON key"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }
    fn visit_seq<S: serde::de::SeqAccess<'de>>(self, mut seq: S) -> Result<Self, S::Error> {
        while seq.next_element::<Self>()?.is_some() {}
        Ok(self)
    }
    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
}

pub const DEFAULT_NUM_PREDICT: usize = 2048;

#[derive(Clone, Copy, Default)]
pub struct Usage {
    pub prompt: Option<usize>,
    pub generated: Option<usize>,
}

pub enum Generation {
    Complete(Value),
    Length {
        reason: String,
        checkpoint: Option<Value>,
    },
}

pub trait Provider {
    fn context_window(&self) -> Option<usize> {
        None
    }
    fn num_predict(&self) -> usize {
        DEFAULT_NUM_PREDICT
    }
    /// Compact history if there is less room than this for a response.
    fn minimum_output(&self) -> usize {
        self.num_predict()
    }
    fn last_usage(&self) -> Usage {
        Usage::default()
    }

    /// Return `Error::Context` only when the provider rejects an oversized prompt.
    fn chat(
        &mut self,
        messages: &[Value],
        tools: &Value,
        cancel: &Cancellation,
    ) -> impl Future<Output = Result<Value, Error>>;

    /// Fixed-budget providers can keep implementing just chat.
    /// Session call IDs are for local checkpoint validation only.
    fn chat_step(
        &mut self,
        messages: &[Value],
        tools: &Value,
        _budget: usize,
        _session_ids: &HashSet<String>,
        cancel: &Cancellation,
    ) -> impl Future<Output = Result<Generation, Error>> {
        async move {
            match self.chat(messages, tools, cancel).await {
                Err(Error::Length(reason)) => Ok(Generation::Length {
                    reason,
                    checkpoint: None,
                }),
                other => other.map(Generation::Complete),
            }
        }
    }

    /// Charge each transport retry to the task's request budget before sending it.
    fn chat_step_with_retries(
        &mut self,
        messages: &[Value],
        tools: &Value,
        budget: usize,
        session_ids: &HashSet<String>,
        cancel: &Cancellation,
        _on_retry: impl FnMut(&str) -> Result<(), Error>,
    ) -> impl Future<Output = Result<Generation, Error>> {
        self.chat_step(messages, tools, budget, session_ids, cancel)
    }
}

pub fn normalize(mut message: Value) -> Result<Value, Error> {
    let fail = |s: &str| Error::Provider(s.into());
    if !message.is_object() || message["role"] != "assistant" {
        return Err(fail("Malformed assistant message"));
    }
    if message.get("content").is_none() {
        message["content"] = json!("");
    }
    if !message["content"].is_string() {
        return Err(fail("Assistant content must be text"));
    }
    if let Some(calls) = message.get("tool_calls") {
        let calls = calls
            .as_array()
            .filter(|a| a.len() <= 8)
            .ok_or_else(|| fail("Malformed or excessive tool_calls (maximum 8)"))?;
        for call in calls {
            if !call["function"]["name"].is_string()
                || call
                    .get("id")
                    .is_some_and(|id| id.as_str().is_none_or(str::is_empty))
            {
                return Err(fail("Malformed tool call envelope"));
            }
        }
    }
    Ok(message)
}

pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";

// Ollama 0.40.22's promptTooLongMessage from llm/llama_server.go.
const PROMPT_TOO_LONG: &str = "the prompt is longer than the context length currently available \
    to the model; shorten the prompt, adjust the context length in settings, or use a model with \
    a longer context length";

pub struct Ollama {
    pub model: String,
    pub version: String,
    pub num_ctx: usize,
    pub num_predict: usize,
    usage: Usage,
    url: String,
    client: reqwest::Client,
    pub(crate) timeout: Duration,
}

pub(crate) fn is_usage_limit(value: &Value) -> bool {
    value["error"]
        .as_str()
        .is_some_and(|s| s.to_lowercase().contains("usage limit"))
}

fn chat_limit() -> Error {
    Error::Limit("Ollama usage or rate limit reached".into())
}

fn check_chat_record(raw: &[u8], value: &Value) -> Result<(), Error> {
    if is_usage_limit(value) {
        return Err(chat_limit());
    }
    if !value.is_object() {
        return Err(Error::Provider(
            "Ollama returned a non-object response".into(),
        ));
    }
    serde_json::from_slice::<UniqueFields>(raw).map_err(|_| {
        Error::Provider("Ambiguous JSON fields in tool response. No calls executed".into())
    })?;
    Ok(())
}

fn oversized_response() -> Error {
    Error::Provider("Ollama response exceeds 1 MiB".into())
}

pub(crate) enum RequestError {
    Network(reqwest::Error),
    Read(StatusCode, reqwest::Error),
    Oversized(StatusCode),
}

impl From<RequestError> for Error {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Oversized(_) => oversized_response(),
            RequestError::Network(e) | RequestError::Read(_, e) if e.is_timeout() => Error::Provider(
                "Ollama request timed out; increase --model-timeout or select a smaller local model".into(),
            ),
            RequestError::Network(e) | RequestError::Read(_, e) => Error::Provider(format!(
                "Ollama request failed (start 'ollama serve'; check local model/timeout): {e}"
            )),
        }
    }
}

/// A verified local tag and the model reference to send to `/api/pull`.
pub struct MissingLocalModel {
    pub tag: String,
    pub pull_target: String,
}

impl MissingLocalModel {
    fn new(reported: &str, pull_target: &str) -> Self {
        let name = reported.rsplit_once('/').map_or(reported, |(_, name)| name);
        let tag = if name.contains(':') {
            reported.to_owned()
        } else {
            format!("{reported}:latest")
        };
        Self {
            tag,
            pull_target: pull_target.to_owned(),
        }
    }
}

/// Validate an Ollama endpoint and return its canonical loopback HTTP origin.
pub fn normalize_ollama_url(url: &str) -> Result<String, &'static str> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "Invalid Ollama URL")?;
    if parsed.scheme() != "http"
        || !matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.path(), "" | "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("Ollama URL must be a local HTTP origin (localhost/loopback)");
    }
    Ok(parsed.origin().ascii_serialization())
}

fn strip_local_selector(model: &str) -> Option<&str> {
    let (base, source) = model.rsplit_once(':')?;
    source.eq_ignore_ascii_case("local").then_some(base)
}

fn is_digest_reference(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    let digest = match model.split_once(':') {
        Some((
            "mlx" | "mlxrunner" | "ggml" | "llamacpp" | "llama.cpp" | "llama-cpp" | "llama_cpp",
            digest,
        )) => digest,
        _ => &model,
    };
    let hex = digest
        .strip_prefix("sha256:")
        .or_else(|| digest.strip_prefix("sha256-"))
        .unwrap_or(digest);
    (12..=64).contains(&hex.len()) && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

// Canonical literal Ollama name. A registry scheme is valid for lookup.
fn model_key(model: &str) -> Option<String> {
    fn part(value: &str, limit: usize, extra: &[u8]) -> bool {
        !value.is_empty()
            && value.len() <= limit
            && value
                .as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c) || extra.contains(&c))
    }
    if model.to_ascii_lowercase().contains("cloud") || is_digest_reference(model) {
        return None;
    }
    let (qualified, model) = match model.split_once("://") {
        Some((scheme, name))
            if ["http", "https"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s)) =>
        {
            (true, name)
        }
        Some(_) => return None,
        None => (false, model),
    };
    let components: Vec<_> = model.split('/').collect();
    let (host, namespace, name) = match (qualified, components.as_slice()) {
        (false, [name]) => ("registry.ollama.ai", "library", *name),
        (false, [namespace, name]) => ("registry.ollama.ai", *namespace, *name),
        (_, [host, namespace, name]) => (*host, *namespace, *name),
        _ => return None,
    };
    let (name, tag) = name.split_once(':').unwrap_or((name, "latest"));
    (part(name, 80, b".")
        && part(tag, 80, b".")
        && part(namespace, 80, b"")
        && part(host, 350, b".:"))
    .then(|| format!("{host}/{namespace}/{name}:{tag}").to_ascii_lowercase())
}

pub fn validate_model(model: &str) -> Result<(), &'static str> {
    let name = strip_local_selector(model).unwrap_or(model);
    if strip_local_selector(name).is_some()
        || (model_key(name).is_none() && !is_digest_reference(name))
    {
        return Err(
            "Select a nonempty local model tag using a valid Ollama name. Cloud-backed tags are unsupported.",
        );
    }
    Ok(())
}

fn same_model(left: &str, right: &str) -> bool {
    model_key(left).is_some_and(|key| Some(key) == model_key(right))
}

fn pull_reference(model: &str) -> Option<&str> {
    let Some((scheme, name)) = model.split_once("://") else {
        return Some(model);
    };
    // Ollama pulls by tag over HTTPS by default. An explicit HTTP registry
    // reference stays lookup-only, since dropping its scheme changes intent.
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    Some(
        name.strip_prefix("registry.ollama.ai/library/")
            .or_else(|| name.strip_prefix("registry.ollama.ai/"))
            .unwrap_or(name),
    )
}

fn reported_missing_model(status: StatusCode, info: &Value) -> Option<&str> {
    // An unrelated 404, including a missing API route, cannot authorize provisioning.
    if status != StatusCode::NOT_FOUND || info.as_object()?.len() != 1 {
        return None;
    }
    info["error"]
        .as_str()?
        .strip_prefix("model '")?
        .strip_suffix("' not found")
}

fn checked_response(status: StatusCode, value: Value) -> Result<Value, Error> {
    if !status.is_success() || value.get("error").is_some() {
        let detail = format!("Ollama HTTP {status}: {}", value["error"])
            .chars()
            .take(500)
            .collect::<String>();
        return Err(if detail.to_lowercase().contains("context") {
            Error::Context(detail)
        } else {
            Error::Provider(detail)
        });
    }
    Ok(value)
}

fn is_cloud_model(info: &Value) -> bool {
    ["remote_host", "remote_model"].iter().any(|key| {
        info.get(key)
            .is_some_and(|value| !value.is_null() && value != "")
    })
}

impl Ollama {
    pub fn new(model: &str, url: &str, timeout: Duration, num_ctx: usize) -> Result<Self, Error> {
        let url = normalize_ollama_url(url).map_err(|e| Error::Provider(e.into()))?;
        validate_model(model).map_err(|e| Error::Provider(e.into()))?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Provider(e.to_string()))?;
        Ok(Self {
            model: model.into(),
            version: "unknown".into(),
            num_ctx,
            // Context accounting subtracts the prompt before each request.
            num_predict: num_ctx,
            usage: Usage::default(),
            url,
            client,
            timeout,
        })
    }
    pub fn endpoint(&self) -> &str {
        &self.url
    }

    pub fn matches_model(&self, name: &str) -> bool {
        // Reuse the working check only when the names agree without assuming
        // whether :local is a source selector or a literal tag.
        self.model == name || same_model(&self.model, name)
    }

    pub async fn request(
        &self,
        path: &str,
        data: Option<Value>,
        cancel: &Cancellation,
    ) -> Result<Value, Error> {
        let (status, value) = self.request_json(path, data, cancel).await?;
        checked_response(status, value)
    }

    // Keep status and transport errors intact for the reviewer's retry policy.
    // Callers own cancellation and deadlines, including the working stream's idle timer.
    async fn send_request(
        &self,
        path: &str,
        data: Option<&Value>,
    ) -> Result<reqwest::Response, RequestError> {
        let url = format!("{}{path}", self.url);
        let request = match data {
            Some(v) => self.client.post(url).json(v),
            None => self.client.get(url),
        };
        request.send().await.map_err(RequestError::Network)
    }

    pub(crate) async fn review_bytes(
        &self,
        request: &Value,
    ) -> Result<(StatusCode, Vec<u8>), RequestError> {
        // Each command drives its own Tokio runtime. Never return a review
        // socket to the pool where another command could outlive its driver.
        let response = self
            .client
            .post(format!("{}/api/chat", self.url))
            .json(request)
            .header(reqwest::header::CONNECTION, "close")
            .send()
            .await
            .map_err(RequestError::Network)?;
        Self::read_response(response).await
    }

    async fn read_response(
        mut response: reqwest::Response,
    ) -> Result<(StatusCode, Vec<u8>), RequestError> {
        let status = response.status();
        let mut raw = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| RequestError::Read(status, e))?
        {
            if raw.len() + chunk.len() > RESPONSE_LIMIT {
                return Err(RequestError::Oversized(status));
            }
            raw.extend_from_slice(&chunk);
        }
        Ok((status, raw))
    }

    async fn request_json(
        &self,
        path: &str,
        data: Option<Value>,
        cancel: &Cancellation,
    ) -> Result<(StatusCode, Value), Error> {
        if cancel.is_canceled() {
            return Err(Error::Canceled);
        }
        let future = async {
            let response = self.send_request(path, data.as_ref()).await?;
            if path == "/api/chat" && response.status() == StatusCode::TOO_MANY_REQUESTS {
                return Err(chat_limit());
            }
            let (status, raw) = Self::read_response(response).await?;
            let value: Value = serde_json::from_slice(&raw)
                .map_err(|_| Error::Provider("Ollama returned invalid JSON".into()))?;
            if path == "/api/chat" {
                check_chat_record(&raw, &value)?;
            } else if !value.is_object() {
                return Err(Error::Provider(
                    "Ollama returned a non-object response".into(),
                ));
            }
            Ok((status, value))
        };
        tokio::select! { biased;
            _=cancel.wait()=>Err(Error::Canceled),
            v=tokio::time::timeout(self.timeout,future)=>v.unwrap_or_else(|_|Err(Error::Provider("Ollama request timed out; increase --model-timeout or select a smaller local model".into())))
        }
    }
    pub async fn validate(&mut self, cancel: &Cancellation) -> Result<(), Error> {
        self.version = self.request("/api/version", None, cancel).await?["version"]
            .as_str()
            .unwrap_or("unknown")
            .into();
        self.validate_model_and_tools(cancel).await
    }

    pub async fn validate_model_and_tools(&mut self, cancel: &Cancellation) -> Result<(), Error> {
        self.validate_local_model(true, cancel).await?;
        self.probe_tool_calls(cancel).await
    }

    pub async fn probe_tool_calls(&mut self, cancel: &Cancellation) -> Result<(), Error> {
        let tools = json!([{"type":"function","function":{"name":"cognix_probe","description":"Compatibility probe; call with value='ok'.","parameters":{"type":"object","properties":{"value":{"type":"string"}},"required":["value"]}}}]);
        let messages = [
            json!({"role":"user","content":"Call cognix_probe with value ok now. Do not answer with prose."}),
        ];
        let message = self.chat(&messages, &tools, cancel).await?;
        if message["tool_calls"]
            .as_array()
            .is_none_or(|v| v.len() != 1)
            || message["tool_calls"][0]["function"]["name"] != "cognix_probe"
            || message["tool_calls"][0]["function"]["arguments"] != json!({"value":"ok"})
        {
            return Err(Error::Provider(
                "Tool-calling compatibility probe failed; select another local model/template"
                    .into(),
            ));
        }
        Ok(())
    }
    pub async fn validate_local_model(
        &mut self,
        tools: bool,
        cancel: &Cancellation,
    ) -> Result<(), Error> {
        let Some(model) = self.check_local_model(tools, cancel).await? else {
            return Ok(());
        };
        Err(Error::Provider(format!(
            "Cannot load local model {:?} at {}. Install a suitable local tag with 'ollama pull'",
            model.tag, self.url
        )))
    }

    /// Validate available metadata, or return the confirmed missing tag and its pull target.
    pub async fn check_local_model(
        &mut self,
        tools: bool,
        cancel: &Cancellation,
    ) -> Result<Option<MissingLocalModel>, Error> {
        let (status, info) = self.show_model(&self.model, cancel).await?;
        if let Some(missing) = reported_missing_model(status, &info) {
            if let Some(model) = self.confirmed_missing_model(missing, cancel).await? {
                return Ok(Some(model));
            }
        }
        let info = checked_response(status, info)?;
        if is_cloud_model(&info) {
            return Err(Error::Provider(
                "Cloud-backed Ollama models are unsupported".into(),
            ));
        }
        let caps = info["capabilities"]
            .as_array()
            .ok_or_else(|| Error::Provider("Model does not advertise capabilities".into()))?;
        if !caps.contains(&json!("completion")) || (tools && !caps.contains(&json!("tools"))) {
            return Err(Error::Provider(
                if tools {
                    "Select a local model advertising completion and tools"
                } else {
                    "Select a local reviewer model advertising completion"
                }
                .into(),
            ));
        }
        let mi = info["model_info"]
            .as_object()
            .ok_or_else(|| Error::Provider("Malformed model_info".into()))?;
        let capacity = mi
            .iter()
            .filter(|(key, _)| key.ends_with(".context_length"))
            .filter_map(|(_, value)| value.as_u64())
            .min();
        if let Some(capacity) = capacity.filter(|n| *n < self.num_ctx as u64) {
            if tools {
                return Err(Error::Context("--num-ctx exceeds model context".into()));
            }
            if capacity < 4096 {
                return Err(Error::Context(
                    "Reviewer model context must support at least 4096 tokens".into(),
                ));
            }
            self.num_ctx = capacity as usize;
        }
        Ok(None)
    }

    async fn confirmed_missing_model(
        &self,
        missing: &str,
        cancel: &Cancellation,
    ) -> Result<Option<MissingLocalModel>, Error> {
        let (Some(target), Some(reported)) = (pull_reference(&self.model), pull_reference(missing))
        else {
            return Ok(None);
        };
        let selector_base = strip_local_selector(&self.model);
        let lookup = selector_base.unwrap_or(&self.model);
        let pull_name = strip_local_selector(target).unwrap_or(target);
        let default_tag;
        let (lookup_tag, pull_target) = if is_digest_reference(pull_name) {
            // A digest-shaped name can be a literal model. Require Ollama to
            // report its explicit default tag before treating it as one.
            if pull_name.contains(':')
                || !missing
                    .rsplit_once(':')
                    .is_some_and(|(_, tag)| tag.eq_ignore_ascii_case("latest"))
            {
                return Ok(None);
            }
            default_tag = format!("{lookup}:latest");
            if !same_model(&default_tag, missing) {
                return Ok(None);
            }
            (default_tag.as_str(), reported)
        } else {
            (lookup, target)
        };
        let lookup_miss = same_model(lookup_tag, missing);
        let Some(base) = selector_base else {
            return Ok(lookup_miss.then(|| MissingLocalModel::new(reported, pull_target)));
        };
        let literal_miss = same_model(&self.model, missing);
        if strip_local_selector(base).is_some()
            || (!literal_miss && !lookup_miss && target != reported)
        {
            return Ok(None);
        }
        // A source-aware server can report a cloud-backed alias as missing
        // for :local. Confirm the lookup without the selector as well.
        let (status, info) = self.show_model(base, cancel).await?;
        if let Some(base_tag) = reported_missing_model(status, &info)
            .filter(|name| same_model(lookup_tag, name))
            .and_then(pull_reference)
        {
            // Keep a verified primary report, including a legacy literal :local tag.
            let tag = if literal_miss || lookup_miss {
                reported
            } else {
                base_tag
            };
            return Ok(Some(MissingLocalModel::new(tag, pull_target)));
        }
        let info = checked_response(status, info)?;
        // If the base is present locally and the missing name matches the
        // literal tag, Ollama is treating :local as a tag of its own.
        if literal_miss && info["model_info"].is_object() && !is_cloud_model(&info) {
            return Ok(Some(MissingLocalModel::new(reported, target)));
        }
        Err(Error::Provider(format!(
            "Cannot confirm a missing local model for {:?}. Select an explicit local tag.",
            self.model
        )))
    }

    async fn show_model(
        &self,
        model: &str,
        cancel: &Cancellation,
    ) -> Result<(StatusCode, Value), Error> {
        self.request_json("/api/show", Some(json!({"model":model})), cancel)
            .await
    }
}
impl Provider for Ollama {
    fn context_window(&self) -> Option<usize> {
        Some(self.num_ctx)
    }
    fn num_predict(&self) -> usize {
        self.num_predict
    }
    fn minimum_output(&self) -> usize {
        self.num_predict.min(DEFAULT_NUM_PREDICT)
    }
    fn last_usage(&self) -> Usage {
        self.usage
    }

    async fn chat(
        &mut self,
        messages: &[Value],
        tools: &Value,
        cancel: &Cancellation,
    ) -> Result<Value, Error> {
        let mut context = crate::context::Context::new(tools, self.num_ctx, self.minimum_output());
        context.sync(messages, 0);
        context.ensure_fits()?;
        let budget = context.allowance(self.num_predict);
        match self
            .chat_step(&context.messages, tools, budget, &HashSet::new(), cancel)
            .await?
        {
            Generation::Complete(message) => Ok(message),
            Generation::Length { reason, .. } => Err(Error::Length(reason)),
        }
    }

    async fn chat_step(
        &mut self,
        messages: &[Value],
        tools: &Value,
        budget: usize,
        session_ids: &HashSet<String>,
        cancel: &Cancellation,
    ) -> Result<Generation, Error> {
        self.chat_step_with_retries(messages, tools, budget, session_ids, cancel, |_| Ok(()))
            .await
    }

    async fn chat_step_with_retries(
        &mut self,
        messages: &[Value],
        tools: &Value,
        budget: usize,
        session_ids: &HashSet<String>,
        cancel: &Cancellation,
        on_retry: impl FnMut(&str) -> Result<(), Error>,
    ) -> Result<Generation, Error> {
        self.usage = Usage::default();
        if budget == 0 || budget > self.num_predict || budget >= self.num_ctx {
            return Err(Error::Provider(
                "Reserve a positive --num-predict below --num-ctx".into(),
            ));
        }
        let mut request = json!({
            "model":self.model, "messages":messages, "stream":true,
            "truncate":false, "shift":false,
            "options":{"num_ctx":self.num_ctx,"num_predict":budget,"temperature":0}
        });
        if !tools.as_array().is_some_and(Vec::is_empty) {
            request["tools"] = tools.clone();
        }
        let (status, response) = self.stream_chat(&request, cancel, on_retry).await?;
        self.completed_message(status, response, session_ids)
    }
}

impl Ollama {
    fn completed_message(
        &mut self,
        status: StatusCode,
        mut response: Value,
        session_ids: &HashSet<String>,
    ) -> Result<Generation, Error> {
        // Chat errors can echo private prompt text. Never infer truncation from free text.
        if !status.is_success() || response.get("error").is_some() {
            let detail = response["error"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase();
            // Only explicit input overflows warrant resubmitting a shorter prompt.
            // Errors such as "context deadline exceeded" must remain terminal.
            if (status == StatusCode::BAD_REQUEST || status.is_success())
                && matches!(
                    detail.trim(),
                    PROMPT_TOO_LONG
                        | "input length exceeds maximum context length"
                        | "context length exceeded"
                        | "context overflow"
                )
            {
                return Err(Error::Context(format!(
                    "Ollama rejected an oversized prompt (HTTP {status})"
                )));
            }
            return Err(Error::Provider(format!(
                "Ollama chat failed (HTTP {status})"
            )));
        }
        let count = |key: &str| response[key].as_u64().and_then(|n| usize::try_from(n).ok());
        self.usage = Usage {
            prompt: count("prompt_eval_count").filter(|n| *n > 0),
            generated: count("eval_count"),
        };
        if response["done_reason"] == "length" {
            return Ok(Generation::Length {
                reason: "Ollama stopped for length. Incomplete output discarded".into(),
                checkpoint: patch_prefix(response["message"].take(), session_ids),
            });
        }
        if response
            .get("done_reason")
            .is_some_and(|reason| reason != "stop")
        {
            return Err(Error::Provider(
                "Unexpected Ollama termination reason".into(),
            ));
        }
        normalize(response["message"].take()).map(Generation::Complete)
    }
}

// A following native call establishes a boundary. Even a plausible final
// object could be a partially generated group. Never parse text or salvage
// individual changes from a patch, and keep all reasoning and prose out.
fn patch_prefix(message: Value, session_ids: &HashSet<String>) -> Option<Value> {
    let mut message = normalize(message).ok()?;
    let calls = message["tool_calls"].as_array_mut()?;
    // Compaction can hide prior IDs. Check the entire batch against the
    // session before discarding any calls, including the final one.
    let mut ids = HashSet::new();
    if calls.len() < 2
        || calls.iter().any(|call| {
            call["function"]["name"] != "apply_patch"
                || call["id"]
                    .as_str()
                    .is_some_and(|id| session_ids.contains(id) || !ids.insert(id))
        })
    {
        return None;
    }
    calls.pop();
    let complete = calls
        .iter()
        .take_while(|call| {
            crate::schema::validate("apply_patch", &call["function"]["arguments"]).is_ok()
        })
        .count();
    calls.truncate(complete);
    (!calls.is_empty()).then(|| json!({"role":"assistant","content":"","tool_calls":calls}))
}
