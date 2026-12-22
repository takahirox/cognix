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
// A stopped stream records teardown, independent of the command's outcome.
fn failed_request(result: &Value) -> Option<&Value> {
    result["network_requests"]
        .as_array()?
        .iter()
        .find(|request| {
            matches!(
                request["status"].as_str(),
                Some("failed" | "not_run" | "denied")
            )
        })
}

#[derive(PartialEq)]
enum OutputPart<'a> {
    Text(&'a str),
    Assigned(&'a str),
    TapDuration,
}

// Node's TAP reporter puts elapsed time first in each diagnostic block and
// in a summary comment. The same field inside an assertion is evidence.
fn tap_parts(output: &str) -> Vec<OutputPart<'_>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    let mut previous = "";
    for line in output.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        // Node also prefixes test logs with "# ". Only the summary follows
        // the test counts or ends the TAP stream.
        let duration = text
            .strip_prefix("# duration_ms ")
            .filter(|_| previous.starts_with("# todo ") || offset + line.len() == output.len())
            .or_else(|| {
                let indent = previous.strip_suffix("---")?;
                if indent.is_empty() || !indent.trim().is_empty() {
                    return None;
                }
                text.strip_prefix(indent)?.strip_prefix("duration_ms: ")
            });
        if let Some(value) =
            duration.filter(|s| s.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0))
        {
            let end = offset + text.len();
            parts.push(OutputPart::Text(&output[start..end - value.len()]));
            parts.push(OutputPart::TapDuration);
            start = end;
        }
        offset += line.len();
        previous = text;
    }
    parts.push(OutputPart::Text(&output[start..]));
    parts
}

// Match only standalone tokens and keep their roles distinct. For example,
// switching from the connect socket to the listen socket changes the outcome.
fn mark_token<'a>(parts: &mut Vec<OutputPart<'a>>, name: &'a str, token: &str) {
    let in_word = |c: char| c.is_alphanumeric() || c == '_';
    for part in std::mem::take(parts) {
        let OutputPart::Text(output) = part else {
            parts.push(part);
            continue;
        };
        let mut start = 0;
        for (i, _) in output.match_indices(token) {
            let end = i + token.len();
            if output[..i].ends_with(in_word) || output[end..].starts_with(in_word) {
                continue;
            }
            parts.push(OutputPart::Text(&output[start..i]));
            parts.push(OutputPart::Assigned(name));
            start = end;
        }
        parts.push(OutputPart::Text(&output[start..]));
    }
}

fn output_parts(runtime: &Runtime, index: usize) -> Option<impl PartialEq + '_> {
    let result = &runtime.events[index]["result"];
    let output = result["output"].as_str()?;
    let pid = result["pid"].as_u64()?.to_string();
    let sandbox = runtime
        .task_command(index)
        .and_then(|command| command.sandbox.get());
    let tap = output
        .lines()
        .any(|line| matches!(line, "TAP version 13" | "TAP version 14"));
    let parts = |text| {
        let mut parts = if tap {
            tap_parts(text)
        } else {
            vec![OutputPart::Text(text)]
        };
        if let Some(env) = sandbox {
            for (name, value) in &env.endpoints {
                mark_token(&mut parts, name, value);
            }
        }
        mark_token(&mut parts, "pid", &pid);
        parts
    };
    Some(match sandbox.and_then(|env| env.scratch.to_str()) {
        Some(path) => output.split(path).map(parts).collect(),
        None => vec![parts(output)],
    })
}

// Fixed GETs combine curl diagnostics and raw HTTP output on one pipe.
// Ignore per-request metadata only inside the parsed response headers.
fn fixed_get_parts(result: &Value) -> Option<impl PartialEq + '_> {
    if !result["source_url"].is_string() || !result["content_format"].is_null() {
        return None;
    }
    let output = result["output"].as_str()?;
    let start = if output.starts_with("HTTP/") {
        0
    } else {
        output.find("\nHTTP/")? + 1
    };
    let (prefix, response) = output.split_at(start);
    let head = crate::network::response_head(response.as_bytes())?;
    let (headers, body) = response.split_at(head.body_start);
    let stable = headers
        .lines()
        .filter(|line| {
            !line.split_once(':').is_some_and(|(name, _)| {
                ["date", "age", "request-id", "x-request-id"]
                    .iter()
                    .any(|field| name.eq_ignore_ascii_case(field))
            })
        })
        .collect::<Vec<_>>();
    Some((prefix, stable, body))
}

