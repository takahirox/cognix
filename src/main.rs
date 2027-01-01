mod model_provisioning;
mod ollama_server;

use cognix::cli::Args;
use cognix::{
    Cancellation,
    agent::Agent,
    commands,
    provider::Ollama,
    review::Reviewer,
    runtime::{ApprovalMode, ESCALATED_COMMAND, Runtime},
    terminal::{input, render, show, submitted_input},
};
use serde_json::Value;
use std::{
    sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};
use tokio::signal::unix::{SignalKind, signal};

#[tokio::main]
async fn main() {
    let args = Args::try_parse_configured(std::env::args_os()).unwrap_or_else(|e| e.exit());
    std::process::exit(run(args).await);
}
async fn run(args: Args) -> i32 {
    let cancel = Cancellation::default();
    let status = Arc::new(AtomicI32::new(0));
    if let Err(e) = watch_signals(cancel.clone(), status.clone()) {
        show(&format!("Cannot install cancellation handlers: {e}"));
        return 1;
    }
    let code = match session(args, &cancel).await {
        Ok(code) => code,
        Err(e) => {
            show(&format!("Error: {e}"));
            1
        }
    };
    match status.load(Ordering::SeqCst) {
        0 => code,
        signal_status => signal_status,
    }
}

fn watch_signals(cancel: Cancellation, status: Arc<AtomicI32>) -> std::io::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    tokio::spawn(async move {
        let received = tokio::select! {
            _ = interrupt.recv() => libc::SIGINT,
            _ = terminate.recv() => libc::SIGTERM,
            _ = hangup.recv() => libc::SIGHUP,
        };
        status.store(128 + received, Ordering::SeqCst);
        cancel.cancel();
    });
    Ok(())
}

fn startup_timeout(dev: bool) -> Result<Duration, String> {
    let override_value = dev
        .then(|| std::env::var_os("COGNIX_DEV_STARTUP_TIMEOUT"))
        .flatten()
        .filter(|value| !value.is_empty());
    if let Some(value) = override_value {
        return value
            .to_str()
            .filter(|value| !value.starts_with('0') && value.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| (1..=300).contains(seconds))
            .map(Duration::from_secs)
            .ok_or_else(|| "COGNIX_DEV_STARTUP_TIMEOUT must be 1–300 seconds".into());
    }
    Ok(Duration::from_secs(30))
}

fn configure_session(
    args: &mut Args,
    cancel: &Cancellation,
    model_timeout: Duration,
) -> Result<(Runtime, Ollama), String> {
    if args.task.as_ref().is_some_and(|s| s.trim().is_empty()) {
        return Err("--task must contain a request".into());
    }
    let mut runtime = Runtime::new(&args.root, Box::new(|_, _| false), cancel.clone())?
        .with_cancellable_approval(Box::new(|kind, preview, action_cancel| {
            show(&format!("\nProposed {kind}:\n{preview}"));
            submitted_input("Approve this action? [y/N] ", action_cancel)
                .ok()
                .flatten()
                .is_some_and(|s| {
                    if kind == ESCALATED_COMMAND {
                        s == "y"
                    } else {
                        s.trim().eq_ignore_ascii_case("y")
                    }
                })
        }));
    runtime.full_patch_plan = args.full_patch_plan;
    if args.approval_mode != ApprovalMode::FullAccess {
        for rule in &args.allow_command {
            runtime.allow_command(rule)?;
        }
    }
    runtime.approval_mode = args.approval_mode;
    let key_configured = args.brave_api_key.is_some() || args.exa_api_key.is_some();
    runtime.set_brave_api_keys(
        args.brave_api_key.take(),
        args.overridden_brave_api_key.take(),
    );
    runtime.set_exa_api_keys(args.exa_api_key.take(), args.overridden_exa_api_key.take());
    if key_configured {
        if let Some(reason) = runtime.search_unavailability() {
            show(reason);
        }
    }
    runtime.sandbox_mode = args.sandbox_mode;
    runtime.download = args.download;
    runtime.download_progress = |bytes, total| match total {
        Some(total) => show(&format!("Downloading {bytes} / {total} bytes")),
        None => show(&format!("Downloading {bytes} bytes")),
    };
    runtime.denied_network_origins = args.deny_network.clone();
    runtime.loopback = args.allow_loopback.take();
    runtime.local_dev = args.allow_local_dev.take();
    if runtime
        .local_dev
        .as_ref()
        .is_some_and(commands::LocalDevPolicy::is_session)
    {
        show(
            "Local development enabled for this session. Any workspace program can listen on TCP and exchange data with existing local services on this Mac. A wildcard bind may make the server reachable from the LAN while the command runs. Programs can also listen and connect to Unix sockets in the project and private scratch directory. In auto mode this permission adds no per-command review. Public destinations still require approval.",
        );
    }
    if args.approval_mode == ApprovalMode::FullAccess {
        show(
            "WARNING: Full access is enabled. Commands can read and change files outside the project, use the network and inherit your environment without approval.",
        );
    }
    runtime.timeout = Duration::from_secs(args.command_timeout as u64);
    runtime.output_limit = args.output_limit;
    let mut provider = Ollama::new(&args.model, &args.ollama_url, model_timeout, args.num_ctx)
        .map_err(|e| e.to_string())?;
    if let Some(limit) = args.num_predict {
        provider.num_predict = limit;
    }
    runtime.ollama_port = reqwest::Url::parse(provider.endpoint())
        .ok()
        .and_then(|url| url.port_or_known_default())
        .ok_or("Invalid Ollama URL")?;
    Ok((runtime, provider))
}

