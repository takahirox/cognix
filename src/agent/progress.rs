//! Per-task loop detection from recorded tool evidence, independent of model history.
use crate::{
    Error,
    action::was_refused,
    runtime::{ApprovalMode, Runtime},
};
use serde_json::Value;
use std::collections::HashMap;

// Ordinary preparation errors can recover on the fourth response. Keep
// auto-mode refusals on their existing, stricter schedule.
const MAX_FAILURES: usize = 4;
const MAX_BLOCKED_BATCHES: usize = 3;

#[derive(Default)]
pub(super) struct Progress {
    // Each action points to its latest ledger event. Keep those observations
    // across advances so identical successful reads cannot mask a failing loop.
    latest: HashMap<(String, Value), usize>,
    failures: HashMap<usize, usize>,
    blocked_batches: usize,
}

impl Progress {
    pub(super) fn observe(&mut self, runtime: &Runtime, start: usize) -> Result<(), Error> {
        let events = &runtime.events;
        let mut blocked = None;
        let mut progressed = false;
        let batch = events.iter().enumerate().skip(start);
        for (index, event) in batch.clone() {
            let tool = event["tool"].as_str().unwrap();
            let result = &event["result"];
            let refused = was_refused(result);
            if refused {
                blocked = Some(event);
            }
            let mut args = event["arguments"].clone();
            if tool == "run_command" {
                if args["http_get"] == false {
                    args.as_object_mut().unwrap().remove("http_get");
                }
                if args["network_scope"] == "command"
                    && runtime
                        .task_command(index)
                        .is_some_and(|command| command.proxy_enabled)
                {
                    args.as_object_mut().unwrap().remove("network_scope");
                }
            }
            let previous = self.latest.insert((tool.into(), args), index);
            let same = previous.filter(|&i| same_outcome(runtime, i, index));
            let success = !refused
                && matches!(result["status"].as_str(), Some("ok" | "passed"))
                && failed_request(result).is_none();
            if (success && same.is_none()) || (tool == "apply_patch" && result["executed"] == true)
            {
                self.failures.clear();
                progressed = true;
            } else if !success {
                // Carry the count forward only for equivalent outcomes, at
                // most once per model response. Later results can supersede it.
                let prior = previous.and_then(|i| self.failures.remove(&i));
                let count = match (same, prior) {
                    (Some(i), Some(n)) => n + usize::from(i < start),
                    _ => 1,
                };
                self.failures.insert(index, count);
            }
        }

        // Keep the stricter auto-mode safeguard even for distinct refusals.
        if let Some(event) =
            blocked.filter(|_| runtime.approval_mode == ApprovalMode::Auto && !progressed)
        {
            self.blocked_batches += 1;
            if self.blocked_batches >= MAX_BLOCKED_BATCHES {
                return Err(blocker("refusals", event));
            }
        } else {
            self.blocked_batches = 0;
        }
        for (i, event) in batch {
            if self.failures.get(&i).is_some_and(|&n| n >= MAX_FAILURES) {
                return Err(blocker("failures", event));
            }
        }
        Ok(())
    }
}

// A client such as curl can exit zero even when the broker recorded a failure.
fn failed_request(result: &Value) -> Option<&Value> {
    result["network_requests"]
        .as_array()?
        .iter()
        .find(|request| {
            matches!(
                request["status"].as_str(),
                Some("failed" | "not_run" | "denied" | "stopped")
            )
        })
}

// Compare only standalone tokens so other ports, test names and counts survive.
fn token_parts<'a>(output: &'a str, token: &str) -> Vec<&'a str> {
    let in_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, _) in output.match_indices(token) {
        let end = i + token.len();
        if output[..i].ends_with(in_word) || output[end..].starts_with(in_word) {
            continue;
        }
        parts.push(&output[start..i]);
        start = end;
    }
    parts.push(&output[start..]);
    parts
}

// Split in layers so a scratch path, endpoint and PID at the same position
// remain distinct. Only this command's assigned values are incidental.
fn output_parts(runtime: &Runtime, index: usize) -> Option<impl PartialEq + '_> {
    let result = &runtime.events[index]["result"];
    let output = result["output"].as_str()?;
    let pid = result["pid"].as_u64()?.to_string();
    let sandbox = runtime
        .task_command(index)
        .and_then(|command| command.sandbox.get());
    let endpoint = sandbox.and_then(|env| env.endpoint.as_deref());
    let parts = |text| {
        let chunks = match endpoint {
            Some(value) => token_parts(text, value),
            None => vec![text],
        };
        chunks
            .into_iter()
            .map(|s| token_parts(s, &pid))
            .collect::<Vec<_>>()
    };
    Some(match sandbox.and_then(|env| env.scratch.to_str()) {
        Some(path) => output.split(path).map(parts).collect(),
        None => vec![parts(output)],
    })
}

