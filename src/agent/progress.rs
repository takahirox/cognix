//! Per-task loop detection from recorded tool evidence, independent of model history.
use crate::{
    Error,
    action::was_refused,
    runtime::{ApprovalMode, Runtime},
};
use serde_json::Value;
use std::{borrow::Cow, collections::HashMap};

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
            if was_refused(&event["result"]) {
                blocked = Some(index);
            }
            // A yield is neither a completed attempt nor progress. Still
            // account for refusals in the batch where they were reported.
            if event["result"]["status"] == "running" {
                continue;
            }
            let (action, result) = observation(runtime, index);
            let result = result.as_ref();
            let tool = events[action]["tool"].as_str().unwrap();
            let refused = was_refused(result);
            let args = comparison_args(runtime, action);
            let previous = self.latest.insert((tool.into(), args), index);
            let same = previous.filter(|&i| same_outcome(runtime, i, action, result));
            let attempt_failed = failed_search_attempt(result).is_some();
            let success = !refused
                && matches!(result["status"].as_str(), Some("ok" | "passed" | "stopped"))
                && fixed_get_error(result).is_none()
                && failed_request(result).is_none()
                && !attempt_failed;
            // A fallback can supply new evidence and still leave a failed
            // provider attempt to count if the same results keep returning.
            let new_results = attempt_failed
                && !refused
                && result["results"].as_array().is_some_and(|r| !r.is_empty())
                && previous.is_none_or(|i| events[i]["result"]["results"] != result["results"]);
            let committed = tool == "apply_patch" && result["executed"] == true;
            if committed || (success && same.is_none()) || new_results {
                self.failures.clear();
                progressed = true;
            }
            if !committed && !success {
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
        if let Some(index) =
            blocked.filter(|_| runtime.approval_mode == ApprovalMode::Auto && !progressed)
        {
            self.blocked_batches += 1;
            if self.blocked_batches >= MAX_BLOCKED_BATCHES {
                return Err(blocker("refusals", runtime, index));
            }
        } else {
            self.blocked_batches = 0;
        }
        for (i, _) in batch {
            if self.failures.get(&i).is_some_and(|&n| n >= MAX_FAILURES) {
                return Err(blocker("failures", runtime, i));
            }
        }
        Ok(())
    }
}

// Compare a collected command as if it completed at launch. Only a result
// from the runtime can link a wait to a launch, never an invalid ID argument.
fn observation(runtime: &Runtime, index: usize) -> (usize, Cow<'_, Value>) {
    let events = &runtime.events;
    let event = &events[index];
    let result = &event["result"];
    let id = &result["process_id"];
    if event["tool"] != "wait_command" || !id.is_u64() {
        return (index, Cow::Borrowed(result));
    }
    let Some(launch) = events[..index]
        .iter()
        .rposition(|e| e["tool"] == "run_command" && e["result"]["process_id"] == *id)
    else {
        return (index, Cow::Borrowed(result));
    };
    // Output and proxy reports are incremental. Keep the original ledger
    // intact and ignore interleaved calls for other processes.
    let mut output = String::new();
    let mut requests = Vec::new();
    for event in &events[launch..=index] {
        let part = &event["result"];
        if part["process_id"] == *id {
            output.push_str(part["output"].as_str().unwrap_or_default());
            if let Some(records) = part["network_requests"].as_array() {
                requests.extend_from_slice(records);
            }
        }
    }
    let mut combined = result.clone();
    combined["output"] = Value::String(output);
    if !requests.is_empty() {
        combined["network_requests"] = Value::Array(requests);
    }
    (launch, Cow::Owned(combined))
}

// Normalize only the comparison copy. Keep options, download destinations
// and ordinary operands literal, including URLs passed to arbitrary programs.
fn comparison_args(runtime: &Runtime, index: usize) -> Value {
    let event = &runtime.events[index];
    let mut args = event["arguments"].clone();
    if let Some(fields) = args.as_object_mut() {
        fields.remove("yield_time_ms");
    }
    if event["tool"] != "run_command" {
        return args;
    }
    if args["http_get"] == false {
        args.as_object_mut().unwrap().remove("http_get");
    }
    if let Some(command) = runtime.task_command(index) {
        args["argv"][0] = command.invocation.clone();
        if args["network_scope"] == "command" && command.proxy_enabled {
            args.as_object_mut().unwrap().remove("network_scope");
        }
    } else if let Some(url) = event["result"]["source_url"].as_str() {
        // Fixed GETs run the system curl with the parsed URL.
        let argv = args["argv"].as_array_mut().unwrap();
        argv[0] = crate::network::CURL.into();
        *argv.last_mut().unwrap() = url.into();
    }
    args
}