async fn session(mut args: Args, cancel: &Cancellation) -> Result<i32, String> {
    let model_timeout = Duration::from_secs(args.model_timeout as u64);
    let (mut runtime, mut provider) = configure_session(&mut args, cancel, model_timeout)?;
    let initial_version_timeout = if args.dev_launcher {
        Duration::from_secs(1)
    } else {
        model_timeout
    };
    let (version, owned_server) = ollama_server::ensure_ready(
        provider.endpoint(),
        initial_version_timeout,
        startup_timeout(args.dev_launcher)?,
        cancel,
    )
    .await
    .map_err(|e| e.to_string())?;
    provider.version = version;
    if args.dev_launcher && owned_server.is_none() {
        show(&format!("Reusing Ollama at {}", provider.endpoint()));
    }
    show(&format!(
        "Project: {}\nChecking local model {} and tool calling...",
        runtime.root.display(),
        args.model
    ));
    model_provisioning::prepare(&mut provider, true, cancel).await?;
    provider
        .probe_tool_calls(cancel)
        .await
        .map_err(|e| e.to_string())?;
    if args.approval_mode == ApprovalMode::Auto {
        let model = args.reviewer_model();
        let review_provider = async {
            let mut reviewer = Ollama::new(model, provider.endpoint(), model_timeout, args.num_ctx)
                .map_err(|e| e.to_string())?;
            // The working model already satisfies the reviewer's requirements.
            if !provider.matches_model(model) {
                model_provisioning::prepare(&mut reviewer, false, cancel).await?;
            }
            Ok::<_, String>(reviewer)
        }
        .await;
        match review_provider {
            Ok(provider) => {
                show(&format!("Automatic review model: {model}"));
                runtime.reviewer = Some(Reviewer::new(provider));
            }
            Err(error) if cancel.is_canceled() => return Err(error),
            Err(error) => show(&format!(
                "Automatic reviewer {model:?} unavailable. Actions requiring approval will ask for confirmation except escalation requests, which will be blocked. {error}"
            )),
        }
    }
    show(&format!(
        "Ollama {}; model {}. Ctrl-C cancels. /exit quits.",
        provider.version, args.model
    ));
    let mut agent = Agent::new(provider, runtime);
    agent.max_steps = args.max_steps;
    agent.activity = Box::new(show);
    loop {
        if cancel.is_canceled() {
            show(&render(&agent.report(
                "canceled",
                Some("Interrupted".into()),
                "",
            )));
            return Ok(130);
        }
        let task = match &args.task {
            Some(t) => t.clone(),
            None => match input("\n> ", cancel) {
                Ok(Some(s)) => s.trim().to_owned(),
                Ok(None) => return Ok(0),
                Err(e) => {
                    let canceled = cancel.is_canceled();
                    show(&render(&agent.report(
                        if canceled { "canceled" } else { "error" },
                        Some(e),
                        "",
                    )));
                    return Ok(if canceled { 130 } else { 1 });
                }
            },
        };
        if args.task.is_none() && task == "/exit" {
            return Ok(0);
        }
        if task.is_empty() {
            continue;
        }
        let report = agent.run(&task).await;
        show(&render(&report));
        if report["status"] != "final_answer" {
            return Ok(if report["status"] == "canceled" {
                130
            } else {
                1
            });
        }
        if args.task.is_some() {
            return Ok(single_task_exit_code(&agent.runtime.events));
        }
    }
}