// Network requests and search attempts carry review audits and capture PIDs.
// Compare the ordered execution records without altering the ledger.
fn same_records(previous: &Value, current: &Value) -> bool {
    fn fields(record: &Value) -> impl Iterator<Item = (&String, &Value)> {
        record
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "automatic_review" | "pid"))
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
    if previous["output"] != current["output"] {
        let same = if current["source_url"].is_string() {
            matches!((fixed_get_parts(previous), fixed_get_parts(current)), (Some(a), Some(b)) if a == b)
        } else {
            matches!((output_parts(runtime, prior), output_parts(runtime, index)), (Some(a), Some(b)) if a == b)
        };
        if !same {
            return false;
        }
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
    fn stopped_streams_neither_fail_a_passing_probe_nor_mask_request_failures() {
        for failure in [None, Some("failed"), Some("denied"), Some("not_run")] {
            let mut runtime = runtime();
            let mut progress = Progress::default();
            let mut requests = vec![json!({"status":"approved"}), json!({"status":"stopped"})];
            if let Some(status) = failure {
                requests.push(json!({"status":status}));
            }
            for i in 0..4 {
                runtime.events.push(json!({
                    "tool":"run_command", "arguments":{"argv":["npm","start"]},
                    "result":{"status":"passed","http_status":200,"body_matched":true,
                        "server_stopped":true,"network_requests":requests}
                }));
                let outcome = progress.observe(&runtime, i);
                match (i, failure) {
                    (3, Some(status)) => {
                        let error = outcome.unwrap_err().to_string();
                        assert!(
                            error.contains(&format!("network request \"{status}\"")),
                            "{error}"
                        );
                    }
                    _ => outcome.unwrap(),
                }
            }
        }
    }

    #[test]
    fn tap_retries_ignore_test_and_total_timings_but_keep_assertion_details() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for (i, (log, actual)) in [(1, 1), (2, 1), (2, 2), (2, 2), (2, 2), (2, 2)]
            .into_iter()
            .enumerate()
        {
            let output = format!(
                "TAP version 13
# duration_ms {log}
# Subtest: check
not ok 1 - check
  ---
  duration_ms: 0.{i}
  error: |-
    duration_ms: {actual}
  ...
1..1
# fail 1
# todo 0
# duration_ms {i}.75
"
            );
            runtime.events.push(json!({
                "tool":"run_command",
                "arguments":{"argv":["node","--test","--test-reporter=tap","fail.test.js"]},
                "result":{"status":"failed","pid":100+i,"exit_code":1,"output":output}
            }));
            let outcome = progress.observe(&runtime, i);
            if i == 5 {
                assert!(matches!(outcome, Err(Error::Limit(_))));
            } else {
                outcome.unwrap();
            }
            assert_eq!(runtime.events[i]["result"]["output"], output);
        }
    }

    #[test]
    fn fixed_get_retries_ignore_volatile_headers_but_keep_diagnostics_and_body() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for i in 0..7 {
            let code = if i == 0 { 502 } else { 503 };
            let diagnostic = if i < 2 { "unavailable" } else { "busy" };
            let body = if i < 3 { "first" } else { "second" };
            let output = format!(
                "curl: (22) {diagnostic}\nHTTP/1.1 {code} Error\r\ndAtE: Mon, 21 Dec 2026 00:00:0{i} GMT\r\nX-Request-Id: {i}\r\n\r\nDate: {body}"
            );
            runtime.events.push(json!({
                "tool":"run_command", "arguments":{"argv":["curl","https://example.org/"]},
                "result":{"status":"failed","source_url":"https://example.org/",
                    "pid":100+i,"exit_code":22,"output":output}
            }));
            if i > 0 {
                assert_eq!(same_outcome(&runtime, i - 1, i), i >= 4);
            }
            let outcome = progress.observe(&runtime, i);
            if i == 6 {
                assert!(matches!(outcome, Err(Error::Limit(_))));
            } else {
                outcome.unwrap();
            }
            assert_eq!(runtime.events[i]["result"]["output"], output);
        }
    }

    #[test]
    fn combined_search_transport_failures_ignore_only_process_changes() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for i in 0..5 {
            let failure = |pid: usize, code: i32| {
                json!({
                    "status":"failed","executed":true,"pid":pid,"exit_code":code,
                    "error":"Could not complete search request."
                })
            };
            let result = crate::web_search::combine(
                failure(100 + i, if i == 0 { 6 } else { 7 }),
                failure(200 + i, 7),
                true,
            );
            runtime.events.push(json!({
                "tool":"web_search", "arguments":{"query":"example"}, "result":result
            }));
            let outcome = progress.observe(&runtime, i);
            if i == 4 {
                assert!(matches!(outcome, Err(Error::Limit(_))));
            } else {
                outcome.unwrap();
            }
            assert_eq!(runtime.events[i]["result"], result);
        }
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
