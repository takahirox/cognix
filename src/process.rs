//! A worker owns the child, sandbox and relays until cleanup. Only the runtime
//! can answer new destination requests or consume a process's output cursor.
use super::*;
use std::os::unix::fs::FileExt;

const MAX_PROCESSES: usize = 64;
const POLL: Duration = Duration::from_millis(5);

fn wait_time(args: &Value) -> Duration {
    let min = if args.get("process_id").is_some() {
        5000
    } else {
        250
    };
    Duration::from_millis(
        args["yield_time_ms"]
            .as_u64()
            .unwrap_or(10_000)
            .clamp(min, 30_000),
    )
}

// Anonymous, append-only scratch keeps the complete stream off the heap and
// outside the project. Positional reads never move the worker's write offset.
pub(crate) struct Transcript {
    pub(crate) file: File,
    pub(crate) started: OnceLock<Value>,
}

impl Transcript {
    fn read(&self, start: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let mut bytes = vec![0; len];
        self.file.read_exact_at(&mut bytes, start)?;
        Ok(bytes)
    }

    // A previous response can end inside a search credential. The runtime
    // masks its prefix there. Check the raw overlap before exposing the rest,
    // including credentials spanning more than two responses.
    fn continuation_len(
        &self,
        start: u64,
        bytes: &[u8],
        keys: [Option<&str>; 4],
    ) -> std::io::Result<usize> {
        if start == 0 || bytes.is_empty() {
            return Ok(0);
        }
        // A shorter credential can be a prefix of another. Match all of
        // them against the original bytes before masking the longest span.
        let mut longest = 0;
        for key in keys.into_iter().flatten() {
            let len = key.len().saturating_sub(1).min(start as usize);
            let before = self.read(start - len as u64, len)?;
            for n in 1..=len {
                let rest = (key.len() - n).min(bytes.len());
                if before.ends_with(&key.as_bytes()[..n])
                    && bytes.starts_with(&key.as_bytes()[n..n + rest])
                {
                    longest = longest.max(rest);
                    break;
                }
            }
        }
        Ok(longest)
    }

    fn collect(
        &self,
        cursor: &mut u64,
        limit: usize,
        result: &mut Value,
        keys: [Option<&str>; 4],
    ) -> std::io::Result<()> {
        let mut end = self.file.metadata()?.len();
        // A pipe read can split a UTF-8 code point. Leave its partial bytes
        // for the next wait, but always flush them on exit.
        if result["status"] == "running" {
            let len = (end - *cursor).min(3) as usize;
            let last = self.read(end - len as u64, len)?;
            if let Some(i) = last.iter().rposition(|b| b & 0xc0 != 0x80) {
                if std::str::from_utf8(&last[i..]).is_err_and(|e| e.error_len().is_none()) {
                    end -= (len - i) as u64;
                }
            }
        }
        let size = (end - *cursor) as usize;
        let bytes = self.read(*cursor, size.min(limit))?;
        if size <= limit && String::from_utf8_lossy(&bytes).len() <= limit {
            let continued = self.continuation_len(*cursor, &bytes, keys)?;
            result["output"] = Value::String(redact_output(
                &bytes,
                keys,
                continued,
                incomplete_output(result),
            ));
        } else {
            // Decode the two ends separately. Invalid bytes can expand into
            // replacement characters, which must also fit the display budget.
            let marker = if limit >= 7 { "\n…\n" } else { "" };
            let budget = limit - marker.len();
            let left = bounded_len(&bytes, budget.div_ceil(2), true);
            let head = &bytes[..left];
            let continued = self.continuation_len(*cursor, head, keys)?;
            let head_text = redact_output(head, keys, continued, true);
            // Include up to three preceding bytes to decode a character
            // crossing the suffix boundary before choosing the cut.
            let window = (budget / 2 + 3).min(size);
            let tail = self.read(end - window as u64, window)?;
            let right = bounded_len(&tail, budget / 2, false);
            let tail = &tail[window - right..];
            let continued = self.continuation_len(end - right as u64, tail, keys)?;
            let tail_text = redact_output(tail, keys, continued, true);
            result["output"] = json!(format!("{}{marker}{}", head_text, tail_text));
            result["truncated"] = json!(true);
            result["omitted_bytes"] = json!(size - left - right);
        }
        *cursor = end;
        Ok(())
    }
}

