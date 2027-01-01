use super::{
    Ollama, PROMPT_TOO_LONG, RESPONSE_LIMIT, RequestError, chat_limit, check_chat_record,
    oversized_response,
};
use crate::{Cancellation, Error};
use reqwest::StatusCode;
use serde_json::{Map, Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep, sleep_until, timeout_at};

enum Failure {
    Retry(Error),
    Stop(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Stop(error)
    }
}

fn incomplete() -> Failure {
    Failure::Retry(Error::Provider(
        "Ollama stream ended before completion".into(),
    ))
}

// Error details can echo private prompts. Only explicit input overflows
// warrant resubmitting a shorter prompt.
fn rejection(status: StatusCode, body: Result<Value, Error>) -> Failure {
    let error = match body {
        Ok(value) => {
            let detail = value["error"].as_str().unwrap_or_default().to_lowercase();
            if (status == StatusCode::BAD_REQUEST || status.is_success())
                && matches!(
                    detail.trim(),
                    PROMPT_TOO_LONG
                        | "input length exceeds maximum context length"
                        | "context length exceeded"
                        | "context overflow"
                )
            {
                return Failure::Stop(Error::Context(format!(
                    "Ollama rejected an oversized prompt (HTTP {status})"
                )));
            }
            Error::Provider(format!("Ollama chat failed (HTTP {status})"))
        }
        Err(error) => error,
    };
    // A 5xx is transient even if its body is missing or malformed.
    // Usage limits take precedence over the HTTP status.
    if (status.is_success() || status.is_server_error()) && matches!(error, Error::Provider(_)) {
        Failure::Retry(error)
    } else {
        Failure::Stop(error)
    }
}

async fn retry_chat(
    cancel: &Cancellation,
    mut on_retry: impl FnMut(&str) -> Result<(), Error>,
    mut attempt: impl AsyncFnMut() -> Result<Value, Failure>,
) -> Result<Value, Error> {
    let mut delays = (0..5).map(|retry| {
        let base = 200_u64 << retry;
        Duration::from_millis(fastrand::u64(base - base / 10..=base + base / 10))
    });
    loop {
        let result = tokio::select! { biased;
            _ = cancel.wait() => return Err(Error::Canceled),
            result = attempt() => result,
        };
        let error = match result {
            Ok(response) => return Ok(response),
            Err(Failure::Stop(error)) => return Err(error),
            Err(Failure::Retry(error)) => error,
        };
        let Some(delay) = delays.next() else {
            return Err(error);
        };
        tokio::select! { biased;
            _ = cancel.wait() => return Err(Error::Canceled),
            _ = sleep(delay) => {}
        }
        on_retry(&error.to_string())?;
    }
}

impl Ollama {
    pub(super) async fn stream_chat(
        &self,
        request: &Value,
        cancel: &Cancellation,
        on_retry: impl FnMut(&str) -> Result<(), Error>,
    ) -> Result<Value, Error> {
        retry_chat(cancel, on_retry, || self.chat_attempt(request, cancel)).await
    }

    async fn rejection_body(
        response: reqwest::Response,
        deadline: Instant,
    ) -> Result<Value, Error> {
        let status = response.status();
        let (_, raw) = timeout_at(deadline, Self::read_response(response))
            .await
            .map_err(|_| Error::Provider(format!("Ollama chat failed (HTTP {status})")))??;
        let value = serde_json::from_slice(&raw)
            .map_err(|_| Error::Provider("Ollama returned invalid JSON".into()))?;
        check_chat_record(&raw, &value)?;
        Ok(value)
    }

    // Ollama can buffer an entire native tool call, even before sending headers.
    // Keep polling the same chat operation while checking the server. Dropping
    // this wait also drops any pending check.
    async fn wait_for_chat<T>(
        &self,
        deadline: &mut Instant,
        cancel: &Cancellation,
        operation: impl Future<Output = T>,
    ) -> Result<T, Failure> {
        tokio::pin!(operation);
        let interval = self.timeout / 3;
        let mut next_check = *deadline - self.timeout + interval;
        loop {
            let check = async {
                sleep_until(next_check).await;
                self.request_json("/api/version", None, cancel).await
            };
            let result = tokio::select! { biased;
                result = &mut operation => return Ok(result),
                _ = sleep_until(*deadline) => return Err(Failure::Retry(Error::Provider(
                    "Ollama stream timed out waiting for data or a version response. Check Ollama or increase --model-timeout".into(),
                ))),
                result = check => result,
            };
            let now = Instant::now();
            next_check = now + interval;
            let Ok((StatusCode::OK, body)) = result else {
                continue;
            };
            if body.get("error").is_none()
                && body["version"]
                    .as_str()
                    .is_some_and(|v| !v.trim().is_empty())
            {
                *deadline = now + self.timeout;
            }
        }
    }

    async fn chat_attempt(&self, request: &Value, cancel: &Cancellation) -> Result<Value, Failure> {
        // Headers alone do not restart the wait for the first body bytes.
        let mut deadline = Instant::now() + self.timeout;
        let mut response = self
            .wait_for_chat(
                &mut deadline,
                cancel,
                self.send_request("/api/chat", Some(request)),
            )
            .await?
            .map_err(|error| match error {
                RequestError::Network(ref e) if !e.is_builder() => Failure::Retry(error.into()),
                _ => Failure::Stop(error.into()),
            })?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(chat_limit().into());
        }
        if !status.is_success() {
            return Err(rejection(
                status,
                Self::rejection_body(response, deadline).await,
            ));
        }

