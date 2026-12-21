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
            let success = !refused && matches!(result["status"].as_str(), Some("ok" | "passed"));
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

// Compare the text around standalone occurrences of this command's own PID.
// Keep other numbers (including test names and counts) and the raw ledger intact.
fn pid_parts<'a>(output: &'a str, pid: &str) -> Vec<&'a str> {
    let in_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, _) in output.match_indices(pid) {
        let end = i + pid.len();
        if output[..i].ends_with(in_word) || output[end..].starts_with(in_word) {
            continue;
        }
        parts.push(&output[start..i]);
        start = end;
    }
    parts.push(&output[start..]);
    parts
}

// Split on the exact scratch path before comparing PIDs. Keep filenames and
// unrelated paths, and distinguish a scratch path from a PID in the same spot.
fn output_parts(runtime: &Runtime, index: usize) -> Option<Vec<Vec<&str>>> {
    let result = &runtime.events[index]["result"];
    let output = result["output"].as_str()?;
    let pid = result["pid"].as_u64()?.to_string();
    let scratch = runtime
        .task_command(index)
        .and_then(|command| command.scratch_path());
    Some(match scratch {
        Some(path) => output.split(path).map(|s| pid_parts(s, &pid)).collect(),
        None => vec![pid_parts(output, &pid)],
    })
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
        "body_matched",
        "bytes",
        "provider",
        "results",
        "attempts",
        "network_requests",
    ]
    .iter()
    .all(|&key| previous[key] == current[key])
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
    let detail = format!(
        "{tool} {target} returned {}. {}",
        result["status"],
        result["error"].as_str().unwrap_or_default()
    );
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