fn failed_search_attempt(result: &Value) -> Option<&Value> {
    // If fallback was denied, report that refusal even if Exa also failed.
    result["attempts"]
        .as_array()?
        .iter()
        .rfind(|attempt| attempt["status"] != "ok")
}

// A fixed GET can fail response validation after curl exits zero.
fn fixed_get_error(result: &Value) -> Option<&str> {
    if result["status"] != "passed" || !result["source_url"].is_string() {
        return None;
    }
    result["error"].as_str()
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
    ReportMetadata,
}

// Return the numeric field and its end offset, keeping the test name,
// units, skip reasons and assertion text in the comparison.
fn spec_duration<'a>(text: &'a str, previous: &str) -> Option<(&'a str, usize)> {
    if previous.starts_with("ℹ todo ") {
        if let Some(value) = text.strip_prefix("ℹ duration_ms ") {
            return Some((value, text.len()));
        }
    }
    let (symbol, _) = text.trim_start().split_once(' ')?;
    if !matches!(symbol, "✔" | "✖" | "﹣" | "⚠") {
        return None;
    }
    // The spec reporter repeats the same timed title in the failure recap.
    let timed = text
        .split_once("ms) # ")
        .map(|(title, _)| title)
        .or_else(|| text.strip_suffix("ms)"))?;
    Some((timed.rsplit_once(" (")?.1, timed.len()))
}

fn unittest_duration<'a>(text: &'a str, previous: &str) -> Option<(&'a str, usize)> {
    // unittest prints its elapsed time directly below a 70-dash separator.
    if previous.len() != 70 || !previous.bytes().all(|b| b == b'-') {
        return None;
    }
    let timed = text.strip_suffix('s')?;
    let (count, rest) = timed.strip_prefix("Ran ")?.split_once(' ')?;
    let prefix = if count.parse::<usize>().ok()? == 1 {
        "test in "
    } else {
        "tests in "
    };
    Some((rest.strip_prefix(prefix)?, timed.len()))
}

fn rust_test_duration(text: &str) -> Option<(&str, usize)> {
    let timed = text.strip_suffix('s')?;
    let value = if let Some(profile) = timed.strip_prefix("    Finished `") {
        let (_, targets) = profile.split_once("` profile [")?;
        targets.rsplit_once("] target(s) in ")?.1
    } else {
        timed
            .strip_prefix("test result: ")?
            .rsplit_once(" filtered out; finished in ")?
            .1
    };
    Some((value, timed.len()))
}

fn panic_thread_id(text: &str) -> Option<(&str, usize)> {
    // Keep the thread name, source location and panic message verbatim.
    let (prefix, _) = text.split_once(") panicked at ")?;
    let (_, id) = prefix.strip_prefix("thread '")?.rsplit_once("' (")?;
    id.parse::<u64>().ok()?;
    Some((id, prefix.len()))
}

fn probe_endpoint(result: &Value) -> Option<hyper::Uri> {
    if let Some(url) = result["http_endpoint"].as_str() {
        return url.parse().ok();
    }
    // Fixed serve commands can record the probe solely in the host rule.
    let rule = &result["local_dev"]["rule"];
    if rule["mode"] != "serve" {
        return None;
    }
    let port = rule["port"].as_u64()?;
    let path = rule["path"].as_str()?;
    format!("http://127.0.0.1:{port}{path}").parse().ok()
}

fn probe_log<'a>(text: &'a str, host: &str) -> Option<(&'a str, usize, &'a str)> {
    let (prefix, message) = text.split_once("] ")?;
    let stamp = prefix.strip_prefix(host)?.strip_prefix(" - - [")?;
    matches_timestamp(stamp, b"dd/aaa/dddd dd:dd:dd").then_some((stamp, prefix.len(), message))
}