// Network requests and search attempts carry their own review audits.
// Compare the ordered execution records without altering the ledger.
fn same_records(previous: &Value, current: &Value) -> bool {
    fn fields(record: &Value) -> impl Iterator<Item = (&String, &Value)> {
        record
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| *key != "automatic_review")
    }
    match (previous.as_array(), current.as_array()) {
        (Some(a), Some(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| fields(x).eq(fields(y)))
        }
        _ => previous == current,
    }
}

fn same_outcome(runtime: &Runtime, prior: usize, index: usize) -> bool {
    let previous = &runtime.events[prior]["result"];
    let current = &runtime.events[index]["result"];
    if previous["output"] != current["output"]
        && !matches!((output_parts(runtime, prior), output_parts(runtime, index)), (Some(a), Some(b)) if a == b)
    {
        return false;
    }
    [
        "status",
        "executed",
        "exit_code",
        "error",
        "reason",
        "limit",
        "policy_refusal",
        "sha256",
        "http_status",
        "redirect_location",
        "body_matched",
        "bytes",
        "provider",
        "results",
    ]
    .iter()
    .all(|&key| previous[key] == current[key])
        && same_records(&previous["attempts"], &current["attempts"])
        && same_records(&previous["network_requests"], &current["network_requests"])
}

fn blocker(kind: &str, event: &Value) -> Error {
    let args = &event["arguments"];
    let result = &event["result"];
    let tool = event["tool"].as_str().unwrap();
    let target = match tool {
        "run_command" => &args["argv"],
        "read_patch_source" => &args["path"],
        "apply_patch" => &args["changes"][0]["path"],
        "web_search" => &result["provider"],
        _ => &Value::Null,
    };
    let detail = if let Some(request) = failed_request(result) {
        let http = request["http_status"]
            .as_u64()
            .map(|code| format!(" (HTTP {code})"))
            .unwrap_or_default();
        format!(
            "{tool} network request {}{http}. {target} {}",
            request["status"],
            request["error"].as_str().unwrap_or_default()
        )
    } else {
        format!(
            "{tool} {target} returned {}. {}",
            result["status"],
            result["error"].as_str().unwrap_or_default()
        )
    };
    Error::Limit(format!(
        "Repeated {kind} without progress. {}\nSee the recorded execution evidence before retrying.",
        detail.chars().take(400).collect::<String>().trim_end()
    ))
}

pub(super) fn outstanding(events: &[Value]) -> &'static str {
    for event in events.iter().rev() {
        let result = &event["result"];
        if event["tool"] == "apply_patch" && result["executed"] == true {
            return "No command ran after the last patch. Verify the changes and complete the final response.";
        }
        if event["tool"] == "run_command" && result["executed"] == true {
            return "Review the recorded command results against the request and complete the final response.";
        }
    }
    "No command ran during this task. Check remaining requirements and complete the final response."
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cancellation;
    use serde_json::json;

    fn runtime() -> Runtime {
        Runtime::new(
            std::path::Path::new("."),
            Box::new(|_, _| unreachable!()),
            Cancellation::default(),
        )
        .unwrap()
    }

    #[test]
    fn repeated_http_failures_ignore_review_reasons_but_preserve_changed_statuses() {
        for (tool, key, status) in [
            ("run_command", "network_requests", "passed"),
            ("web_search", "attempts", "failed"),
        ] {
            let mut runtime = runtime();
            let mut progress = Progress::default();
            for (i, code) in [502, 503, 503, 503, 503].into_iter().enumerate() {
                runtime.events.push(json!({
                    "tool":tool, "arguments":{},
                    "result":{"status":status, key:[{
                        "status":"failed","http_status":code,
                        "automatic_review":{"decision":"allow","reason":format!("Allowed {i}")}
                    }]}
                }));
                let outcome = progress.observe(&runtime, i);
                if i == 4 {
                    assert!(matches!(outcome, Err(Error::Limit(_))), "{tool}");
                } else {
                    outcome.unwrap();
                }
            }
            assert_eq!(
                runtime.events[4]["result"][key][0]["automatic_review"]["reason"],
                "Allowed 4"
            );
        }
    }

    #[test]
    fn new_redirect_destinations_reset_failures_until_the_destination_repeats() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for (i, dest) in [1, 2, 3, 4, 4, 4, 4].into_iter().enumerate() {
            let start = runtime.events.len();
            runtime.events.push(json!({
                "tool":"run_command", "arguments":{"argv":["curl","https://example.org/"]},
                "result":{"status":"passed","http_status":302,
                    "redirect_location":format!("https://example.org/{dest}")}
            }));
            runtime.events.push(json!({
                "tool":"read_patch_source", "arguments":{"path":"missing"},
                "result":{"status":"failed","error":"missing file"}
            }));
            let outcome = progress.observe(&runtime, start);
            if i == 6 {
                assert!(matches!(outcome, Err(Error::Limit(_))));
            } else {
                outcome.unwrap();
            }
        }
    }
}