        let mut stream = ChatStream::default();
        let mut line = Vec::new();
        loop {
            let chunk = self
                .wait_for_chat(&mut deadline, cancel, response.chunk())
                .await?
                .map_err(|e| Failure::Retry(RequestError::Read(status, e).into()))?;
            let Some(chunk) = chunk else {
                // Also accept a final JSON object without a trailing newline.
                return stream.record(status, &line, true)?.ok_or_else(incomplete);
            };
            if chunk.is_empty() {
                continue;
            }
            deadline = Instant::now() + self.timeout;
            for part in chunk.split_inclusive(|b| *b == b'\n') {
                if line.len() + part.len() > RESPONSE_LIMIT {
                    return Err(oversized_response().into());
                }
                line.extend_from_slice(part);
                if part.ends_with(b"\n") {
                    if let Some(value) = stream.record(status, &line, false)? {
                        return Ok(value);
                    }
                    line.clear();
                }
            }
        }
    }
}

// Only one attempt owns these fragments. Neither tool execution nor usage
// accounting sees them until a terminal record arrives.
#[derive(Default)]
struct ChatStream {
    message: Map<String, Value>,
    malformed: Option<Error>,
    bytes: usize,
}

impl ChatStream {
    fn record(
        &mut self,
        status: StatusCode,
        raw: &[u8],
        eof: bool,
    ) -> Result<Option<Value>, Failure> {
        if raw.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        let mut value: Value = serde_json::from_slice(raw).map_err(|error| {
            if eof && error.is_eof() {
                incomplete()
            } else {
                Failure::Stop(Error::Provider("Ollama returned invalid JSON".into()))
            }
        })?;
        check_chat_record(raw, &value)?;
        if value.get("error").is_some() {
            return Err(rejection(status, Ok(value)));
        }
        if let Some(message) = value
            .get_mut("message")
            .filter(|_| self.malformed.is_none())
        {
            self.malformed = self.append(message.take()).err();
            if self.bytes > RESPONSE_LIMIT {
                return Err(oversized_response().into());
            }
        }
        if value["done"] == true {
            // A length stop still gets recovery and usage accounting when
            // the incomplete message cannot supply a safe patch checkpoint.
            if let Some(error) = self.malformed.take() {
                if value["done_reason"] != "length" {
                    return Err(error.into());
                }
                value["message"] = Value::Null;
                return Ok(Some(value));
            }
            value["message"] = Value::Object(std::mem::take(&mut self.message));
            if value.to_string().len() > RESPONSE_LIMIT {
                return Err(oversized_response().into());
            }
            return Ok(Some(value));
        }
        if value.get("done").is_some_and(|done| done != false) {
            return Err(Error::Provider("Invalid Ollama stream completion flag".into()).into());
        }
        Ok(None)
    }

    fn append(&mut self, mut message: Value) -> Result<(), Error> {
        if message["role"] != "assistant" {
            return Err(Error::Provider("Malformed assistant message".into()));
        }
        self.message
            .entry("role")
            .or_insert_with(|| json!("assistant"));
        for key in ["content", "thinking"] {
            if let Some(part) = message.get(key) {
                let text = part
                    .as_str()
                    .ok_or_else(|| Error::Provider(format!("Assistant {key} must be text")))?;
                self.bytes += text.len();
                if let Value::String(full) = self.message.entry(key).or_insert_with(|| json!("")) {
                    full.push_str(text);
                }
            }
        }
        if let Some(part) = message.get_mut("tool_calls") {
            let all = self
                .message
                .entry("tool_calls")
                .or_insert_with(|| json!([]));
            match (all, part) {
                (Value::Array(all), Value::Array(calls)) if all.len() + calls.len() <= 8 => {
                    self.bytes += calls
                        .iter()
                        .map(|call| call.to_string().len())
                        .sum::<usize>();
                    all.append(calls);
                }
                _ => {
                    return Err(Error::Provider(
                        "Malformed or excessive tool_calls (maximum 8)".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn five_jittered_retries_report_the_last_failure() {
        let mut attempts = Vec::new();
        let mut notices = Vec::new();
        let error = retry_chat(
            &Cancellation::default(),
            |reason| {
                notices.push(reason.to_owned());
                Ok(())
            },
            async || {
                attempts.push(Instant::now());
                Err(Failure::Retry(Error::Provider(format!(
                    "failure {}",
                    attempts.len()
                ))))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(attempts.len(), 6);
        assert_eq!(error.to_string(), "failure 6");
        assert_eq!(
            notices,
            [
                "failure 1",
                "failure 2",
                "failure 3",
                "failure 4",
                "failure 5"
            ]
        );
        for (pair, base) in attempts.windows(2).zip([200, 400, 800, 1600, 3200]) {
            let ms = (pair[1] - pair[0]).as_millis();
            // Tokio may round the wake-up to the next millisecond.
            assert!(
                (base * 9 / 10..=base * 11 / 10 + 1).contains(&ms),
                "{ms} ms"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_interrupts_backoff_before_the_retry_notice() {
        let cancel = Cancellation::default();
        let start = Instant::now();
        let (result, ()) = tokio::join!(
            retry_chat(
                &cancel,
                |_| panic!("unexpected retry"),
                async || Err(incomplete())
            ),
            async {
                sleep(Duration::from_millis(50)).await;
                cancel.cancel();
            },
        );
        assert!(matches!(result, Err(Error::Canceled)));
        assert!(start.elapsed() < Duration::from_millis(100));
    }
}