// Python's send_error logs a diagnostic immediately before the access line.
// Ignore its timestamp only when the client, probe target and status match.
fn probe_timestamp<'a>(
    text: &'a str,
    following: &str,
    endpoint: &hyper::Uri,
) -> Option<(&'a str, usize)> {
    let host = endpoint.host()?.trim_matches(['[', ']']);
    let (stamp, end, message) = probe_log(text, host)?;
    let (access, code) = if let Some(error) = message.strip_prefix("code ") {
        let (code, _) = error.split_once(", message ")?;
        let (_, _, access) = probe_log(following.lines().next()?, host)?;
        (access, Some(code))
    } else {
        (message, None)
    };
    let response = access
        .strip_prefix("\"GET ")?
        .strip_prefix(endpoint.path_and_query()?.as_str())?
        .strip_prefix(" HTTP/1.1\" ")?;
    if let Some(code) = code {
        code.parse::<u16>().ok()?;
        response.strip_prefix(code)?.strip_prefix(' ')?;
    }
    Some((stamp, end))
}

fn matches_timestamp(stamp: &str, pattern: &[u8]) -> bool {
    stamp.len() == pattern.len()
        && stamp.bytes().zip(pattern).all(|(c, &field)| match field {
            b'd' => c.is_ascii_digit(),
            b'a' => c.is_ascii_alphabetic(),
            _ => c == field,
        })
}

// npm uses an ISO timestamp with underscores in the sandbox HOME. Only
// recognize this suffix immediately after the exact scratch directory.
fn npm_log_timestamp(text: &str) -> Option<(&str, usize)> {
    let (prefix, index) = text.strip_suffix(".log")?.rsplit_once("-debug-")?;
    let stamp = prefix.strip_prefix("/.npm/_logs/")?;
    let pattern = b"dddd-dd-ddTdd_dd_dd_dddZ";
    index.parse::<u32>().ok()?;
    matches_timestamp(stamp, pattern).then_some((stamp, prefix.len()))
}