fn single_task_exit_code(events: &[Value]) -> i32 {
    let failed = events.iter().any(|event| {
        let result = &event["result"];
        let success = match result["status"].as_str() {
            Some("ok" | "passed" | "running") => true,
            Some("stopped") => {
                event["tool"] == "stop_command"
                    && result["task_cleanup"] != true
                    && result["error"].is_null()
            }
            _ => false,
        };
        !success
            || result["attempts"]
                .as_array()
                .is_some_and(|attempts| attempts.iter().any(|attempt| attempt["status"] != "ok"))
            || result["network_requests"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|request| {
                    matches!(
                        request["status"].as_str(),
                        Some("denied" | "not_run" | "failed")
                    )
                })
    });
    i32::from(failed)
}

#[test]
fn ordinary_sandbox_protects_the_configured_ollama_port() {
    use clap::Parser;
    let root = tempfile::tempdir().unwrap();
    let mut args = Args::try_parse_from([
        "cognix",
        "--root",
        root.path().to_str().unwrap(),
        "--model",
        "fixture:local",
        "--ollama-url",
        "http://localhost:18002",
    ])
    .unwrap();
    let (runtime, _) =
        configure_session(&mut args, &Cancellation::default(), Duration::from_secs(1)).unwrap();
    assert!(runtime.loopback.is_none() && runtime.local_dev.is_none());
    assert_eq!(runtime.ollama_port, 18002);
}

#[test]
fn single_task_exit_code_keeps_teardown_separate_from_command_and_network_failures() {
    use serde_json::json;

    let build = json!({"tool":"run_command","result":{"status":"passed","exit_code":0}});
    assert_eq!(single_task_exit_code(std::slice::from_ref(&build)), 0);
    let started = json!({"tool":"run_command","result":{"status":"running","process_id":1}});
    let done =
        json!({"tool":"wait_command","result":{"status":"passed","process_id":1,"exit_code":0}});
    assert_eq!(single_task_exit_code(&[started, done]), 0);
    let mut event = build.clone();
    for requests in [
        json!([{"status":"stopped"}]),
        json!([{"status":"approved"},{"status":"stopped"}]),
        json!([{"status":"reused"},{"status":"stopped"}]),
    ] {
        event["result"]["network_requests"] = requests;
        assert_eq!(single_task_exit_code(std::slice::from_ref(&event)), 0);
    }
    for status in ["failed", "denied", "not_run"] {
        event["result"]["network_requests"][0]["status"] = json!(status);
        assert_eq!(
            single_task_exit_code(&[event.clone(), build.clone()]),
            1,
            "{status}"
        );
    }
    event["result"] =
        json!({"status":"failed","exit_code":1,"network_requests":[{"status":"stopped"}]});
    assert_eq!(single_task_exit_code(&[event]), 1);
}

#[test]
fn single_task_exit_code_only_accepts_successful_explicit_stops() {
    use serde_json::json;

    let stop = json!({"tool":"stop_command","result":{"status":"stopped","exit_code":-9}});
    for status in ["denied", "not_run", "failed"] {
        let mut event = stop.clone();
        event["result"]["network_requests"] = json!([{"status":status}]);
        assert_eq!(single_task_exit_code(&[event]), 1, "{status}");
    }
    for result in [
        json!({"status":"failed","executed":false,"error":"Unknown or finished process ID 1"}),
        json!({"status":"cleanup_failed"}),
        json!({"status":"stopped","error":"Cannot read command output"}),
        json!({"status":"stopped","task_cleanup":true}),
    ] {
        assert_eq!(
            single_task_exit_code(&[json!({"tool":"stop_command","result":result})]),
            1
        );
    }
}

#[test]
fn single_task_exit_code_accounts_for_search_attempts_after_successful_fallback() {
    use serde_json::json;

    for (first, expected) in [("failed", 1), ("limit_reached", 1), ("ok", 0)] {
        let event = json!({"tool":"web_search","result":{
            "status":"ok","provider":"Brave",
            "results":[{"provider":"Brave","url":"https://docs.test/"}],
            "attempts":[{"provider":"Exa","status":first},{"provider":"Brave","status":"ok"}]
        }});
        assert_eq!(single_task_exit_code(&[event]), expected, "{first}");
    }
}