pub(super) fn incomplete_output(result: &Value) -> bool {
    result["truncated"] == true
        || matches!(
            result["status"].as_str(),
            Some("running" | "stopped" | "limit_reached" | "canceled" | "cleanup_failed")
        )
}

// Always match the original bytes, even inside a previously matched span.
// A complete key can end in its own prefix or overlap another credential.
pub(super) fn redact_output(
    bytes: &[u8],
    keys: [Option<&str>; 4],
    continued: usize,
    incomplete: bool,
) -> String {
    const MASK: &str = "[REDACTED]";
    if keys.iter().all(Option::is_none) {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut output = "*".repeat(continued);
    let mut covered = continued;
    for start in 0..bytes.len() {
        let rest = &bytes[start..];
        let mut len = 0;
        for key in keys.into_iter().flatten().map(str::as_bytes) {
            if rest.starts_with(key) {
                len = len.max(key.len());
            } else if incomplete && key.starts_with(rest) {
                len = rest.len();
            }
        }
        if len == 0 {
            continue;
        }
        if start >= covered {
            output.push_str(&String::from_utf8_lossy(&bytes[covered..start]));
            output.push_str(if len >= MASK.len() { MASK } else { "*" });
        }
        covered = covered.max(start + len);
    }
    output.push_str(&String::from_utf8_lossy(&bytes[covered..]));
    output
}

// Keep a fitting prefix or discard enough leading text for a fitting suffix.
// A replacement character can represent one, two or three raw bytes.
fn bounded_len(bytes: &[u8], limit: usize, head: bool) -> usize {
    let mut remaining = if head {
        limit
    } else {
        String::from_utf8_lossy(bytes).len().saturating_sub(limit)
    };
    let mut cut = 0;
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        if remaining <= valid.len() {
            while !valid.is_char_boundary(remaining) {
                if head {
                    remaining -= 1;
                } else {
                    remaining += 1;
                }
            }
            cut += remaining;
            break;
        }
        cut += valid.len();
        remaining -= valid.len();
        let replacement = char::REPLACEMENT_CHARACTER.len_utf8();
        if head && remaining < replacement {
            break;
        }
        cut += chunk.invalid().len();
        remaining = remaining.saturating_sub(replacement);
    }
    if head { cut } else { bytes.len() - cut }
}

pub(super) struct Process {
    id: Option<u64>,
    cancel: Cancellation,
    worker: Option<JoinHandle<Result<Value, String>>>,
    transcript: Option<Arc<Transcript>>,
    cursor: u64,
    #[cfg(target_os = "macos")]
    proxy: Option<outbound::Proxy>,
    #[cfg(target_os = "macos")]
    parent: ActionPlan,
    #[cfg(target_os = "macos")]
    args: Value,
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.cancel.cancel();
            let _ = worker.join();
        }
    }
}

impl Process {
    #[cfg(target_os = "macos")]
    pub(super) fn blocks_replay(&self, args: &Value) -> bool {
        self.proxy
            .as_ref()
            .is_some_and(|proxy| proxy.blocks_replay(&self.args, args))
    }

    fn finished(&self) -> bool {
        self.worker.as_ref().unwrap().is_finished()
    }

    fn ready(&self, until: Instant) -> bool {
        self.finished()
            || (!self.cancel.is_canceled()
                && Instant::now() >= until
                && self
                    .transcript
                    .as_ref()
                    .is_some_and(|log| log.started.get().is_some()))
    }
}

impl Runtime {
    #[cfg(target_os = "macos")]
    pub(super) fn block_running_proxies(&self, dest: &commands::proxy::Destination) {
        for proxy in self.processes.values().filter_map(|p| p.proxy.as_ref()) {
            proxy.block(dest);
        }
    }