fn report_parts<'a>(
    output: &'a str,
    tap: bool,
    spec: bool,
    listener: Option<&hyper::Uri>,
    after_scratch: bool,
) -> Vec<OutputPart<'a>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    let mut previous = "";
    for line in output.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        let duration = if tap {
            // Node also prefixes test logs with "# ". Only the summary follows
            // the test counts or ends the TAP stream.
            text.strip_prefix("# duration_ms ")
                .filter(|_| previous.starts_with("# todo ") || offset + line.len() == output.len())
                .or_else(|| {
                    let indent = previous.strip_suffix("---")?;
                    if indent.is_empty() || !indent.trim().is_empty() {
                        return None;
                    }
                    text.strip_prefix(indent)?.strip_prefix("duration_ms: ")
                })
                .map(|value| (value, text.len()))
        } else if spec {
            spec_duration(text, previous)
        } else {
            unittest_duration(text, previous).or_else(|| rust_test_duration(text))
        };
        let npm_log = if after_scratch && offset == 0 {
            npm_log_timestamp(text)
        } else {
            None
        };
        let field = duration
            .filter(|(s, _)| s.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0))
            .or_else(|| panic_thread_id(text))
            .or_else(|| probe_timestamp(text, &output[offset + line.len()..], listener?))
            .or(npm_log);
        if let Some((value, end)) = field {
            let end = offset + end;
            parts.push(OutputPart::Text(&output[start..end - value.len()]));
            parts.push(OutputPart::ReportMetadata);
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
    let in_word = |c: char| {
        c.is_alphanumeric() || c == '_' || (name == "PYTHONPATH" && matches!(c, '-' | '.'))
    };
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

fn sandbox(runtime: &Runtime, index: usize) -> Option<&crate::commands::SandboxEnvironment> {
    runtime.task_command(index)?.sandbox.get()
}

fn output_parts<'a>(
    runtime: &'a Runtime,
    index: usize,
    result: &'a Value,
) -> Option<impl PartialEq + 'a> {
    let output = result["output"].as_str()?;
    let pid = result["pid"].as_u64()?.to_string();
    let listener = probe_endpoint(result);
    let sandbox = sandbox(runtime, index);
    let tap = output
        .lines()
        .any(|line| matches!(line, "TAP version 13" | "TAP version 14"));
    let spec = output.contains("ℹ duration_ms ");
    let parts = |(i, text)| {
        let mut parts = report_parts(text, tap, spec, listener.as_ref(), i != 0);
        if let Some(env) = sandbox {
            for (name, value) in &env.assignments {
                mark_token(&mut parts, name, value);
            }
        }
        mark_token(&mut parts, "pid", &pid);
        parts
    };
    Some(match sandbox.and_then(|env| env.scratch.to_str()) {
        Some(path) => output.split(path).enumerate().map(parts).collect(),
        None => vec![parts((0, output))],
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
fn same_records(previous: &Value, current: &Value, key: &str) -> bool {
    fn records<'a>(result: &'a Value, key: &'a str) -> impl Iterator<Item = &'a Value> {
        result[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter(move |record| key != "network_requests" || record["status"] != "stopped")
    }
    fn fields(record: &Value) -> impl Iterator<Item = (&String, &Value)> {
        record
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "automatic_review" | "pid"))
    }
    let mut remaining = records(current, key);
    records(previous, key).all(|x| remaining.next().is_some_and(|y| fields(x).eq(fields(y))))
        && remaining.next().is_none()
}

fn same_outcome(runtime: &Runtime, prior: usize, index: usize, current: &Value) -> bool {
    let (prior, previous) = observation(runtime, prior);
    let previous = previous.as_ref();
    // A changed configured port matters even if the server logs nothing.
    // For port-zero binds compare the request, not the resulting endpoint.
    let listeners = |i| sandbox(runtime, i).map_or(&[][..], |env| env.listener_requests.as_slice());
    if listeners(prior) != listeners(index)
        || (listeners(index).is_empty() && previous["http_endpoint"] != current["http_endpoint"])
    {
        return false;
    }
    if previous["output"] != current["output"] {
        let same = if current["source_url"].is_string() {
            matches!((fixed_get_parts(previous), fixed_get_parts(current)), (Some(a), Some(b)) if a == b)
        } else {
            matches!((output_parts(runtime, prior, previous), output_parts(runtime, index, current)), (Some(a), Some(b)) if a == b)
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
        && same_records(previous, current, "attempts")
        && same_records(previous, current, "network_requests")
}

fn blocker(kind: &str, runtime: &Runtime, index: usize) -> Error {
    let (action, result) = observation(runtime, index);
    let event = &runtime.events[action];
    let args = &event["arguments"];
    let result = result.as_ref();
    let tool = event["tool"].as_str().unwrap();
    let target = match tool {
        "run_command" => &args["argv"],
        "read_patch_source" => &args["path"],
        "apply_patch" => &args["changes"][0]["path"],
        "web_search" => &result["provider"],
        _ => &Value::Null,
    };
    let http = |record: &Value| {
        record["http_status"]
            .as_u64()
            .map(|code| format!(" (HTTP {code})"))
            .unwrap_or_default()
    };
    let detail = if let Some(attempt) = failed_search_attempt(result) {
        format!(
            "{tool} {} returned {}{}. {}",
            attempt["provider"],
            attempt["status"],
            http(attempt),
            attempt["error"].as_str().unwrap_or_default()
        )
    } else if let Some(request) = failed_request(result) {
        format!(
            "{tool} network request {}{}. {target} {}",
            request["status"],
            http(request),
            request["error"].as_str().unwrap_or_default()
        )
    } else if let Some(error) = fixed_get_error(result) {
        format!("{tool} {target} retrieval failed. {error}")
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
        if matches!(
            event["tool"].as_str(),
            Some("run_command" | "wait_command" | "stop_command")
        ) && result["executed"] == true
        {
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
    fn repeated_quiet_waits_are_not_failures() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for i in 0..=MAX_FAILURES {
            runtime.events.push(json!({
                "tool":"wait_command", "arguments":{"process_id":1},
                "result":{"status":"running","process_id":1,"executed":true,"output":""}
            }));
            progress.observe(&runtime, i).unwrap();
        }
    }

    #[test]
    fn repeated_failures_count_across_yields_and_quiet_polls() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        // The first diagnostic changes. The next four failures are equivalent
        // regardless of when the output arrived or which call collected it.
        for id in 1..=5 {
            let pid = 100 + id;
            let prefix = if id == 1 { "old" } else { "new" };
            let args = json!({"argv":["check"],"yield_time_ms":250 * id});
            let mut failure = json!({
                "status":"failed","executed":true,"exit_code":1,"pid":pid,
                "output":format!("{prefix} FAIL {pid}\n")
            });
            let event = if id == 3 {
                json!({"tool":"run_command","arguments":args,"result":failure})
            } else {
                let split = id <= 2;
                let start = runtime.events.len();
                runtime.events.push(json!({
                    "tool":"run_command","arguments":args,
                    "result":{"status":"running","executed":true,"pid":pid,
                        "process_id":id,"output":if split { prefix } else { "" }}
                }));
                progress.observe(&runtime, start).unwrap();
                runtime.events.push(json!({
                    "tool":"wait_command","arguments":{"process_id":id},
                    "result":{"status":"running","executed":true,"pid":pid,
                        "process_id":id,"output":""}
                }));
                progress.observe(&runtime, start + 1).unwrap();
                failure["process_id"] = json!(id);
                if split {
                    failure["output"] = json!(format!(" FAIL {pid}\n"));
                }
                json!({"tool":"wait_command","arguments":{"process_id":id},"result":failure})
            };
            let index = runtime.events.len();
            runtime.events.push(event.clone());
            let outcome = progress.observe(&runtime, index);
            if id == 5 {
                let error = outcome.unwrap_err().to_string();
                assert!(
                    error.contains("run_command") && error.contains("check"),
                    "{error}"
                );
            } else {
                outcome.unwrap();
            }
            assert_eq!(runtime.events[index], event);
        }
    }

    #[test]
    fn varying_stream_cleanup_does_not_reset_a_stable_command_failure() {
        for (upstream, last) in [(false, 3), (true, 4)] {
            let mut runtime = runtime();
            let mut progress = Progress::default();
            for i in 0..=last {
                let mut requests = Vec::new();
                if i % 2 == 0 {
                    requests.push(json!({"status":"stopped","scope":{"host":"other.example"}}));
                }
                if upstream {
                    let code = if i == 0 { 502 } else { 503 };
                    requests.push(json!({"status":"failed","http_status":code}));
                }
                let mut result = json!({"status":"failed","exit_code":1});
                if !requests.is_empty() {
                    result["network_requests"] = json!(requests);
                }
                runtime.events.push(json!({
                    "tool":"run_command","arguments":{"argv":["npm","test"]},"result":result
                }));
                let outcome = progress.observe(&runtime, i);
                assert_eq!(runtime.events[i]["result"], result);
                if i == last {
                    let error = outcome.unwrap_err().to_string();
                    assert_eq!(error.contains("HTTP 503"), upstream, "{error}");
                } else {
                    outcome.unwrap();
                }
            }
        }
    }

    fn check_test_retries(argv: Value, report: impl Fn(usize, usize, usize) -> String) {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for (i, (log, actual)) in [(1, 1), (2, 1), (2, 2), (2, 2), (2, 2), (2, 2)]
            .into_iter()
            .enumerate()
        {
            let output = report(i, log, actual);
            runtime.events.push(json!({
                "tool":"run_command","arguments":{"argv":argv},
                "result":{"status":"failed","pid":100+i,"exit_code":1,"output":output}
            }));
            let outcome = progress.observe(&runtime, i);
            if i > 0 {
                assert_eq!(
                    same_outcome(&runtime, i - 1, i, &runtime.events[i]["result"]),
                    i >= 3,
                    "{argv} at {i}"
                );
            }
            if i == 5 {
                assert!(matches!(outcome, Err(Error::Limit(_))), "{argv}");
            } else {
                outcome.unwrap();
            }
            assert_eq!(runtime.events[i]["result"]["output"], output);
        }
    }

    #[test]
    fn rust_test_retries_keep_diagnostics_and_assertions_across_threads_and_timings() {
        check_test_retries(json!(["cargo", "test", "--offline"]), |i, log, actual| {
            format!(
                "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.0{i}s
     Running unittests src/lib.rs (target/debug/deps/example-123)

running 1 test
test check ... FAILED

failures:

---- check stdout ----
operation finished in {log}.00s
thread 'check' (12345{i}) panicked at src/lib.rs:1:22:
assertion `left == right` failed
  left: {actual}
 right: 3

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.{i}0s
"
            )
        });
    }

    #[test]
    fn fixed_http_retries_ignore_only_the_configured_probe_timestamp() {
        for resolved in [false, true] {
            let mut runtime = runtime();
            let mut progress = Progress::default();
            for i in 0..5 {
                let other = usize::from(i > 0);
                let mut result = json!({
                    "status":"failed", "executed":true, "pid":100+i,
                    "http_status":200, "body_matched":false,
                    "output":format!(
                        "127.0.0.1 - - [22/Dec/2026 01:22:0{other}] \"GET /ready?v=2 HTTP/1.1\" 200 -\n\
                         127.0.0.1 - - [22/Dec/2026 01:22:1{i}] \"GET /ready?v=1 HTTP/1.1\" 200 -\n"
                    )
                });
                if resolved {
                    result["http_endpoint"] = json!("http://127.0.0.1:8080/ready?v=1");
                } else {
                    result["local_dev"] =
                        json!({"rule":{"mode":"serve","port":8080,"path":"/ready?v=1"}});
                }
                runtime.events.push(json!({
                    "tool":"run_command", "arguments":{"argv":["python3","app.py"]}, "result":result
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
    }

    #[test]
    fn probe_retries_ignore_paired_send_error_timestamps_but_keep_diagnostics() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for i in 0..6 {
            let other = usize::from(i > 0);
            let message = if i < 2 { "Missing" } else { "File not found" };
            let result = json!({
                "status":"failed", "executed":true, "pid":100+i, "http_status":404,
                "http_endpoint":"http://127.0.0.1:8080/ready",
                "output":format!(
                    "127.0.0.1 - - [22/Dec/2026 01:22:0{other}] code 404, message Missing\n\
                     127.0.0.1 - - [22/Dec/2026 01:22:01] \"GET /other HTTP/1.1\" 404 -\n\
                     127.0.0.1 - - [22/Dec/2026 01:22:1{i}] code 404, message {message}\n\
                     127.0.0.1 - - [22/Dec/2026 01:22:1{i}] \"GET /ready HTTP/1.1\" 404 -\n"
                )
            });
            runtime.events.push(json!({
                "tool":"run_command", "arguments":{"argv":["python3","app.py"]}, "result":result
            }));
            let outcome = progress.observe(&runtime, i);
            if i > 0 {
                assert_eq!(same_outcome(&runtime, i - 1, i, &result), i >= 3);
            }
            if i == 5 {
                assert!(matches!(outcome, Err(Error::Limit(_))));
            } else {
                outcome.unwrap();
            }
            assert_eq!(runtime.events[i]["result"], result);
        }
    }

    #[test]
    fn session_http_retries_keep_explicit_ports_and_other_diagnostics() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for i in 0..7 {
            let port = if i == 0 { 50000 } else { 50001 };
            let other = if i < 2 { 8080 } else { 8081 };
            let diagnostic = if i < 3 { 1 } else { 2 };
            let result = json!({
                "status":"failed", "executed":true, "pid":100+i, "server_stopped":true,
                "http_endpoint":format!("http://127.0.0.1:{port}/ready"),
                "http_status":200, "body_matched":false,
                "error":"Expected HTTP 200 and configured body text, got HTTP 200, body matched: false",
                "output":format!("{port}
upstream 127.0.0.1:{other}
127.0.0.1 - - [22/Dec/2026 01:22:0{diagnostic}] \"GET /other HTTP/1.1\" 500 -
127.0.0.1 - - [22/Dec/2026 01:22:1{i}] \"GET /ready HTTP/1.1\" 200 -
")
            });
            runtime.events.push(json!({
                "tool":"run_command", "arguments":{"argv":["python3","app.py"],
                    "local_http":{"path":"/ready","expect":"ok"}}, "result":result
            }));
            let outcome = progress.observe(&runtime, i);
            if i == 6 {
                assert!(matches!(outcome, Err(Error::Limit(_))));
            } else {
                outcome.unwrap();
            }
            assert_eq!(runtime.events[i]["result"], result);
        }
    }

    #[test]
    fn spec_retries_ignore_timings_in_titles_summary_and_failure_recap() {
        check_test_retries(json!(["node", "--test"]), |i, log, actual| {
            format!(
                "log ({log}ms)
  ✔ passes (0.{i}ms)
  ﹣ skipped (0.{i}ms) # SKIP
✖ fails (1.{i}ms)
ℹ todo 0
ℹ duration_ms {i}.75

✖ failing tests:

test at fail.test.js:2:1
✖ fails (1.{i}ms)
  AssertionError: expected ({actual}ms)
"
            )
        });
    }

    #[test]
    fn unittest_retries_ignore_only_the_summary_duration() {
        for count in ["1 test", "2 tests"] {
            check_test_retries(json!(["python3", "-m", "unittest"]), |i, log, actual| {
                format!(
                    "Ran 1 test in {log}.000s
AssertionError: {actual}.000s != 1.000s

----------------------------------------------------------------------
Ran {count} in 0.00{i}s

FAILED (failures=1)
"
                )
            });
        }
    }

    #[test]
    fn tap_retries_ignore_test_and_total_timings_but_keep_assertion_details() {
        check_test_retries(
            json!(["node", "--test", "--test-reporter=tap", "fail.test.js"]),
            |i, log, actual| {
                format!(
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
                )
            },
        );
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
                assert_eq!(
                    same_outcome(&runtime, i - 1, i, &runtime.events[i]["result"]),
                    i >= 4
                );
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
    fn fixed_get_retries_count_invalid_redirects_even_when_curl_passes() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        let error = "HTML redirect has no valid Location";
        for i in 0..4 {
            let result = json!({
                "status":"passed","executed":true,"exit_code":0,"pid":100+i,
                "source_url":"https://example.org/","http_status":302,
                "content_format":"html_redirect","error":error
            });
            runtime.events.push(json!({
                "tool":"run_command", "arguments":{"argv":["curl","https://example.org/"]},
                "result":result
            }));
            let outcome = progress.observe(&runtime, i);
            if i == 3 {
                let Err(Error::Limit(detail)) = outcome else {
                    panic!("expected stalled retrieval");
                };
                assert!(detail.contains("retrieval failed"), "{detail}");
                assert!(detail.contains(error), "{detail}");
            } else {
                outcome.unwrap();
            }
            assert_eq!(runtime.events[i]["result"], result);
        }
    }

    fn fallback_search(results: Value) -> Value {
        let result = crate::web_search::combine(
            json!({"status":"failed","executed":true,"http_status":503,"error":"Unavailable"}),
            json!({"status":"ok","executed":true,"http_status":200,"results":results}),
            false,
        );
        json!({"tool":"web_search","arguments":{"query":"docs"},"result":result})
    }

    #[test]
    fn equivalent_retries_report_failed_search_attempts_despite_successful_fallback() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        let search = fallback_search(json!([]));
        assert_eq!(search["result"]["status"], "ok");
        for i in 0..4 {
            runtime.events.push(search.clone());
            let outcome = progress.observe(&runtime, i);
            assert_eq!(runtime.events[i], search);
            if i == 3 {
                let error = outcome.unwrap_err().to_string();
                for detail in ["web_search", "Exa", "HTTP 503", "Unavailable"] {
                    assert!(error.contains(detail), "{error}");
                }
            } else {
                outcome.unwrap();
            }
        }
    }

    #[test]
    fn changed_fallback_results_clear_failures_until_results_repeat() {
        let mut runtime = runtime();
        let mut progress = Progress::default();
        for (i, page) in [1, 2, 3, 4, 4, 4, 4].into_iter().enumerate() {
            let start = runtime.events.len();
            runtime.events.push(fallback_search(json!([{
                "url":format!("https://docs.test/{page}")
            }])));
            runtime.events.push(json!({
                "tool":"read_patch_source","arguments":{"path":"missing"},
                "result":{"status":"failed","error":"missing file"}
            }));
            let outcome = progress.observe(&runtime, start);
            if i == 6 {
                assert!(outcome.unwrap_err().to_string().contains("Exa"));
            } else {
                outcome.unwrap();
            }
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
                "result":{"status":"passed","source_url":"https://example.org/","http_status":302,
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
