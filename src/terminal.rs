//! Terminal adapter helpers. Untrusted text never emits terminal controls.
use crate::Cancellation;
use serde_json::Value;
use std::{fmt::Write as _, io::Write};

pub fn text(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            // escape_debug uses Unicode printability, including invisible/bidi
            // format characters. Keep ordinary quotes/backslashes unchanged.
            if matches!(c, '\n' | '\t' | '\\' | '\'' | '"')
                || c.escape_debug().to_string() == c.to_string()
            {
                c.to_string()
            } else {
                format!("\\x{:02x}", c as u32)
            }
        })
        .collect()
}
pub fn show(value: &str) {
    println!("{}", text(value));
}
pub fn input(prompt: &str, cancel: &Cancellation) -> Result<Option<String>, String> {
    read_input(prompt, cancel, true)
}
/// Read a newline-submitted line, discarding any buffered text at EOF.
pub fn submitted_input(prompt: &str, cancel: &Cancellation) -> Result<Option<String>, String> {
    read_input(prompt, cancel, false)
}
fn read_input(
    prompt: &str,
    cancel: &Cancellation,
    accept_eof_text: bool,
) -> Result<Option<String>, String> {
    print!("{prompt}");
    std::io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = Vec::new();
    loop {
        if cancel.is_canceled() {
            return Err("Canceled".into());
        }
        let mut poll = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // Reading one byte avoids buffering past the next approval or prompt.
        if unsafe { libc::poll(&mut poll, 1, 20) } <= 0 {
            continue;
        }
        let mut byte = 0u8;
        let n = unsafe { libc::read(0, (&mut byte as *mut u8).cast(), 1) };
        if n == 0 {
            return if line.is_empty() || !accept_eof_text {
                Ok(None)
            } else {
                String::from_utf8(line).map(Some).map_err(|e| e.to_string())
            };
        }
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.to_string());
        }
        if byte == b'\n' {
            return String::from_utf8(line).map(Some).map_err(|e| e.to_string());
        }
        line.push(byte);
        if line.len() > 65536 {
            return Err("Input exceeds 64 KiB".into());
        }
    }
}
pub fn render(report: &Value) -> String {
    let mut out = format!(
        "\nSession: {}\n",
        report["status"].as_str().unwrap_or("error")
    );
    if let Some(e) = report["error"].as_str() {
        out.push_str(&format!("{e}\n"));
    }
    if let Some(remaining) = report["outstanding"].as_str() {
        writeln!(out, "Outstanding: {remaining}").unwrap();
    }
    if let Some(notes) = report["unverified_notes"]
        .as_array()
        .filter(|n| !n.is_empty())
    {
        out.push_str("\nModel notes before tool results (unverified):\n");
        for note in notes.iter().filter_map(Value::as_str) {
            writeln!(out, "{note}").unwrap();
        }
    }
    if let Some(reply) = report["model_reply"].as_str().filter(|s| !s.is_empty()) {
        out.push_str(&format!(
            "\nModel response (not verification evidence):\n{reply}\n"
        ));
    }
    out.push_str(&format!(
        "\nRecorded execution evidence:\nModified files: {}\n",
        report["modified_files"]
    ));
    let checks = report["checks"].as_array().unwrap();
    if checks
        .iter()
        .any(|event| event["result"]["workspace_mutations_possible"] == true)
    {
        out.push_str("Commands may have changed project files directly. The listed paths come from patches and approved file downloads.\n");
    }
    if checks.is_empty() {
        out.push_str("Verification: not run (no command executed)\n");
    }
    for event in checks {
        let r = &event["result"];
        if let Some(argv) = event["arguments"].get("argv") {
            writeln!(out, "Command argv: {argv}").unwrap();
        }
        if let Some(id) = r
            .get("process_id")
            .or_else(|| event["arguments"].get("process_id"))
        {
            writeln!(out, "  {} process {id}", event["tool"]).unwrap();
        }
        writeln!(
            out,
            "  {}; executed={}; exit={}",
            r["status"], r["executed"], r["exit_code"]
        )
        .unwrap();
        if let Some(omitted) = r.get("omitted_bytes") {
            writeln!(out, "  Output truncated. Omitted {omitted} bytes.").unwrap();
        }
        if let Some(limits) = r.get("download_limits") {
            let maximum = limits["max_size_bytes"]
                .as_u64()
                .map_or_else(|| "unlimited".into(), |n| format!("{n} bytes"));
            out.push_str(&format!(
                "  Download {}. Maximum size = {maximum}. Keep {} bytes free.\n",
                r["path"], limits["min_free_disk_bytes"]
            ));
            if let Some(bytes) = r["bytes"].as_u64() {
                let total = r["total_bytes"]
                    .as_u64()
                    .map_or_else(String::new, |n| format!(" / {n}"));
                out.push_str(&format!("  Transferred {bytes}{total} bytes\n"));
            }
        }
        if let Some(scope) = r.get("local_dev") {
            out.push_str(&format!("  Direct local TCP: {scope}\n"));
            if let Some(endpoint) = r["http_endpoint"].as_str() {
                out.push_str(&format!("  HTTP endpoint: {endpoint}\n"));
            }
            if let Some(matched) = r.get("body_matched") {
                out.push_str(&format!("  Expected body text matched: {matched}\n"));
            }
            if let Some(stopped) = r.get("server_stopped") {
                out.push_str(&format!("  Server job stopped: {stopped}\n"));
            }
        }
        if let Some(scope) = r.get("loopback") {
            out.push_str(&format!("  Loopback relay: {scope}\n"));
        }
        if let Some(code) = r["http_status"].as_u64() {
            out.push_str(&format!("  HTTP {code}"));
            let destination = &r["redirect_location"];
            if destination.is_string() {
                out.push_str(&format!(
                    " redirect to {destination} (separate GET required)"
                ));
            }
            out.push('\n');
        }
        render_review(&mut out, r);
        if let Some(requests) = r["network_requests"].as_array() {
            for request in requests {
                let url = &request["scope"]["url"];
                if request["scope"]["protocol"] == "tcp" {
                    let scope = &request["scope"];
                    out.push_str(&format!(
                        "  Network TCP {}:{} ",
                        scope["host"].as_str().unwrap_or("?"),
                        scope["port"]
                    ));
                } else {
                    out.push_str("  Network GET ");
                }
                if !url.is_null() {
                    out.push_str(&format!("{url} "));
                }
                out.push_str(&request["status"].to_string());
                if request["scope"]["protocol"] == "tcp" {
                    if let Some(duration) = request["scope"]["duration"].as_str() {
                        out.push_str(&format!(" for {duration}"));
                    }
                }
                if let Some(code) = request["http_status"].as_u64() {
                    out.push_str(&format!(" (HTTP {code})"));
                }
                if let Some(error) = request["error"]
                    .as_str()
                    .filter(|_| url.is_null() || request["automatic_review"]["failure"].is_string())
                {
                    out.push_str(&format!(": {error}"));
                }
                out.push('\n');
                render_review(&mut out, request);
            }
        }
        if r["network_requests_truncated"] == true {
            out.push_str("  Network diagnostics truncated. Some events were omitted.\n");
            if let Some(grants) = r.get("session_tcp_grants") {
                for status in ["approved", "reused"] {
                    if grants[status].as_array().is_some_and(|a| !a.is_empty()) {
                        out.push_str(&format!(
                            "  Session TCP grants {status} during this command\n    {}\n",
                            grants[status]
                        ));
                    }
                }
            }
        }
        for key in ["output", "error"] {
            if let Some(s) = r[key].as_str() {
                out.push_str(s);
                out.push('\n');
            }
        }
    }
    for e in report["events"].as_array().unwrap() {
        if matches!(
            e["tool"].as_str(),
            Some("run_command" | "wait_command" | "stop_command")
        ) {
            continue;
        }
        let result = &e["result"];
        if let Some(changes) = result["changes"].as_array() {
            writeln!(
                out,
                "Patch {} (executed={})",
                result["status"].as_str().unwrap_or("unknown"),
                result["executed"]
            )
            .unwrap();
            if let Some(digest) = result["plan_sha256"].as_str() {
                writeln!(out, "  Plan {digest}").unwrap();
            }
            for change in changes {
                write!(
                    out,
                    "  {} {}",
                    crate::runtime::patch::operation_name(&change["op"]).unwrap_or("invalid"),
                    change["path"]
                )
                .unwrap();
                if change["to"].is_string() {
                    write!(out, " -> {}", change["to"]).unwrap();
                }
                writeln!(out, "  {}", change["status"].as_str().unwrap_or("unknown")).unwrap();
                if let Some(mode) = change["mode"].as_u64() {
                    writeln!(out, "    Published mode {mode:04o}").unwrap();
                }
                if let Some(paths) = change["created_directories"].as_array() {
                    for path in paths.iter().filter_map(Value::as_str) {
                        write!(out, "    Created directory {}", serde_json::json!(path)).unwrap();
                        if let Some(mode) = change["created_directory_modes"][path].as_u64() {
                            write!(out, " (mode {mode:04o})").unwrap();
                        }
                        out.push('\n');
                    }
                }
                if change["executed"] == true {
                    writeln!(out, "    Committed {}", change["committed_substeps"]).unwrap();
                }
                if change["before_sha256"].is_string() || change["after_sha256"].is_string() {
                    writeln!(
                        out,
                        "    SHA-256 before {}  published {}",
                        change["before_sha256"], change["after_sha256"]
                    )
                    .unwrap();
                }
                if change["move_incomplete"] == true {
                    out.push_str("    Move incomplete. Inspect both paths before continuing.\n");
                }
                if change["recovery_path"].is_string() {
                    writeln!(out, "    Inspect recovery path {}", change["recovery_path"]).unwrap();
                }
                if change["recovery_name"].is_string() {
                    writeln!(
                        out,
                        "    Parent changed. Inspect {} in the original directory.",
                        change["recovery_name"]
                    )
                    .unwrap();
                }
            }
            if let Some(reason) = result["reason"].as_str() {
                writeln!(out, "  Stop reason {reason}").unwrap();
            }
            if result["error"].is_string() {
                writeln!(out, "  Error {}", result["error"]).unwrap();
            }
            render_review(&mut out, result);
        } else if result["status"] != "ok" {
            out.push_str(&format!("{}: {}\n", e["tool"], result));
        } else if e["tool"] == "web_search" {
            let count = result["results"].as_array().map_or(0, Vec::len);
            let provider = result["provider"].as_str().unwrap_or("Web");
            if let Some(attempts) = result["attempts"].as_array() {
                for attempt in attempts {
                    out.push_str(&format!(
                        "{} search: {}\n",
                        attempt["provider"].as_str().unwrap_or("Web"),
                        attempt["status"].as_str().unwrap_or("unknown")
                    ));
                    render_review(&mut out, attempt);
                }
            }
            out.push_str(&format!("{provider} search returned {count} results\n"));
            render_review(&mut out, result);
        }
    }
    if checks
        .iter()
        .any(|event| event["result"]["server_stopped"] == true)
    {
        out.push_str(
            "For ordinary commands, 'passed' means exit code 0.\n\
             A nonzero exit can still count as 'passed' when Cognix stops the server after verifying HTTP 200 and the expected body text.\n",
        );
    } else {
        out.push_str("Recorded 'passed' means exit code 0.\n");
    }
    text(&out)
}

fn render_review(out: &mut String, result: &Value) {
    let review = &result["automatic_review"];
    if let (Some(decision), Some(reason)) = (review["decision"].as_str(), review["reason"].as_str())
    {
        out.push_str(&format!("  Automatic review {decision}: {reason}\n"));
    }
}