    pub(super) fn start_process(
        &mut self,
        mut command: PreparedCommand,
        plan: &ActionPlan,
        args: &Value,
    ) -> Result<Process, String> {
        self.check_command_root()?;
        if self.processes.len() >= MAX_PROCESSES {
            return Err(
                "Process limit reached (64). Wait for or stop an existing process first.".into(),
            );
        }
        let cancel = self.cancel.child();
        #[cfg(target_os = "macos")]
        let proxy = if command.proxy_conflict().is_none() {
            Some(self.start_proxy(&mut command, args, &cancel)?)
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let _ = (plan, args);
        if command.resumable() {
            command.transcript = Some(Arc::new(Transcript {
                file: tempfile::tempfile().map_err(err)?,
                started: OnceLock::new(),
            }));
        }
        let transcript = command.transcript.clone();
        let process = cancel.clone();
        let session = self.cancel.clone();
        let timeout = self.timeout;
        let limit = self.output_limit;
        #[cfg(test)]
        let interrupt = commands::INTERRUPT_AT.take();
        let worker = thread::Builder::new()
            .spawn(move || {
                #[cfg(test)]
                commands::INTERRUPT_AT.set(interrupt);
                let result = commands::run_prepared(command, &process, timeout, limit);
                // A failed group cleanup must stop the session even if the
                // model has not yet polled this process.
                if matches!(&result, Ok(r) if r["status"] == "cleanup_failed") {
                    session.cancel();
                }
                result
            })
            .map_err(err)?;
        Ok(Process {
            id: None,
            cancel,
            worker: Some(worker),
            transcript,
            cursor: 0,
            #[cfg(target_os = "macos")]
            proxy,
            #[cfg(target_os = "macos")]
            parent: plan.clone(),
            #[cfg(target_os = "macos")]
            args: args.clone(),
        })
    }

    pub(super) fn resume(&mut self, name: &str, args: &Value) -> Result<Process, String> {
        schema::validate(name, args)?;
        let id = args["process_id"].as_u64().unwrap();
        if name == "stop_command" && self.processes.get(&id).is_some_and(Process::finished) {
            return Err(format!(
                "Process {id} has already exited. Use wait_command to collect its result."
            ));
        }
        let job = self
            .processes
            .remove(&id)
            .ok_or_else(|| format!("Unknown or finished process ID {id}"))?;
        if name == "stop_command" {
            job.cancel.cancel();
        }
        Ok(job)
    }

    pub(super) fn wait_sync(&mut self, job: Process, args: &Value) -> Result<Value, String> {
        #[cfg(target_os = "macos")]
        let mut job = job;
        let until = Instant::now() + wait_time(args);
        while !job.ready(until) {
            #[cfg(target_os = "macos")]
            if job.proxy.as_ref().is_some_and(outbound::Proxy::pending) {
                self.poll_proxy_sync(job.proxy.as_mut().unwrap(), &job.parent, &job.args);
                continue;
            }
            thread::sleep(POLL);
        }
        self.collect(job)
    }

    pub(super) async fn wait_reviewed(
        &mut self,
        job: Process,
        args: &Value,
        _history: &[Value],
    ) -> Result<Value, String> {
        #[cfg(target_os = "macos")]
        let mut job = job;
        let until = Instant::now() + wait_time(args);
        while !job.ready(until) {
            #[cfg(target_os = "macos")]
            if job.proxy.as_ref().is_some_and(outbound::Proxy::pending) {
                // Finish this decision before checking the yield time again.
                self.poll_proxy(
                    job.proxy.as_mut().unwrap(),
                    &job.parent,
                    &job.args,
                    _history,
                    &job.cancel,
                )
                .await;
                continue;
            }
            tokio::time::sleep(POLL).await;
        }
        let result = self.collect(job)?;
        Ok(self.reviewed_command_result(result))
    }

    fn collect(&mut self, mut job: Process) -> Result<Value, String> {
        let running = !job.finished() && !job.cancel.is_canceled();
        let mut result = if running {
            job.id.get_or_insert_with(|| {
                self.next_process_id += 1;
                self.next_process_id
            });
            job.transcript
                .as_ref()
                .unwrap()
                .started
                .get()
                .unwrap()
                .clone()
        } else {
            let mut result = job
                .worker
                .take()
                .unwrap()
                .join()
                .map_err(|_| "Command worker failed")??;
            if job.id.is_some() && result["status"] == "canceled" && !self.cancel.is_canceled() {
                result["status"] = json!("stopped");
            }
            result
        };
        if let Some(id) = job.id {
            result["process_id"] = json!(id);
        }
        #[cfg(target_os = "macos")]
        if let Some(proxy) = &job.proxy {
            proxy.report(&mut result);
        }
        if let Some(log) = &job.transcript {
            if result["executed"] == true {
                if let Err(error) = log.collect(
                    &mut job.cursor,
                    self.output_limit,
                    &mut result,
                    self.search_keys(),
                ) {
                    result["error"] = json!(format!("Cannot read command output: {error}"));
                }
            }
        }
        if running {
            self.processes.insert(job.id.unwrap(), job);
        }
        Ok(result)
    }

    pub(super) fn stop_processes(&mut self) {
        for job in self.processes.values() {
            job.cancel.cancel();
        }
        for (id, job) in std::mem::take(&mut self.processes) {
            let mut result = finish_result("stop_command", self.collect(job), &self.cancel);
            if result["status"] == "stopped" {
                result["task_cleanup"] = json!(true);
            }
            self.record_result("stop_command", json!({"process_id":id}), result);
        }
    }
}

#[test]
fn wait_bounds_apply_to_start_and_poll() {
    assert_eq!(wait_time(&json!({})), Duration::from_secs(10));
    assert_eq!(
        wait_time(&json!({"yield_time_ms":1})),
        Duration::from_millis(250)
    );
    assert_eq!(
        wait_time(&json!({"yield_time_ms":0,"process_id":1})),
        Duration::from_secs(5)
    );
    assert_eq!(
        wait_time(&json!({"yield_time_ms":u64::MAX})),
        Duration::from_secs(30)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn task_end_and_session_drop_stop_commands_with_queued_destination_requests() {
    for end_task in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let mut rt = Runtime::new(
            root.path(),
            Box::new(|kind, _| kind != "network"),
            Cancellation::default(),
        )
        .unwrap();
        rt.begin_task();
        let script = "while [ ! -e go ]; do sleep 0.02; done; exec curl -fsS http://pending.test/";
        let first = rt.execute(
            "run_command",
            json!({"argv":["sh","-c",script],"yield_time_ms":250}),
        );
        assert_eq!(first["status"], "running", "{first}");
        let job = &rt.processes[&first["process_id"].as_u64().unwrap()];
        std::fs::write(root.path().join("go"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !job.proxy.as_ref().unwrap().pending() {
            assert!(Instant::now() < deadline, "no destination request");
            thread::sleep(POLL);
        }
        let listener = rt.outbound.listener.clone().unwrap();
        if end_task {
            rt.end_task();
            let result = &rt.events.last().unwrap()["result"];
            assert_eq!(result["status"], "stopped", "{result}");
            assert_eq!(
                result["network_requests"][0]["status"], "stopped",
                "{result}"
            );
        } else {
            drop(rt);
        }
        assert!(listener.upgrade().is_none());
        assert_ne!(
            unsafe { libc::kill(first["pid"].as_i64().unwrap() as i32, 0) },
            0
        );
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn unrelated_review_limit_preserves_an_uncollected_command_result() {
    use super::tests::http_fixture::{FRAMEWORK_PYTHON, Reply, Server};
    use crate::provider::Ollama;

    let root = tempfile::tempdir().unwrap();
    let server = Server::new(|_, _| Reply::json(json!({"error":"usage limit reached"})));
    let mut runtime =
        Runtime::new(root.path(), Box::new(|_, _| false), Cancellation::default()).unwrap();
    runtime.approval_mode = ApprovalMode::Auto;
    runtime.sandbox_mode = SandboxMode::ReadOnly;
    runtime.reviewer = Some(Reviewer::new(
        Ollama::new("reviewer:local", &server.url, Duration::from_secs(3), 8192).unwrap(),
    ));
    runtime.begin_task();
    let script =
        "import os, time\nwhile not os.path.exists('release'): time.sleep(.02)\nprint('done')";
    let start = runtime
        .execute_with_history(
            "run_command",
            json!({"argv":[FRAMEWORK_PYTHON,"-c",script],"yield_time_ms":250}),
            &[],
        )
        .await;
    assert_eq!(start["status"], "running", "{start}");
    let id = start["process_id"].as_u64().unwrap();
    std::fs::write(root.path().join("release"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !runtime.processes[&id].finished() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(POLL).await;
    }

    let patch = json!({"version":2,"changes":[{"op":"add","path":"file","content":"text"}]});
    let limited = runtime
        .execute_with_history("apply_patch", patch, &[])
        .await;
    assert_eq!(limited["status"], "limit_reached", "{limited}");
    runtime.end_task();
    let result = &runtime.events.last().unwrap()["result"];
    assert_eq!(result["process_id"], id);
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["output"], "done\n");
    assert!(result["limit"].is_null());
}

#[test]
fn overlapping_credentials_are_masked_across_waits_and_truncated_tails() {
    use std::io::Write;
    for (first, second) in [("token", "token-extended"), ("token-extended", "token")] {
        let keys = [Some(first), Some(second), None, None];
        let log = Transcript {
            file: tempfile::tempfile().unwrap(),
            started: OnceLock::new(),
        };
        let mut cursor = 0;
        let mut result = json!({"status":"running"});
        (&log.file).write_all(b"01234567890123456789to").unwrap();
        log.collect(&mut cursor, 32, &mut result, keys).unwrap();
        (&log.file).write_all(b"ken-extended").unwrap();
        log.collect(&mut cursor, 32, &mut result, keys).unwrap();
        assert_eq!(result["output"], "************");

        // A 29-byte response keeps 12 bytes on either side of the marker.
        cursor = 0;
        log.collect(&mut cursor, 29, &mut result, keys).unwrap();
        assert_eq!(result["output"], "012345678901\n…\n************");
    }
}

#[test]
fn truncation_keeps_complete_multibyte_characters_and_counts_raw_bytes() {
    use std::io::Write;
    let log = Transcript {
        file: tempfile::tempfile().unwrap(),
        started: OnceLock::new(),
    };
    let mut cursor = 0;
    for (input, head) in [
        ("0123456789界🚀", "01234"),
        ("0123界56789界🚀", "0123"),
        ("01🚀56789界🚀", "01"),
    ] {
        (&log.file).write_all(input.as_bytes()).unwrap();
        let mut result = json!({"status":"running"});
        log.collect(&mut cursor, 15, &mut result, [None; 4])
            .unwrap();
        assert_eq!(result["output"], format!("{head}\n…\n🚀"));
        assert_eq!(
            result["omitted_bytes"],
            input.len() - head.len() - "🚀".len()
        );
    }
}

#[test]
fn transcript_preserves_raw_bytes_across_response_boundaries() {
    use std::io::Write;
    let log = Transcript {
        file: tempfile::tempfile().unwrap(),
        started: OnceLock::new(),
    };
    let keys = [Some("test-secret"), None, None, None];
    let mut cursor = 0;
    let mut result = json!({"status":"running"});
    (&log.file).write_all(b"test-").unwrap();
    log.collect(&mut cursor, 32, &mut result, keys).unwrap();
    (&log.file).write_all(b"secret \xe2\x82").unwrap();
    log.collect(&mut cursor, 32, &mut result, keys).unwrap();
    assert_eq!(result["output"], "****** ");
    (&log.file).write_all(b"\xac").unwrap();
    log.collect(&mut cursor, 32, &mut result, keys).unwrap();
    assert_eq!(result["output"], "€");
    (&log.file).write_all(&[0xff; 12]).unwrap();
    log.collect(&mut cursor, 16, &mut result, keys).unwrap();
    assert_eq!(result["output"], "��\n…\n�");
    assert_eq!(result["omitted_bytes"], 9);
    assert_eq!(log.read(0, 15).unwrap(), "test-secret €".as_bytes());
}
