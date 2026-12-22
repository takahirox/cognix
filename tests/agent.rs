mod common;

use cognix::{Cancellation, Error, agent::Agent, provider::Provider, runtime::Runtime};
use serde_json::{Value, json};
use std::{collections::VecDeque, fs};
struct Script(VecDeque<Result<Value, Error>>);
impl Provider for Script {
    async fn chat(&mut self, _: &[Value], _: &Value, _: &Cancellation) -> Result<Value, Error> {
        self.0.pop_front().expect("unexpected model request")
    }
}
fn call(name: &str, args: Value) -> Value {
    json!({"function":{"name":name,"arguments":args}})
}
fn read_source(path: &str) -> Value {
    call("read_patch_source", json!({"path":path}))
}
fn update(path: &str, source: &str, old: &str, new: &str) -> Value {
    call(
        "apply_patch",
        json!({"version":2,"changes":[{
            "op":"update","path":path,"sha256":cognix::runtime::hash(source.as_bytes()),
            "edits":[{"old_text":old,"new_text":new}]
        }]}),
    )
}
fn calls(calls: Vec<Value>) -> Value {
    json!({"role":"assistant","content":"","thinking":"retained","tool_calls":calls})
}
fn answer(s: &str) -> Value {
    json!({"role":"assistant","content":s})
}
fn setup(script: Vec<Value>) -> (tempfile::TempDir, Agent<Script>) {
    let t = tempfile::tempdir().unwrap();
    fs::write(t.path().join("file"), "content").unwrap();
    let r = Runtime::new(t.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    (
        t,
        Agent::new(Script(script.into_iter().map(Ok).collect()), r),
    )
}

struct CreateFixture(usize);
impl Provider for CreateFixture {
    async fn chat(
        &mut self,
        messages: &[Value],
        _: &Value,
        _: &Cancellation,
    ) -> Result<Value, Error> {
        let reply = match self.0 {
            0 => calls(vec![call(
                "apply_patch",
                json!({"version":2,"changes":[{"op":"add","path":"new.rs","content":"// new\n"}]}),
            )]),
            1 => {
                let result: Value =
                    serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap())
                        .unwrap();
                assert_eq!(result["status"], "ok");
                assert_eq!(result["executed"], true);
                assert_eq!(result["changes"][0]["path"], "new.rs");
                calls(vec![read_source("new.rs")])
            }
            2 => {
                let source: Value =
                    serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap())
                        .unwrap();
                calls(vec![call(
                    "apply_patch",
                    json!({"version":2,"changes":[{"op":"update","path":"new.rs","sha256":source["sha256"],"edits":[{"old_text":"new","new_text":"created"}]}]}),
                )])
            }
            3 => answer("Created and updated new.rs"),
            _ => panic!("unexpected request"),
        };
        self.0 += 1;
        Ok(reply)
    }
}
#[tokio::test]
async fn model_requested_creation_in_multistep_task_is_reported() {
    let (t, a) = setup(vec![]);
    let mut a = Agent::new(CreateFixture(0), a.runtime);
    let result = a.run("Create a Rust module and update it").await;
    assert_eq!(result["status"], "final_answer", "{result}");
    assert_eq!(result["modified_files"], json!(["new.rs"]));
    assert_eq!(result["events"][0]["tool"], "apply_patch");
    assert_eq!(result["events"][0]["result"]["status"], "ok");
    assert_eq!(
        result["events"][0]["arguments"]["changes"][0]["content"],
        "// new\n"
    );
    assert_eq!(result["checks"], json!([]));
    assert_eq!(
        fs::read_to_string(t.path().join("new.rs")).unwrap(),
        "// created\n"
    );
    assert_eq!(
        fs::read_to_string(t.path().join("file")).unwrap(),
        "content"
    );
}
#[tokio::test]
async fn ordering_ids_history_and_final_prose() {
    let mut explicit = call(
        "apply_patch",
        json!({"version":2,"changes":[{"op":"add","path":"new","content":"new"}]}),
    );
    explicit["id"] = json!("native-id");
    let (_t, mut a) = setup(vec![
        calls(vec![explicit, create("another", "updated")]),
        answer("inspected"),
        answer("followup"),
    ]);
    let report = a.run("inspect").await;
    assert_eq!(report["status"], "final_answer");
    assert_eq!(report["model_reply"], "inspected");
    assert_eq!(a.messages[2]["thinking"], "retained");
    assert_eq!(a.messages[3]["tool_call_id"], "native-id");
    assert_eq!(a.messages[4]["tool_call_id"], "cognix-1-1");
    let result: Value = serde_json::from_str(a.messages[4]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(a.run("and now?").await["status"], "final_answer");
    assert_eq!(a.messages[1]["content"], "inspect");
    assert_eq!(a.messages[6]["content"], "and now?");
}
#[tokio::test]
async fn invalid_arguments_and_tool_errors_are_recoverable() {
    let (_t, mut a) = setup(vec![
        calls(vec![
            call(
                "apply_patch",
                json!({"version":2,"changes":[{"op":"add","path":2,"content":"content"}]}),
            ),
            call("unknown", json!({})),
            call(
                "apply_patch",
                json!({"version":2,"changes":[{"op":"delete","path":"missing","sha256":"0".repeat(64)}]}),
            ),
        ]),
        answer("blocked"),
    ]);
    let r = a.run("try").await;
    assert_eq!(r["status"], "final_answer");
    assert_eq!(r["events"].as_array().unwrap().len(), 3);
    for m in &a.messages[3..6] {
        let r: Value = serde_json::from_str(m["content"].as_str().unwrap()).unwrap();
        assert_eq!(r["status"], "failed");
        assert!(r["error"].is_string());
    }
}
#[tokio::test]
async fn malformed_batches_execute_nothing() {
    let valid = create("another", "updated");
    let mut duplicate = valid.clone();
    duplicate["id"] = json!("same");
    for batch in [
        calls(vec![valid.clone(), json!({"function":{}})]),
        calls(vec![duplicate.clone(), duplicate]),
        calls(vec![valid.clone(); 9]),
        json!({"role":"assistant","tool_calls":{}}),
        json!({"role":"assistant","content":3}),
        calls(vec![json!({"id":"","function":valid["function"]})]),
    ] {
        let (_t, mut a) = setup(vec![batch]);
        assert_eq!(a.run("try").await["status"], "error");
        assert!(a.runtime.events.is_empty());
    }
}
#[tokio::test]
async fn duplicate_across_turns_fails_before_execution() {
    let mut c = create("another", "updated");
    c["id"] = json!("same");
    let (_t, mut a) = setup(vec![calls(vec![c.clone()]), calls(vec![c])]);
    assert_eq!(a.run("try").await["status"], "error");
    assert_eq!(a.runtime.events.len(), 1);
}
#[tokio::test]
async fn step_context_and_provider_stops() {
    let (_t, mut a) = setup(vec![calls(vec![create("another", "updated")])]);
    a.max_steps = Some(1);
    assert_eq!(a.run("try").await["status"], "limit_reached");
    let (_t, mut a) = setup(vec![]);
    a.context_budget = 1;
    assert_eq!(a.run("large").await["status"], "context_limit");
    assert_eq!(a.messages.len(), 2);
    for (e, status) in [
        (Error::Provider("server failed".into()), "error"),
        (Error::Context("overflow".into()), "context_limit"),
    ] {
        let (_t, mut a) = setup(vec![]);
        a.provider.0.push_back(Err(e));
        assert_eq!(a.run("try").await["status"], status);
    }
}

#[tokio::test]
async fn repeated_failures_ignore_call_ids_and_redundant_reads_but_reset_after_progress() {
    let mut script = vec![
        calls(vec![read_source("file"), read_source("missing")]),
        calls(vec![read_source("missing")]),
        calls(vec![create("saved", "work")]),
    ];
    for i in 0..4 {
        let mut attempt = read_source("missing");
        attempt["id"] = json!(format!("retry-{i}"));
        // Repeating the call within a batch does not spend another retry.
        script.push(calls(vec![
            read_source("file"),
            attempt,
            read_source("missing"),
        ]));
    }
    let (t, mut agent) = setup(script);
    let report = agent.run("inspect").await;
    assert_eq!(report["status"], "limit_reached");
    assert_eq!(report["steps"], 7);
    let error = report["error"].as_str().unwrap();
    assert!(
        error.contains("without progress")
            && error.contains("read_patch_source")
            && error.contains("missing"),
        "{error}"
    );
    assert_eq!(report["modified_files"], json!(["saved"]));
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "work");
    assert!(
        report["outstanding"]
            .as_str()
            .unwrap()
            .contains("after the last patch")
    );
}

#[tokio::test]
async fn changing_command_diagnostics_allow_retry_until_the_failure_stalls() {
    let check = |explicit| {
        let mut args = json!({"argv":["/bin/sh","-c","/bin/cat file; exit 1"]});
        if explicit {
            args["http_get"] = json!(false);
        }
        calls(vec![call("run_command", args)])
    };
    let (t, mut agent) = setup((0..6).map(|i| check(i % 2 == 1)).collect());
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    let path = t.path().join("file");
    fs::write(&path, "failure on line 12").unwrap();
    let mut completed = 0;
    agent.activity = Box::new(move |s| {
        if s.starts_with("Result:") {
            completed += 1;
            if completed == 2 {
                fs::write(&path, "failure on line 13").unwrap();
            }
        }
    });
    let report = agent.run("check").await;
    assert_eq!(report["steps"], 6, "{report}");
    assert_eq!(report["status"], "limit_reached");
    assert!(report["error"].as_str().unwrap().contains("run_command"));
    assert_eq!(report["checks"][5]["result"]["exit_code"], 1);
    assert_eq!(
        report["checks"][5]["result"]["output"],
        "failure on line 13"
    );
}

#[tokio::test]
async fn changing_process_ids_do_not_hide_repeated_command_failures() {
    let check = calls(vec![call(
        "run_command",
        json!({"argv":["/bin/sh","-c","echo \"[pid $$] FAIL test_a\"; exit 1"]}),
    )]);
    let (_t, mut agent) = setup(vec![check; 4]);
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    let report = agent.run("check").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert_eq!(report["steps"], 4);
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("without progress")
    );
    for event in report["checks"].as_array().unwrap() {
        let result = &event["result"];
        assert_eq!(result["exit_code"], 1);
        assert_eq!(
            result["output"],
            format!("[pid {}] FAIL test_a\n", result["pid"])
        );
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn sandbox_scratch_and_broker_paths_do_not_hide_repeated_command_failures() {
    let check = calls(vec![call(
        "run_command",
        json!({"argv":["/bin/sh","-c",r#"echo "$COGNIX_HTTP_SOCKET"; /bin/cat "$HOME/missing""#],
            "http_get":true}),
    )]);
    let (_t, mut agent) = setup(vec![check; 4]);
    let report = agent.run("check").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert_eq!(report["steps"], 4);
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("without progress")
    );
    let mut previous = None;
    for event in report["checks"].as_array().unwrap() {
        let result = &event["result"];
        assert_eq!(result["exit_code"], 1);
        let output = result["output"].as_str().unwrap();
        let (socket, diagnostic) = output.split_once('\n').unwrap();
        assert!(socket.contains("/cognix-http-") && socket.ends_with("/get"));
        assert!(diagnostic.contains("/cognix-check-") && diagnostic.contains("/missing"));
        if let Some((last_socket, last_diagnostic)) = previous {
            assert_ne!(socket, last_socket);
            assert_ne!(diagnostic, last_diagnostic);
        }
        previous = Some((socket, diagnostic));
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn equivalent_retries_use_the_resolved_command_and_keep_the_original_argv() {
    let programs = ["cat", "/bin/cat", "/bin/./cat", "/bin/cat"];
    let script = programs
        .iter()
        .map(|program| {
            calls(vec![call(
                "run_command",
                json!({"argv":[program,"missing"]}),
            )])
        })
        .collect();
    let (_t, agent) = setup(script);
    for (check, program) in stalled_checks(agent, 4).await.iter().zip(programs) {
        assert_eq!(check["arguments"]["argv"], json!([program, "missing"]));
        assert_eq!(check["result"]["exit_code"], 1);
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn equivalent_retries_use_the_fixed_get_url_and_keep_distinct_queries() {
    let server = common::Server::new(|_, _| common::Reply {
        status: 503,
        ..common::Reply::json(json!("unavailable"))
    });
    let urls = (0..5)
        .map(|i| {
            format!(
                "{}/{}docs?v={}",
                server.url,
                "./".repeat(i),
                usize::from(i > 0)
            )
        })
        .collect::<Vec<_>>();
    let script = urls
        .iter()
        .map(|url| calls(vec![call("run_command", json!({"argv":["curl",url]}))]))
        .collect();
    let (_t, agent) = setup(script);
    for (i, check) in stalled_checks(agent, 5).await.iter().enumerate() {
        assert_eq!(check["arguments"]["argv"][1], urls[i]);
        assert_eq!(check["result"]["exit_code"], 22);
        assert_eq!(
            check["result"]["source_url"],
            format!("{}/docs?v={}", server.url, usize::from(i > 0))
        );
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn repeated_failed_broker_gets_stop_even_when_curl_exits_zero() {
    let server = common::Server::new(|_, _| common::Reply {
        status: 503,
        ..common::Reply::json(json!("unavailable"))
    });
    let script = r#"exec /usr/bin/curl --disable --silent --unix-socket "$COGNIX_HTTP_SOCKET" --request-target "$1" http://localhost/"#;
    let check = calls(vec![call(
        "run_command",
        json!({"argv":["/bin/sh","-c",script,"get",server.url],"http_get":true}),
    )]);
    let (_t, mut agent) = setup(vec![check; 4]);
    let report = agent.run("fetch").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert_eq!(report["steps"], 4);
    let error = report["error"].as_str().unwrap();
    assert!(
        error.contains("run_command") && error.contains("HTTP 503"),
        "{error}"
    );
    assert_eq!(server.requests.lock().unwrap().len(), 4);
    for check in report["checks"].as_array().unwrap() {
        let result = &check["result"];
        assert_eq!(result["status"], "passed");
        assert_eq!(result["exit_code"], 0);
        let request = &result["network_requests"][0];
        assert_eq!(request["status"], "failed");
        assert_eq!(request["http_status"], 503);
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn repeated_failures_ignore_only_the_assigned_proxy_and_tcp_relay_port() {
    let check = calls(vec![call(
        "run_command",
        json!({"argv":["/bin/sh","-c",r#"echo "$HTTPS_PROXY"; echo "$COGNIX_TCP_PORT"; /bin/cat file missing"#],
            "tcp_relay":"relay.test:443"}),
    )]);
    let (t, mut agent) = setup(vec![check; 5]);
    let path = t.path().join("file");
    fs::write(&path, "http://127.0.0.1:8080\n").unwrap();
    agent.activity = Box::new(move |s| {
        if s.starts_with("Result:") {
            fs::write(&path, "http://127.0.0.1:8081\n").unwrap();
        }
    });
    let report = agent.run("check").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert_eq!(report["steps"], 5);
    for (i, check) in report["checks"].as_array().unwrap().iter().enumerate() {
        let result = &check["result"];
        assert_eq!(result["exit_code"], 1);
        let mut lines = result["output"].as_str().unwrap().lines();
        let proxy = lines
            .next()
            .unwrap()
            .strip_prefix("http://127.0.0.1:")
            .unwrap();
        assert!(proxy.parse::<u16>().is_ok());
        let relay = lines.next().unwrap();
        assert!(relay.parse::<u16>().is_ok());
        assert_ne!(proxy, relay);
        assert_eq!(
            lines.next(),
            Some(if i == 0 {
                "http://127.0.0.1:8080"
            } else {
                "http://127.0.0.1:8081"
            })
        );
        assert!(lines.next().unwrap().contains("missing"));
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn local_dev_retries_ignore_only_the_assigned_helper_directory() {
    let argv = json!([
        "/opt/homebrew/bin/python3",
        "-c",
        r#"import socket
print(open("file").read(), flush=True)
socket.socket().bind(("0.0.0.0", 0))"#
    ]);
    let check = calls(vec![call("run_command", json!({"argv":argv}))]);
    let (t, mut agent) = setup(vec![check; 5]);
    agent.runtime.local_dev = Some(
        json!({"argv":argv,"port":common::local_dev_port(),"mode":"test"})
            .to_string()
            .parse()
            .unwrap(),
    );
    let path = t.path().join("file");
    fs::write(&path, "/private/tmp/cognix-bind-first/sitecustomize.py").unwrap();
    agent.activity = Box::new(move |s| {
        if s.starts_with("Result:") {
            fs::write(&path, "/private/tmp/cognix-bind-second/sitecustomize.py").unwrap();
        }
    });
    let report = agent.run("check").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert_eq!(report["steps"], 5);
    let mut previous = None;
    for check in report["checks"].as_array().unwrap() {
        let result = &check["result"];
        assert_eq!(result["exit_code"], 1);
        let output = result["output"].as_str().unwrap();
        let (_, trace) = output.split_once("Traceback").unwrap();
        assert!(trace.contains("/private/tmp/cognix-bind-") && trace.contains("/sitecustomize.py"));
        assert_ne!(previous, Some(trace));
        previous = Some(trace);
    }
}

#[cfg(target_os = "macos")]
async fn stalled_checks(mut agent: Agent<Script>, steps: usize) -> Vec<Value> {
    agent.max_steps = Some(steps);
    let mut report = agent.run("check").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("without progress"),
        "{report}"
    );
    assert_eq!(report["steps"], steps);
    let checks = report["checks"].as_array_mut().unwrap();
    assert_eq!(checks.len(), steps);
    std::mem::take(checks)
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn session_retries_ignore_assigned_listeners_without_a_probe() {
    let check = calls(vec![call(
        "run_command",
        json!({"argv":["/opt/homebrew/bin/python3","-c",r#"
import socket
with socket.create_server(('127.0.0.1', 0)) as server:
    print(server.getsockname())
    raise SystemExit(1)
"#]}),
    )]);
    let (_t, mut agent) = setup(vec![check; 4]);
    agent.runtime.local_dev = Some("session".parse().unwrap());
    for event in stalled_checks(agent, 4).await {
        let result = &event["result"];
        assert_eq!(result["exit_code"], 1);
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .starts_with("('127.0.0.1', ")
        );
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn session_retries_distinguish_configured_ports_and_unrelated_clients() {
    let check = calls(vec![call(
        "run_command",
        json!({
            "argv":["/opt/homebrew/bin/python3","app.py"],
            "local_http":{"path":"/ready","expect":"ok"}
        }),
    )]);
    let app = r#"
from http.server import BaseHTTPRequestHandler, HTTPServer
import socket
port, other = map(int, open('file').read().split())
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        print(self.client_address, ('127.0.0.1', other), flush=True)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'mismatch')
with HTTPServer(('127.0.0.1', port), Handler) as server:
    with socket.create_server(('127.0.0.1', 0)) as second:
        if port == 0:
            print(server.server_port, flush=True)
        print(second.getsockname()[1], flush=True)
        server.serve_forever()
"#;
    // Change only the unrelated client log or only the configured port
    // (which the server deliberately does not print).
    for (first, next) in [
        ((0, 8080), (0, 8081)),
        (
            (common::local_dev_port(), 8080),
            (common::local_dev_port(), 8080),
        ),
    ] {
        let (t, mut agent) = setup(vec![check.clone(); 5]);
        fs::write(t.path().join("app.py"), app).unwrap();
        let path = t.path().join("file");
        let configure = move |(port, other)| fs::write(&path, format!("{port} {other}")).unwrap();
        configure(first);
        agent.activity = Box::new(move |s| {
            if s.starts_with("Result:") {
                configure(next);
            }
        });
        agent.runtime.local_dev = Some("session".parse().unwrap());
        for (i, event) in stalled_checks(agent, 5).await.iter().enumerate() {
            let result = &event["result"];
            let (mut port, other) = if i == 0 { first } else { next };
            let mut lines = result["output"].as_str().unwrap().lines();
            if port == 0 {
                port = lines.next().unwrap().parse().unwrap();
            }
            assert_eq!(
                result["http_endpoint"],
                format!("http://127.0.0.1:{port}/ready")
            );
            assert_eq!(result["body_matched"], false);
            assert!(lines.next().unwrap().parse::<u16>().is_ok());
            let clients = lines.next().unwrap();
            assert!(clients.starts_with("('127.0.0.1', "));
            assert!(clients.ends_with(&format!("('127.0.0.1', {other})")));
        }
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn npm_retries_ignore_generated_debug_log_names() {
    let check = calls(vec![call(
        "run_command",
        json!({"argv":["npm","run","build"]}),
    )]);
    let (t, mut agent) = setup(vec![check; 5]);
    let manifest = t.path().join("package.json");
    agent.activity = Box::new(move |s| {
        if s.starts_with("Result:") {
            fs::write(&manifest, "{}").unwrap();
        }
    });
    for (i, event) in stalled_checks(agent, 5).await.iter().enumerate() {
        let output = event["result"]["output"].as_str().unwrap();
        let diagnostic = if i == 0 {
            "ENOENT"
        } else {
            "Missing script: \"build\""
        };
        assert!(output.contains(diagnostic), "{output}");
        assert!(output.contains("/.npm/_logs/") && output.contains("-debug-0.log"));
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn repeated_failures_ignore_assigned_loopback_sockets() {
    let argv = json!([
        "/bin/sh",
        "-c",
        r#"echo "$COGNIX_LOOPBACK_CONNECT"; echo "$COGNIX_LOOPBACK_LISTEN"; exit 1"#
    ]);
    let check = calls(vec![call("run_command", json!({"argv":argv}))]);
    let (_t, mut agent) = setup(vec![check; 4]);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    agent.runtime.loopback = Some(
        json!({"argv":argv,"address":"127.0.0.1","port":port,"operation":"both"})
            .to_string()
            .parse()
            .unwrap(),
    );
    let report = agent.run("check").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert_eq!(report["steps"], 4);
    for check in report["checks"].as_array().unwrap() {
        let result = &check["result"];
        assert_eq!(result["exit_code"], 1);
        let mut lines = result["output"].as_str().unwrap().lines();
        let directory = lines.next().unwrap().strip_suffix("/connect").unwrap();
        assert!(directory.starts_with("/private/tmp/cognix-tcp-"));
        assert_eq!(lines.next().unwrap(), format!("{directory}/listen"));
    }
}

#[tokio::test]
#[cfg(target_os = "macos")]
async fn omitted_and_explicit_command_scope_share_retries_but_session_is_distinct() {
    let check = |scope: Option<&str>| {
        let mut args = json!({"argv":["/bin/cat","missing"]});
        if let Some(scope) = scope {
            args["network_scope"] = json!(scope);
        }
        calls(vec![call("run_command", args)])
    };
    let (_t, mut agent) = setup(vec![
        check(None),
        check(Some("command")),
        check(Some("session")),
        check(None),
        check(Some("command")),
    ]);
    let report = agent.run("check").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert_eq!(report["steps"], 5);
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("without progress")
    );
    let checks = report["checks"].as_array().unwrap();
    assert!(checks.iter().all(|event| event["result"]["exit_code"] == 1));
    assert!(checks[0]["arguments"].get("network_scope").is_none());
    assert_eq!(checks[4]["arguments"]["network_scope"], "command");
}

#[tokio::test]
async fn budget_report_keeps_earlier_pending_work_across_status_updates() {
    let mut first = calls(vec![read_source("file")]);
    first["content"] = json!("Pending: run integration tests and update README.");
    let mut last = calls(vec![read_source("file")]);
    last["content"] = json!("Checking formatting now.");
    let (_t, mut agent) = setup(vec![first, last]);
    agent.max_steps = Some(2);
    let report = agent.run("verify").await;
    assert_eq!(report["status"], "limit_reached");
    assert_eq!(report["steps"], 2);
    assert_eq!(report["last_plan"], "Checking formatting now.");
    let rendered = cognix::terminal::render(&report);
    let notes = rendered.split_once("(unverified)").unwrap().1;
    let notes = notes.split_once("Recorded execution evidence").unwrap().0;
    assert!(notes.contains("Pending: run integration tests and update README."));
    assert!(notes.contains("Checking formatting now."));
}

#[tokio::test]
async fn last_budgeted_request_keeps_verification_and_unfinished_plan_without_extra_inference() {
    let mut script = vec![answer("ready")];
    script.push(calls(vec![create("saved", "verified")]));
    script.extend((0..38).map(|_| calls(vec![read_source("saved")])));
    let mut last = calls(vec![call(
        "run_command",
        json!({"argv":["/bin/cat","saved"]}),
    )]);
    last["content"] = json!("Pending: run integration tests");
    script.push(last);
    let (_t, mut agent) = setup(script);
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    agent.max_steps = Some(40);
    assert_eq!(agent.run("start").await["status"], "final_answer");
    let report = agent.run("edit and verify").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    assert_eq!(report["steps"], 41); // Session total, budget resets per task.
    assert_eq!(report["modified_files"], json!(["saved"]));
    assert_eq!(report["checks"][0]["result"]["status"], "passed");
    assert_eq!(report["checks"][0]["result"]["output"], "verified");
    assert_eq!(report["model_reply"], "");
    assert_eq!(
        report["unverified_notes"],
        json!(["Pending: run integration tests"])
    );
    let rendered = cognix::terminal::render(&report);
    assert!(rendered.contains("Pending: run integration tests"));
    assert!(rendered.contains("Outstanding:") && rendered.contains("exit=0"));
}

#[tokio::test]
async fn cancellation_wins_on_the_last_attempt_before_a_stall() {
    let (_t, mut agent) = setup(vec![calls(vec![read_source("missing")]); 4]);
    let cancel = agent.cancellation();
    let mut results = 0;
    agent.activity = Box::new(move |s| {
        if s.starts_with("Result:") {
            results += 1;
            if results == 4 {
                cancel.cancel();
            }
        }
    });
    let report = agent.run("inspect").await;
    assert_eq!(report["status"], "canceled");
    assert_eq!(report["events"].as_array().unwrap().len(), 4);
}

struct CancelProvider;
impl Provider for CancelProvider {
    async fn chat(&mut self, _: &[Value], _: &Value, c: &Cancellation) -> Result<Value, Error> {
        c.cancel();
        Ok(calls(vec![create("another", "updated")]))
    }
}
#[tokio::test]
async fn cancellation_before_and_during_model() {
    let (_t, mut a) = setup(vec![]);
    a.runtime.cancel.cancel();
    assert_eq!(a.run("stop").await["status"], "canceled");
    assert!(a.runtime.events.is_empty());
    let (_t, a) = setup(vec![]);
    let mut a = Agent::new(CancelProvider, a.runtime);
    assert_eq!(a.run("stop").await["status"], "canceled");
    assert!(a.runtime.events.is_empty());
}
#[tokio::test]
async fn cancellation_at_approval_records_queued_unrun_calls() {
    let (_t, mut a) = setup(vec![calls(vec![
        call("run_command", json!({"argv":["/usr/bin/true"]})),
        create("another", "updated"),
    ])]);
    a.runtime.allowed_commands = vec![vec!["/usr/bin/true".into()]];
    let c = a.cancellation();
    a.runtime.approve = Box::new(move |_, _| {
        c.cancel();
        true
    });
    if cfg!(target_os = "macos") {
        let r = a.run("do").await;
        assert_eq!(r["status"], "canceled");
        assert_eq!(r["events"][0]["result"]["executed"], false);
        assert_eq!(r["events"][1]["result"]["status"], "not_run");
        assert_eq!(a.messages.len(), 5);
    }
}
#[tokio::test]
async fn unsupported_model_claim_cannot_change_evidence() {
    for restricted in [true, false] {
        let (_t, mut a) = setup(vec![
            calls(vec![call("run_command", json!({"argv":["/usr/bin/true"]}))]),
            answer("All tests passed!"),
        ]);
        if restricted {
            a.runtime.allowed_commands = vec![vec!["/usr/bin/false".into()]];
        }
        a.runtime.approve = Box::new(|_, _| false);
        let r = a.run("verify").await;
        assert_eq!(
            r["checks"][0]["result"]["status"],
            if !restricted && cfg!(target_os = "macos") {
                "denied"
            } else {
                "not_run"
            }
        );
        assert_eq!(r["checks"][0]["result"]["executed"], false);
        assert_eq!(r["model_reply"], "All tests passed!");
    }
}
#[cfg(target_os = "macos")]
struct Fixture {
    phase: usize,
    check: Value,
}
#[cfg(target_os = "macos")]
impl Provider for Fixture {
    async fn chat(&mut self, m: &[Value], _: &Value, _: &Cancellation) -> Result<Value, Error> {
        let result = |offset| -> Value {
            let message: &Value = &m[m.len() - offset];
            serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
        };
        let v = match self.phase {
            0 => calls(vec![
                read_source("main.py"),
                call("run_command", json!({"argv":["ls","-1"]})),
                call("run_command", json!({"argv":["cat","main.py"]})),
                call(
                    "run_command",
                    json!({"argv":["grep","-n","return","main.py"]}),
                ),
                call("run_command", self.check.clone()),
            ]),
            1 => {
                assert_eq!(result(4)["output"], "main.py\ntest_main.py\nunrelated\n");
                assert!(
                    result(3)["output"]
                        .as_str()
                        .unwrap()
                        .contains("def divide(")
                );
                assert_eq!(
                    result(2)["output"],
                    "2:    return numerator / denominator\n"
                );
                let failure = result(1);
                assert_eq!(failure["status"], "failed");
                assert_eq!(failure["exit_code"], 1);
                assert!(
                    failure["output"]
                        .as_str()
                        .unwrap()
                        .contains("ZeroDivisionError")
                );
                calls(vec![
                    call(
                        "apply_patch",
                        json!({"version":2,"changes":[
                            {"op":"update","path":"main.py","sha256":result(5)["sha256"],"edits":[{"old_text":"return numerator / denominator","new_text":"return numerator / denominator if denominator else None"}]},
                            {"op":"add","path":"test_division_edges.py","content":"import unittest\nfrom main import divide\n\nclass DivisionEdgeTests(unittest.TestCase):\n    def test_negative_denominator(self):\n        self.assertEqual(divide(6, -2), -3)\n"}]}),
                    ),
                    call("run_command", self.check.clone()),
                ])
            }
            2 => {
                assert_eq!(result(2)["changes"][0]["executed"], true);
                assert_eq!(result(2)["changes"][1]["executed"], true);
                assert_eq!(result(2)["executed"], true);
                let success = result(1);
                assert_eq!(success["status"], "passed");
                assert_eq!(success["exit_code"], 0);
                assert!(success["output"].as_str().unwrap().contains("Ran 3 tests"));
                answer("Fixed division by zero. All 3 tests passed.")
            }
            _ => panic!("unexpected request"),
        };
        self.phase += 1;
        Ok(v)
    }
}
#[cfg(target_os = "macos")]
#[tokio::test]
async fn fixture_inspect_fail_patch_verify_recovery() {
    let t = tempfile::tempdir().unwrap();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/division");
    for file in ["main.py", "test_main.py"] {
        fs::copy(fixture.join(file), t.path().join(file)).unwrap();
    }
    fs::write(t.path().join("unrelated"), "user edit").unwrap();
    let argv = vec![
        common::FRAMEWORK_PYTHON,
        "-I",
        "-B",
        "-m",
        "unittest",
        "discover",
        "-s",
        ".",
        "-p",
        "test_*.py",
    ];
    let runtime = Runtime::new(t.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    let mut a = Agent::new(
        Fixture {
            phase: 0,
            check: json!({"argv":argv}),
        },
        runtime,
    );
    a.context_budget = 32768;
    let r = a.run("Fix division by zero").await;
    assert_eq!(r["status"], "final_answer", "{r}");
    assert_eq!(
        r["modified_files"],
        json!(["main.py", "test_division_edges.py"])
    );
    assert_eq!(r["checks"][3]["result"]["status"], "failed");
    assert_eq!(r["checks"][4]["result"]["status"], "passed");
    assert!(
        r["model_reply"]
            .as_str()
            .unwrap()
            .contains("All 3 tests passed")
    );
    assert_eq!(
        fs::read(t.path().join("test_main.py")).unwrap(),
        fs::read(fixture.join("test_main.py")).unwrap()
    );
    assert_eq!(
        fs::read_to_string(t.path().join("unrelated")).unwrap(),
        "user edit"
    );
}

fn create(path: &str, text: &str) -> Value {
    call(
        "apply_patch",
        json!({"version":2,"changes":[{"op":"add","path":path,"content":text}]}),
    )
}

fn ollama(server: &common::Server) -> cognix::provider::Ollama {
    cognix::provider::Ollama::new(
        "fixture",
        &server.url,
        std::time::Duration::from_secs(3),
        8192,
    )
    .unwrap()
}

#[tokio::test]
async fn ollama_keeps_complete_patches_and_split_guidance_for_the_task() {
    use common::{Reply, Server};
    let mut group = create("second", "saved together");
    group["function"]["arguments"]["changes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"op":"add","path":"third","content":"complete"}));
    let interrupted =
        json!({"done":true,"done_reason":"length","prompt_eval_count":4000,"eval_count":8192});
    let responses = VecDeque::from([
        interrupted.clone(),
        interrupted,
        json!({"done":true,"message":calls(vec![create("first", "saved")])}),
        json!({"done":true,"done_reason":"length","prompt_eval_count":5000,"eval_count":8192,
        "message":{"role":"assistant","content":"PRIVATE_TEXT","thinking":"PRIVATE_THOUGHT","tool_calls":[
            group, call("apply_patch",json!("{\"path\":\"PRIVATE_PARTIAL"))
        ]}}),
        json!({"done":true,"message":calls(vec![create("fourth", "finished")])}),
        json!({"done":true,"message":answer("finished")}),
        json!({"done":true,"message":answer("new task")}),
    ]);
    let responses = std::cell::RefCell::new(responses);
    let server = Server::new(move |_, _| Reply::json(responses.borrow_mut().pop_front().unwrap()));
    let (t, a) = setup(vec![]);
    let provider = cognix::provider::Ollama::new(
        "fixture",
        &server.url,
        std::time::Duration::from_secs(3),
        32768,
    )
    .unwrap();
    let mut agent = Agent::new(provider, a.runtime);
    let mut approvals = ["first", "second", "fourth"].into_iter();
    agent.runtime.approve = Box::new(move |_, preview| {
        let expected = approvals.next().expect("repeated approval");
        assert!(preview.contains(expected));
        if expected == "second" {
            assert!(preview.contains("third"));
        }
        true
    });
    let report = agent
        .run("PRIVATE_TASK: create first, second, third and fourth")
        .await;
    assert_eq!(report["status"], "final_answer");
    assert_eq!(report["steps"], 6);
    assert_eq!(
        report["modified_files"],
        json!(["first", "fourth", "second", "third"])
    );
    assert_eq!(report["events"].as_array().unwrap().len(), 3);
    assert_eq!(
        report["events"][1]["arguments"],
        group["function"]["arguments"]
    );
    assert_eq!(
        fs::read_to_string(t.path().join("second")).unwrap(),
        "saved together"
    );
    assert_eq!(
        fs::read_to_string(t.path().join("third")).unwrap(),
        "complete"
    );
    let diagnostics = report["diagnostics"].to_string();
    assert!(
        diagnostics.contains("prompt 4000, generated 8192, used 12192, remaining 20576 of 32768")
    );
    assert!(diagnostics.contains("Length stops: 3. Completed changes: 3"));
    assert!(diagnostics.contains("16384 reserved for output"));
    assert!(!report.to_string().contains("PRIVATE"));
    assert_eq!(agent.run("Next").await["status"], "final_answer");
    let requests = server.requests.lock().unwrap();
    let initial = &requests[0]["body"];
    assert_eq!(initial["options"]["num_predict"], 8192);
    assert!(
        initial["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("independently verifiable")
    );
    for (i, request) in requests.iter().enumerate().take(6).skip(1) {
        let system = request["body"]["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("only unfinished work"));
        assert_eq!(system.contains("smallest verifiable"), i >= 2);
        assert_eq!(request["body"]["options"]["num_predict"], 16384);
    }
    let messages = &requests[4]["body"]["messages"];
    assert_eq!(messages.as_array().unwrap().len(), 6);
    assert_eq!(
        messages[4]["tool_calls"][0]["id"],
        messages[5]["tool_call_id"]
    );
    let result: Value = serde_json::from_str(messages[5]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["changes"][1]["path"], "third");
    assert!(!json!(&agent.messages[2..]).to_string().contains("PRIVATE"));
    assert_eq!(requests[6]["body"]["messages"][0], agent.messages[0]);
    assert_eq!(requests[6]["body"]["options"]["num_predict"], 8192);
}

#[tokio::test]
async fn checkpoint_respects_approval_replay_guards_and_cancel_before_retry() {
    for cancel in [false, true] {
        let saved = create("saved", "once");
        let denied = create("denied", "never");
        let tail = create("tail", "unconfirmed");
        let responses = std::cell::RefCell::new(VecDeque::from([
            json!({"done":true,"done_reason":"length","prompt_eval_count":3000,
                "message":calls(vec![saved.clone(), denied.clone(), tail])}),
            json!({"done":true,"message":calls(vec![saved, denied])}),
            json!({"done":true,"message":answer("finished")}),
        ]));
        let server = common::Server::new(move |_, _| {
            common::Reply::json(responses.borrow_mut().pop_front().unwrap())
        });
        let (t, a) = setup(vec![]);
        let mut provider = ollama(&server);
        provider.num_predict = 2500;
        let mut agent = Agent::new(provider, a.runtime);
        let mut decisions = [true, false].into_iter();
        agent.runtime.approve =
            Box::new(move |_, _| decisions.next().expect("unexpected approval"));
        let token = agent.cancellation();
        agent.activity = Box::new(move |line| {
            if cancel && line.contains("retry 1/2") {
                token.cancel();
            }
        });
        let report = agent.run("Create files").await;
        assert_eq!(report["events"][0]["result"]["status"], "ok");
        assert_eq!(report["events"][1]["result"]["status"], "denied");
        assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "once");
        assert!(!t.path().join("denied").exists());
        assert!(!t.path().join("tail").exists());
        let requests = server.requests.lock().unwrap();
        if cancel {
            assert_eq!(report["status"], "canceled");
            assert_eq!(requests.len(), 1);
        } else {
            assert_eq!(report["status"], "final_answer");
            assert_eq!(requests[1]["body"]["options"]["num_predict"], 2500);
            assert_eq!(report["events"][2]["result"]["status"], "not_run");
            assert_eq!(report["events"][3]["result"]["status"], "not_run");
        }
    }
}

#[tokio::test]
async fn compaction_preserves_user_turns_and_progress_and_blocks_replays() {
    use common::{Reply, Server};
    let code = "const orbit = new THREE.Vector3(1, 2, 3);\n".repeat(600);
    let saved = create("scene.ts", &code);
    let denied = create("denied", "no");
    let responses = VecDeque::from([
        answer("I will preserve the existing assets."),
        json!({"role":"assistant","content":"Pending: test the build","tool_calls":[saved.clone(),denied.clone()]}),
        calls(vec![saved, denied, create("test.ts", "// test")]),
        answer("finished"),
    ]);
    let responses = std::cell::RefCell::new(responses);
    let server = Server::new(move |_, _| {
        Reply::json(json!({"done":true,"message":responses.borrow_mut().pop_front().unwrap()}))
    });
    let (t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let mut approvals = [true, false, true].into_iter();
    agent.runtime.approve = Box::new(move |_, _| approvals.next().expect("unexpected reapproval"));
    let task = "惑星を作成してください。".repeat(120);
    assert_eq!(agent.run(&task).await["status"], "final_answer");
    let report = agent.run("Correction: keep assets. Test the build.").await;
    assert_eq!(report["status"], "final_answer", "{}", report["error"]);
    assert!(
        report["diagnostics"]
            .to_string()
            .contains("History compacted")
    );
    let events = report["events"].as_array().unwrap();
    assert_eq!(events[0]["arguments"]["changes"][0]["content"], code);
    assert_eq!(events[1]["result"]["status"], "denied");
    assert_eq!(events[2]["result"]["status"], "not_run");
    assert_eq!(events[3]["result"]["status"], "not_run");
    assert_eq!(events[4]["result"]["status"], "ok");
    assert!(!t.path().join("denied").exists());
    assert_eq!(report["modified_files"], json!(["scene.ts", "test.ts"]));
    let requests = server.requests.lock().unwrap();
    let view = &requests[2]["body"]["messages"];
    assert_eq!(view[1]["content"], task);
    assert_eq!(view[3], agent.messages[3]);
    assert_eq!(view[4]["content"], "Pending: test the build");
    assert_ne!(
        view[4]["tool_calls"][0]["function"]["arguments"]["changes"][0]["content"],
        code
    );
    assert_eq!(
        agent.messages[4]["tool_calls"][0]["function"]["arguments"]["changes"][0]["content"],
        code
    );
    for (index, status) in ["ok", "denied"].iter().enumerate() {
        let result = &view[5 + index];
        assert_eq!(view[4]["tool_calls"][index]["id"], result["tool_call_id"]);
        assert_eq!(
            serde_json::from_str::<Value>(result["content"].as_str().unwrap()).unwrap()["status"],
            *status
        );
    }
}

#[tokio::test]
async fn interactive_turn_reserves_output_after_measured_prompt_and_reply() {
    let server = common::Server::new(|_, _| {
        common::Reply::json(json!({
            "done":true,"prompt_eval_count":6130,"eval_count":40,"message":answer("done")
        }))
    });
    let (_t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let first = agent.run("Start").await;
    assert_eq!(first["status"], "final_answer");
    assert!(
        first["diagnostics"]
            .to_string()
            .contains("remaining 2022 of 8192")
    );
    let next = agent.run("Continue").await;
    assert_eq!(next["status"], "context_limit");
    assert!(next["error"].as_str().unwrap().contains("2048 reserved"));
    assert_eq!(server.requests.lock().unwrap().len(), 1);

    // Replacing the transcript invalidates both the view and its measurements.
    agent.messages.truncate(1);
    assert_eq!(agent.run("Fresh task").await["status"], "final_answer");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["body"]["messages"], json!(&agent.messages[..2]));
}

#[tokio::test]
async fn interactive_turn_compacts_a_measured_reply_only_once() {
    let server = common::Server::new(|_, request| {
        let response = if request["messages"].as_array().unwrap().len() == 2 {
            let mut message = answer("First answer");
            message["thinking"] = json!("x".repeat(2400));
            // Only the next user message puts the measured history over budget.
            json!({"done":true,"prompt_eval_count":5500,"eval_count":620,"message":message})
        } else {
            json!({"done":true,"prompt_eval_count":6130,"eval_count":40,"message":answer("done")})
        };
        common::Reply::json(response)
    });
    let (_t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    assert_eq!(agent.run("Start").await["status"], "final_answer");
    let next = agent.run("Continue").await;
    assert_eq!(next["status"], "final_answer");
    assert!(
        next["diagnostics"]
            .to_string()
            .contains("History compacted")
    );
    assert_eq!(agent.run("More").await["status"], "context_limit");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let reply = &requests[1]["body"]["messages"][2];
    assert_eq!(reply["content"], "First answer");
    assert!(reply.get("thinking").is_none());
    assert!(agent.messages[2].get("thinking").is_some());
}

#[tokio::test]
async fn compaction_keeps_the_measured_prefix_at_the_output_reserve_boundary() {
    // The fixture reports fewer tokens for whitespace than the JSON estimate.
    // This whole answer belongs to the next measured prompt.
    let prefix = format!("First line{}last line", " ".repeat(18_432));
    let retained = json!({"role":"assistant","content":"Second answer","tool_calls":[]});
    let follow_up = json!({"role":"user","content":"Continue"});
    let suffix = [&retained, &follow_up]
        .iter()
        .map(|message| message.to_string().len().div_ceil(3) + 8)
        .sum::<usize>();
    for excess in [0, 1] {
        let measured = 8192 - 2048 - suffix + excess;
        let mut reply = retained.clone();
        reply["thinking"] = json!("x".repeat(1800));
        let responses = std::cell::RefCell::new(VecDeque::from([
            json!({"done":true,"prompt_eval_count":5700,"eval_count":380,"message":answer(&prefix)}),
            json!({"done":true,"prompt_eval_count":measured,"eval_count":600,"message":reply}),
            json!({"done":true,"message":answer("done")}),
        ]));
        let server = common::Server::new(move |_, _| {
            common::Reply::json(responses.borrow_mut().pop_front().unwrap())
        });
        let (_t, a) = setup(vec![]);
        let mut agent = Agent::new(ollama(&server), a.runtime);
        assert_eq!(agent.run("Start").await["status"], "final_answer");
        assert_eq!(agent.run("Next").await["status"], "final_answer");
        let report = agent.run("Continue").await;
        let requests = server.requests.lock().unwrap();
        if excess == 0 {
            assert_eq!(report["status"], "final_answer", "{}", report["error"]);
            assert_eq!(requests.len(), 3);
            let messages = &requests[2]["body"]["messages"];
            assert_eq!(messages[2]["content"], prefix);
            assert_eq!(messages[4], retained);
            assert!(
                report["diagnostics"][0]
                    .as_str()
                    .unwrap()
                    .contains("0 remaining")
            );
        } else {
            assert_eq!(report["status"], "context_limit");
            assert!(report["error"].as_str().unwrap().contains("6145 tokens"));
            assert_eq!(requests.len(), 2);
        }
    }
}

#[tokio::test]
async fn compacting_a_large_generation_recounts_only_the_retained_reply() {
    let mut message = calls(vec![create("saved", "ok")]);
    message["thinking"] = json!("x".repeat(1950));
    let responses = std::cell::RefCell::new(VecDeque::from([
        json!({"done":true,"prompt_eval_count":5800,"eval_count":1900,"message":message}),
        json!({"done":true,"message":answer("done")}),
    ]));
    let server = common::Server::new(move |_, _| {
        common::Reply::json(responses.borrow_mut().pop_front().unwrap())
    });
    let (_t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("Create saved").await;
    assert_eq!(report["status"], "final_answer", "{}", report["error"]);
    assert_eq!(report["modified_files"], json!(["saved"]));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let view = &requests[1]["body"]["messages"];
    assert!(view[2].get("thinking").is_none());
    assert!(agent.messages[2].get("thinking").is_some());
    assert_eq!(view[2]["tool_calls"], agent.messages[2]["tool_calls"]);
    assert_eq!(view[3], agent.messages[3]);
    let retained = [&view[2], &view[3]]
        .iter()
        .map(|m| m.to_string().len().div_ceil(3) + 8)
        .sum::<usize>();
    assert!(report["diagnostics"].to_string().contains(&format!(
        "History compacted: estimated prompt usage {} tokens",
        5800 + retained
    )));
}

#[tokio::test]
async fn compacting_a_reply_cannot_spend_the_unchanged_prompt_budget() {
    let patch = "a".repeat(2400);
    let server = common::Server::new(move |_, request| {
        let message = if request["messages"].as_array().unwrap().len() == 2 {
            calls(vec![create("sample", &patch)])
        } else {
            answer("unexpected request")
        };
        common::Reply::json(json!({
            "done":true,"prompt_eval_count":6130,"eval_count":435,"message":message
        }))
    });
    let (t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("Create sample").await;
    assert_eq!(report["status"], "context_limit");
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert_eq!(
        fs::read_to_string(t.path().join("sample")).unwrap(),
        "a".repeat(2400)
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn length_retry_reclaims_measured_tool_growth_within_the_deletion_cap() {
    // The initial estimate fits. Ollama then reports more growth than the
    // estimate attributed to the tool result. Shortening it saves ~1040 bytes.
    for (measured, expected) in [(7000, "final_answer"), (7300, "context_limit")] {
        let responses = std::cell::RefCell::new(VecDeque::from([
            json!({"done":true,"prompt_eval_count":5400,"eval_count":60,
                "message":calls(vec![call("run_command", json!({"argv":["cat","file"]}))])}),
            json!({"done":true,"done_reason":"length","prompt_eval_count":measured}),
            json!({"done":true,"message":answer("finished")}),
        ]));
        let server = common::Server::new(move |_, _| {
            common::Reply::json(responses.borrow_mut().pop_front().unwrap())
        });
        let (t, a) = setup(vec![]);
        let output = "x".repeat(1470);
        fs::write(t.path().join("file"), &output).unwrap();
        let mut agent = Agent::new(ollama(&server), a.runtime);
        let report = agent.run("Read file").await;
        assert_eq!(report["status"], expected, "{:?}", report["diagnostics"]);
        assert_eq!(report["checks"][0]["result"]["output"], output);
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[1]["body"]["messages"], json!(&agent.messages[..4]));
        if expected == "final_answer" {
            assert_eq!(requests.len(), 3);
            let retry = &requests[2]["body"]["messages"];
            assert!(retry[0]["content"].as_str().unwrap().contains("cut off"));
            let result: Value =
                serde_json::from_str(retry[3]["content"].as_str().unwrap()).unwrap();
            assert_eq!(result["compacted"], true);
        } else {
            assert_eq!(requests.len(), 2);
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn compaction_skips_tool_output_when_its_excerpt_costs_more_than_measured() {
    // Ollama charged just 120 tokens for the call and its whitespace-heavy result.
    let read = call("run_command", json!({"argv":["cat","file"]}));
    let mut reply = answer(&"a".repeat(1000));
    reply["thinking"] = json!("x".repeat(1800));
    let responses = std::cell::RefCell::new(VecDeque::from([
        json!({"done":true,"prompt_eval_count":5580,"eval_count":60,
            "message":{"role":"assistant","content":"","tool_calls":[read]}}),
        json!({"done":true,"prompt_eval_count":5700,"eval_count":600,"message":reply}),
        json!({"done":true,"message":answer("finished")}),
    ]));
    let server = common::Server::new(move |_, _| {
        common::Reply::json(responses.borrow_mut().pop_front().unwrap())
    });
    let (t, a) = setup(vec![]);
    fs::write(t.path().join("file"), " ".repeat(1000)).unwrap();
    let mut agent = Agent::new(ollama(&server), a.runtime);
    assert_eq!(agent.run("Read file").await["status"], "final_answer");
    let report = agent.run("Continue again").await;
    assert_eq!(report["status"], "final_answer", "{}", report["error"]);
    assert!(
        report["diagnostics"][0]
            .as_str()
            .unwrap()
            .contains("6081 tokens, 2048 reserved for output, 63 remaining of 8192"),
        "{}",
        report["diagnostics"]
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let view = requests[2]["body"]["messages"].as_array().unwrap();
    assert_eq!(view[..4], agent.messages[..4]);
    assert!(view[4].get("thinking").is_none());
    assert_eq!(view[4]["content"], reply["content"]);
    assert_eq!(requests[2]["body"]["options"]["num_predict"], 2048);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn compacting_tool_output_preserves_the_measured_prefix_and_later_reply() {
    let server = common::Server::new(|_, request| {
        let response = match request["messages"].as_array().unwrap().len() {
            2 => json!({"done":true,"prompt_eval_count":4700,"eval_count":60,
                "message":calls(vec![call("run_command", json!({"argv":["cat","file"]}))])}),
            4 => json!({"done":true,"prompt_eval_count":4820,"eval_count":1700,
                "message":{"role":"assistant","content":"","tool_calls":[create("saved","ok")]}}),
            _ => json!({"done":true,"message":answer("unexpected request")}),
        };
        common::Reply::json(response)
    });
    let (t, a) = setup(vec![]);
    let output = " ".repeat(3300);
    fs::write(t.path().join("file"), &output).unwrap();
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("Read file and create saved").await;
    // Even removing the entire tool result leaves 4700 + 1700 > 8192 - 2048.
    assert_eq!(report["checks"][0]["result"]["output"], output);
    assert_eq!(report["modified_files"], json!(["saved"]));
    assert_eq!(
        report["status"], "context_limit",
        "{}",
        report["diagnostics"]
    );
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

// A replay would still match the original span and turn "ab" into "abb".
fn replace(path: &str) -> Value {
    update(path, "a", "a", "ab")
}

#[tokio::test]
async fn recovery_blocks_duplicate_edits_in_the_retry_batch_and_later_steps() {
    let (t, mut agent) = setup(vec![]);
    fs::write(t.path().join("sample"), "a").unwrap();
    agent.provider.0.extend([
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            read_source("sample"),
            replace("sample"),
            replace("sample"),
        ])),
        Ok(calls(vec![replace("sample")])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Edit sample once").await;
    assert_eq!(report["status"], "final_answer");
    assert_eq!(fs::read_to_string(t.path().join("sample")).unwrap(), "ab");
    let events = &report["events"];
    assert_eq!(events[1]["result"]["status"], "ok");
    assert_eq!(events[2]["result"]["status"], "not_run");
    assert_eq!(events[3]["result"]["status"], "not_run");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_blocks_equivalent_edits_after_a_fresh_read() {
    use cognix::runtime::hash;
    let (root, mut agent) = setup(vec![]);
    fs::write(root.path().join("file"), "x a c").unwrap();
    let read = call("read_patch_source", json!({"path":"file"}));
    let edit = |before: &str, old: &str, new: &str| update("file", before, old, new);
    agent.provider.0.extend([
        Ok(calls(vec![read.clone(), edit("x a c", "a", "ab")])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![read])),
        Ok(calls(vec![
            edit("x ab c", "a", "ab"),
            edit("x ab c", "x a", "x ab"),
            edit("x ab c", "c", "d"),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Edit file").await;
    let events = &report["events"];
    assert_eq!(events[2]["result"]["sha256"], hash(b"x ab c"));
    assert_eq!(events[3]["result"]["status"], "not_run");
    assert_eq!(events[4]["result"]["status"], "not_run");
    assert_eq!(events[5]["result"]["status"], "ok");
    assert_eq!(fs::read(root.path().join("file")).unwrap(), b"x ab d");
}

#[tokio::test]
async fn recovery_blocks_regrouped_checkpoint_edits_before_approval() {
    for approved in [true, false] {
        let (root, a) = setup(vec![]);
        for path in ["single", "multiple"] {
            fs::write(root.path().join(path), "a c e").unwrap();
        }
        let change = |path: &str, source: &str, edits: &[(&str, &str)]| {
            let edits: Vec<_> = edits
                .iter()
                .map(|(old, new)| json!({"old_text":old,"new_text":new}))
                .collect();
            json!({"op":"update","path":path,"sha256":cognix::runtime::hash(source.as_bytes()),"edits":edits})
        };
        let patch = |changes: Value| call("apply_patch", json!({"version":2,"changes":changes}));
        let reads = calls(vec![read_source("single"), read_source("multiple")]);
        let checkpoint = patch(json!([
            change("single", "a c e", &[("a", "ab")]),
            change("multiple", "a c e", &[("a", "ab"), ("e", "ef")])
        ]));
        let single = if approved { "ab c e" } else { "a c e" };
        let multiple = if approved { "ab c ef" } else { "a c e" };
        let combined = patch(json!([
            {"op":"add","path":"sibling","content":"must not run"},
            change("single", single, &[("c", "d"), ("a", "ab")])
        ]));
        // Retry just the second edit, with a wider anchor.
        let split = update("multiple", multiple, "c e", "c ef");
        let remaining = patch(json!([
            change("single", single, &[("c", "d")]),
            change("multiple", multiple, &[("c", "d")])
        ]));
        // After progress, even the denied case has a new hash. The new
        // sibling anchor "d" cannot be resolved on the checkpoint source.
        let later = patch(json!([change(
            "single",
            &single.replace('c', "d"),
            &[("d", "x"), ("a", "ab")]
        )]));
        let responses = std::cell::RefCell::new(VecDeque::from([
            json!({"done":true,"message":reads}),
            json!({"done":true,"done_reason":"length",
                   "message":calls(vec![checkpoint, create("tail", "discard")])}),
            json!({"done":true,"message":reads}),
            json!({"done":true,"message":calls(vec![combined, split])}),
            json!({"done":true,"message":calls(vec![remaining])}),
            json!({"done":true,"message":calls(vec![read_source("single")])}),
            json!({"done":true,"message":calls(vec![later])}),
            json!({"done":true,"message":answer("done")}),
        ]));
        let server = common::Server::new(move |_, _| {
            common::Reply::json(responses.borrow_mut().pop_front().unwrap())
        });
        let mut agent = Agent::new(ollama(&server), a.runtime);
        let mut decisions = [approved, true].into_iter();
        agent.runtime.approve = Box::new(move |_, preview| {
            assert!(preview.contains("single") && preview.contains("multiple"));
            decisions.next().expect("unexpected reapproval")
        });
        let report = agent.run("Edit both files").await;
        assert_eq!(report["status"], "final_answer", "{}", report["error"]);
        let events = &report["events"];
        let first = if approved { "ok" } else { "denied" };
        assert_eq!(events[2]["result"]["status"], first);
        for index in [5, 6, 9] {
            assert_eq!(events[index]["result"]["status"], "not_run");
            assert_eq!(events[index]["result"]["executed"], false);
            assert_eq!(events[index]["result"]["policy_refusal"], true);
        }
        assert_eq!(events[7]["result"]["status"], "ok");
        assert!(!root.path().join("sibling").exists());
        for (path, source) in [("single", single), ("multiple", multiple)] {
            assert_eq!(
                fs::read_to_string(root.path().join(path)).unwrap(),
                source.replace('c', "d")
            );
        }
    }
}

async fn check_checkpoint_replays(
    approved: bool,
    original: &str,
    checkpoint: (&str, &str),
    retries: &[(&str, &str)],
    remaining: (&str, &str),
) {
    check_checkpoint_replays_after(approved, original, checkpoint, None, retries, remaining).await;
}

async fn check_checkpoint_replays_after(
    approved: bool,
    original: &str,
    checkpoint: (&str, &str),
    intervening: Option<(&str, &str)>,
    retries: &[(&str, &str)],
    remaining: (&str, &str),
) {
    let (root, a) = setup(vec![]);
    let path = root.path().join("app");
    fs::write(&path, original).unwrap();
    let expected = original.replacen(checkpoint.0, checkpoint.1, 1);
    let checkpoint_source = if approved { &expected } else { original };
    let mut responses = VecDeque::from([
        json!({"done":true,"message":calls(vec![read_source("app")])}),
        json!({"done":true,"done_reason":"length","message":calls(vec![
            update("app", original, checkpoint.0, checkpoint.1), create("tail", "discard")
        ])}),
        json!({"done":true,"message":calls(vec![read_source("app")])}),
    ]);
    let changed = intervening.map(|(old, new)| {
        responses.extend([
            json!({"done":true,"message":calls(vec![update("app", checkpoint_source, old, new)])}),
            json!({"done":true,"message":calls(vec![read_source("app")])}),
        ]);
        checkpoint_source.replacen(old, new, 1)
    });
    let current = changed.as_deref().unwrap_or(checkpoint_source);
    let replays = retries
        .iter()
        .map(|(old, new)| {
            let mut proposal = update("app", current, old, new);
            proposal["function"]["arguments"]["changes"]
                .as_array_mut()
                .unwrap()
                .push(json!({"op":"add","path":"sibling","content":"must not run"}));
            proposal
        })
        .collect();
    let (old, new) = remaining;
    if !retries.is_empty() {
        responses.push_back(json!({"done":true,"message":calls(replays)}));
    }
    responses.extend([
        json!({"done":true,"message":calls(vec![update("app", current, old, new)])}),
        json!({"done":true,"message":answer("done")}),
    ]);
    let responses = std::cell::RefCell::new(responses);
    let server = common::Server::new(move |_, _| {
        common::Reply::json(responses.borrow_mut().pop_front().unwrap())
    });
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let mut decisions = [approved, true]
        .into_iter()
        .chain(intervening.map(|_| true));
    agent.runtime.approve = Box::new(move |_, preview| {
        assert!(!preview.contains("sibling"), "replay reached approval");
        decisions.next().expect("unexpected reapproval")
    });
    let report = agent.run("Apply each edit once").await;
    assert_eq!(report["status"], "final_answer", "{}", report["error"]);
    let events = &report["events"];
    assert_eq!(
        events[1]["result"]["status"],
        if approved { "ok" } else { "denied" }
    );
    let first_retry = if intervening.is_some() {
        assert_eq!(events[3]["result"]["status"], "ok");
        5
    } else {
        3
    };
    assert_eq!(
        events[first_retry - 1]["result"]["sha256"],
        cognix::runtime::hash(current.as_bytes())
    );
    let last = first_retry + retries.len();
    for index in first_retry..last {
        assert_eq!(events[index]["result"]["status"], "not_run");
        assert_eq!(events[index]["result"]["executed"], false);
        assert_eq!(events[index]["result"]["policy_refusal"], true);
    }
    assert!(!root.path().join("sibling").exists());
    assert_eq!(events[last]["result"]["status"], "ok");
    assert_eq!(fs::read_to_string(path).unwrap(), current.replace(old, new));
}

#[tokio::test]
async fn recovery_blocks_a_standalone_word_bundled_with_a_new_line() {
    for approved in [true, false] {
        check_checkpoint_replays(
            approved,
            "#!/bin/sh\nrun\n",
            ("run", "setup\nrun"),
            &[("run", "setup\nbuild\nrun")],
            ("run", "build\nrun"),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_blocks_a_denied_value_with_a_trailing_comment() {
    check_checkpoint_replays(
        false,
        "enabled = false",
        ("false", "true"),
        &[
            ("false", "true # enable"),
            ("false", "true // enable"),
            ("false", "true;"),
            ("false", "true; // enable"),
        ],
        ("false", "auto # true"),
    )
    .await;
}

#[tokio::test]
async fn recovery_allows_a_matching_call_in_a_new_function() {
    for original in ["run();", "init();\nrun();"] {
        check_checkpoint_replays(
            true,
            original,
            ("run();", "log();\nrun();"),
            &[
                ("run();", "function reset() {\n  log();\n}\nlog();\nrun();"),
                ("run();", "print(\"{\");\nlog();\nrun();"),
            ],
            ("run();", "function reset() {\n  log();\n}\nrun();"),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_blocks_an_insertion_bundled_with_a_rename_of_the_next_call() {
    for approved in [true, false] {
        check_checkpoint_replays(
            approved,
            "init();\nrun();",
            ("run();", "audit();\nrun();"),
            &[("run();", "audit();\ncheck();")],
            ("run();", "check();"),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_blocks_a_denied_replacement_during_formatting() {
    check_checkpoint_replays(
        false,
        "enabled=false\n",
        ("false", "true"),
        &[
            ("enabled=false", "enabled = true"),
            ("enabled=false", "enabled = true # enable"),
            ("enabled=false", "enabled = true\nvisible = true"),
        ],
        ("enabled=false", "enabled = auto\nvisible = true"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_a_repeated_suffix_during_a_receiver_change() {
    check_checkpoint_replays(
        true,
        "foo.bar()",
        ("foo.bar()", "foo.barAsync()"),
        &[("foo.barAsync()", "baz.barAsyncAsync(args)")],
        ("foo.barAsync()", "baz.barAsync(args)"),
    )
    .await;
}

#[tokio::test]
async fn recovery_allows_a_qualified_call_beside_a_standalone_call() {
    check_checkpoint_replays(
        true,
        "run();\n",
        ("run();", "log();\nrun();"),
        &[("run();", "log();\nrun();")],
        ("run();", "metrics.log();\nrun();"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_a_repeated_suffix_bundled_with_arguments() {
    check_checkpoint_replays(
        true,
        "foo.bar()",
        ("foo.bar()", "foo.barAsync()"),
        &[("foo.barAsync()", "foo.barAsyncAsync(args)")],
        ("foo.barAsync()", "foo.barAsync(args)"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_a_formatted_denied_change_bundled_with_a_new_setting() {
    check_checkpoint_replays_after(
        false,
        "enabled=false\n",
        ("enabled=false", "enabled=true"),
        Some(("enabled=false", "enabled = false")),
        &[
            ("enabled = false", "enabled = true\nvisible = true"),
            ("enabled = false", "enabled = true\ncount = 2"),
            ("enabled = false", "visible = true\nenabled = true"),
        ],
        ("enabled = false", "enabled = auto\nvisible = true"),
    )
    .await;
}

#[tokio::test]
async fn recovery_allows_a_new_statement_bundled_with_arguments() {
    check_checkpoint_replays(
        true,
        "run();",
        ("run();", "await run();"),
        &[("await run();", "await check();\nawait await run(args);")],
        ("await run();", "await check();\nawait run(args);"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_a_repeated_suffix_after_changing_the_receiver_and_arguments() {
    let suffix = ("bar", "barAsync");
    check_checkpoint_replays_after(
        true,
        "foo.bar()",
        suffix,
        Some(("foo.barAsync()", "baz.barAsync(args)")),
        &[suffix, ("barAsync(args)", "barAsyncAsync(args)")],
        ("args", "args, options"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_a_denied_setting_after_adding_a_header_and_formatting() {
    let enable = ("false", "true");
    check_checkpoint_replays_after(
        false,
        "enabled=false\n",
        enable,
        Some(("enabled=false", "# Configuration\nenabled = false")),
        &[enable, ("enabled = false", "enabled = true")],
        ("enabled = false", "enabled = false\nvisible = true"),
    )
    .await;
}

#[tokio::test]
async fn recovery_allows_a_modifier_on_a_newly_inserted_statement() {
    check_checkpoint_replays_after(
        true,
        "run();",
        ("run();", "await run();"),
        Some(("await run();", "check();\nawait run();")),
        &[("run();", "await run();")],
        ("check();", "await check();"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_a_repeated_suffix_after_adding_arguments() {
    let suffix = ("bar", "barAsync");
    check_checkpoint_replays_after(
        true,
        "foo.bar()",
        suffix,
        Some(("()", "(args)")),
        &[suffix, ("barAsync(args)", "barAsyncAsync(args)")],
        ("args", "args, options"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_a_denied_value_change_after_formatting() {
    let enable = ("false", "true");
    check_checkpoint_replays_after(
        false,
        "enabled=false\n",
        enable,
        Some(("=", " = ")),
        &[enable],
        ("enabled = false", "enabled = false\nvisible = true"),
    )
    .await;
    // Both settings now have the same value. Only the original one is protected.
    check_checkpoint_replays_after(
        false,
        "enabled=false\n",
        enable,
        Some(("enabled=false", "enabled = false\nvisible = false")),
        &[("enabled = false", "enabled = true")],
        ("visible = false", "visible = true"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_an_insertion_after_renaming_the_preceding_statement() {
    let insertion = ("run();", "audit();\nrun();");
    for approved in [true, false] {
        check_checkpoint_replays_after(
            approved,
            "init();\nrun();",
            insertion,
            Some(("init()", "start()")),
            &[insertion],
            ("run();", "check();\nrun();"),
        )
        .await;
    }
    // Renaming the preceding call to the same name adds no statement.
    check_checkpoint_replays(
        false,
        "init();\nrun();",
        insertion,
        &[],
        ("init()", "audit()"),
    )
    .await;
}

#[tokio::test]
async fn recovery_tracks_a_modifier_after_renaming_its_statement() {
    for (approved, indent) in [(true, ""), (false, ""), (true, "  ")] {
        let modifier = if approved { "await " } else { "" };
        let current = format!("{indent}{modifier}start();");
        let remaining = format!("{indent}await check();\n{current}");
        let bundled = remaining.replace("start", "await start");
        check_checkpoint_replays_after(
            approved,
            &format!("{indent}run();"),
            ("run();", "await run();"),
            Some(("run", "start")),
            &[
                ("start", "await start"),
                ("start", "await restart"),
                (&current, &bundled),
            ],
            (&current, &remaining),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_blocks_an_insertion_shifted_by_another_statement() {
    let anchor = "start();";
    // "audit();" shares one more trailing character with "start();" than
    // "log();" does. The bundled insertion can shift in either direction.
    for (approved, original, first, next) in [
        (true, anchor, "log();", "audit();"),
        (false, anchor, "log();", "audit();"),
        (true, anchor, "audit();", "log();"),
        (true, anchor, "restart();", "audit();"),
        (true, "start();\nlong();", "log();", "audit();"),
    ] {
        let completed = format!("{anchor}\n{first}");
        let current = if approved { &completed } else { anchor };
        let retry = format!("{current}\n{first}\n{next}");
        let remaining = format!("{current}\n{next}");
        check_checkpoint_replays(
            approved,
            original,
            (anchor, &completed),
            &[(current, &retry)],
            (current, &remaining),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_blocks_a_deletion_bundled_with_an_earlier_removal() {
    let current = "init();\naudit();\nrun();\n";
    for (approved, original) in [
        (true, "init();\naudit();\naudit();\nrun();\n"),
        (false, current),
    ] {
        check_checkpoint_replays(
            approved,
            original,
            ("audit();\nrun();", "run();"),
            &[(current, "run();\n"), (current, "run();\nfinish();\n")],
            (current, "audit();\nrun();\n"),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_blocks_a_deletion_that_still_matches_after_a_fresh_read() {
    let deletion = ("audit();\nrun();", "run();");
    check_checkpoint_replays(
        true,
        "audit();\naudit();\nrun();\n",
        deletion,
        &[deletion],
        ("run();", "finish();"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_repeated_deletions_with_fresh_anchors() {
    let current = "init();\naudit();\nrun();";
    check_checkpoint_replays(
        true,
        "init();\naudit();\naudit();\nrun();",
        ("audit();\nrun();", "run();"),
        &[(current, "init();\nrun();")],
        ("run();", "finish();"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_another_list_item_deletion_bundled_with_an_addition() {
    let current = "flags = [read, default]";
    check_checkpoint_replays(
        true,
        "flags = [read, read, default]",
        ("read, default", "default"),
        &[(current, "flags = [default, write]")],
        (current, "flags = [read, default, write]"),
    )
    .await;
}

#[tokio::test]
async fn recovery_blocks_a_repeated_deletion_bundled_with_an_addition() {
    let anchor = "audit();\nrun();";
    let extended = "run();\nfinish();";
    // The last unchanged line can gain a newline with the addition.
    for (approved, original) in [
        (true, "audit();\naudit();\nrun();\n"),
        (false, "audit();\naudit();\nrun();"),
    ] {
        check_checkpoint_replays(
            approved,
            original,
            (anchor, "run();"),
            &[(anchor, extended)],
            ("run();", extended),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_distinguishes_a_replayed_replacement_from_a_new_setting() {
    check_checkpoint_replays(
        false,
        "enabled=false\n",
        ("false", "true"),
        &[
            ("enabled=false", "enabled=true\nvalue=2"),
            ("enabled=false", "value=2\nenabled=true"),
        ],
        ("enabled=false", "enabled=false\nvalue=2"),
    )
    .await;
    check_checkpoint_replays(
        false,
        "enabled=false",
        ("false", "true"),
        &[("enabled=false", "extra=1\nenabled=true\nvalue=2")],
        ("enabled=false", "extra=true\nenabled=false\nvalue=2"),
    )
    .await;
    check_checkpoint_replays(
        true,
        "enabled=false\n",
        ("false", "true"),
        &[],
        ("enabled=true", "enabled=true\nvisible=true\nvalue=2"),
    )
    .await;
}

#[tokio::test]
async fn recovery_allows_independent_statements_with_the_same_keyword() {
    for (original, completed, repeated, remaining) in [
        (
            "run();",
            "await run();",
            "await await run();",
            "await check();\nawait run();",
        ),
        (
            "fn run() {}",
            "pub fn run() {}",
            "pub pub fn run() {}",
            "pub fn check() {}\npub fn run() {}",
        ),
    ] {
        let bundled = remaining.replace(completed, repeated);
        check_checkpoint_replays(
            true,
            original,
            (original, completed),
            &[(completed, repeated), (completed, &bundled)],
            (completed, remaining),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_allows_new_statements_after_completing_a_terminator() {
    for (original, completed, repeated, remaining) in [
        ("start()", "start();", "start();;", "start();\nrun();"),
        ("first", "first\n", "first\n\n", "first\nsecond\n"),
    ] {
        let bundled = remaining.replacen(completed, repeated, 1);
        check_checkpoint_replays(
            true,
            original,
            (original, completed),
            &[(completed, repeated), (completed, &bundled)],
            (completed, remaining),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_blocks_replays_around_unchanged_and_renamed_anchors() {
    let wrapped = "before(); run(); after();";
    check_checkpoint_replays(
        true,
        "run();",
        ("run();", wrapped),
        &[("run();", wrapped)],
        ("run();", "work();"),
    )
    .await;
    for approved in [true, false] {
        check_checkpoint_replays(
            approved,
            "start();",
            ("start();", "registerX();\nstart();"),
            &[("start();", "registerX();\nrun();")],
            ("start();", "run();"),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_blocks_replays_inside_one_replacement_before_approval() {
    let anchor = "  start();\n";
    let original = "  start();\n  end();\n";
    let first = "  registerX();\n  start();\n  end();\n";
    for approved in [true, false] {
        // The updated anchor only exists after the checkpoint. In the
        // denied case, the same insertion is bundled with a separate rename.
        let current = if approved { first } else { original };
        let retry = if approved {
            format!("  registerX();\n{current}")
        } else {
            first.replace("end()", "finish()")
        };
        check_checkpoint_replays(
            approved,
            original,
            (original, first),
            &[
                (anchor, "  registerX();\n  registerY();\n  start();\n"),
                (current, &retry),
                (anchor, "  registerX();\n  run();\n"),
            ],
            (anchor, "  registerY();\n  start();\n"),
        )
        .await;
    }
}

#[tokio::test]
async fn recovery_distinguishes_inserted_identifiers_with_a_common_suffix() {
    let (root, mut agent) = setup(vec![]);
    let path = root.path().join("flags");
    let original = "flags = [default]";
    let current = "flags = [read, default]";
    fs::write(&path, original).unwrap();
    let insert = |source, text| update("flags", source, "default", text);
    agent.provider.0.extend([
        Ok(calls(vec![
            read_source("flags"),
            insert(original, "read, default"),
        ])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            read_source("flags"),
            insert(current, "read, default"),
            insert(current, "thread, default"),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Add read and thread flags").await;
    let events = &report["events"];
    assert_eq!(events[1]["result"]["status"], "ok");
    assert_eq!(events[3]["result"]["status"], "not_run");
    assert_eq!(events[4]["result"]["status"], "ok");
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "flags = [read, thread, default]"
    );
}

#[tokio::test]
async fn recovery_recognizes_completed_and_denied_edits_with_different_spans() {
    let (t, mut agent) = setup(vec![]);
    let original = "let a = 1;\nlet c = 2;";
    for path in ["saved", "denied"] {
        fs::write(t.path().join(path), original).unwrap();
    }
    let edit = |path: &str, old: &str, new: &str| update(path, original, old, new);
    let mut approvals = [true, false, true].into_iter();
    agent.runtime.approve = Box::new(move |_, _| approvals.next().expect("unexpected reapproval"));
    agent.provider.0.extend([
        Ok(calls(vec![
            read_source("saved"),
            read_source("denied"),
            edit("saved", "let a", "let ab"),
            edit("denied", "let a", "let ab"),
        ])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            read_source("saved"),
            update("saved", "let ab = 1;\nlet c = 2;", "a", "ab"),
            edit("denied", "a", "ab"),
            update("saved", "let ab = 1;\nlet c = 2;", "c", "cb"),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Edit both files").await;
    assert_eq!(report["status"], "final_answer");
    for (index, status) in ["ok", "ok", "ok", "denied", "ok", "not_run", "not_run", "ok"]
        .iter()
        .enumerate()
    {
        assert_eq!(report["events"][index]["result"]["status"], *status);
    }
    assert_eq!(
        fs::read_to_string(t.path().join("saved")).unwrap(),
        "let ab = 1;\nlet cb = 2;"
    );
    assert_eq!(
        fs::read_to_string(t.path().join("denied")).unwrap(),
        original
    );
}

#[tokio::test]
async fn recovery_uses_filesystem_case_rules_for_completed_and_denied_patches() {
    let (t, mut agent) = setup(vec![]);
    fs::create_dir(t.path().join("src")).unwrap();
    for name in ["sample", "src/blocked"] {
        fs::write(t.path().join(name), "a").unwrap();
    }
    let aliases = t.path().join("Sample").try_exists().unwrap();
    if !aliases {
        fs::create_dir(t.path().join("Src")).unwrap();
        for name in ["Sample", "Src/Blocked"] {
            fs::write(t.path().join(name), "a").unwrap();
        }
    }
    let mut approvals = [true, false, false].into_iter();
    agent.runtime.approve = Box::new(move |_, _| {
        approvals.next().unwrap_or_else(|| {
            assert!(!aliases, "unexpected reapproval for a case alias");
            true
        })
    });
    agent.provider.0.extend([
        Ok(calls(vec![
            read_source("sample"),
            read_source("src/blocked"),
            replace("sample"),
            replace("src/blocked"),
            create("missing", "new"),
        ])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            read_source("Sample"),
            read_source("Src/Blocked"),
            replace("Sample"),
            replace("Src/Blocked"),
            create("Missing", "new"),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Edit the project").await;
    assert_eq!(report["status"], "final_answer");
    let events = &report["events"];
    for (index, status) in ["ok", "denied", "denied"].iter().enumerate() {
        assert_eq!(events[index + 2]["result"]["status"], *status);
        assert_eq!(
            events[index + 7]["result"]["status"],
            if aliases { "not_run" } else { "ok" }
        );
    }
    assert_eq!(events[7]["arguments"]["changes"][0]["path"], "Sample");
    assert_eq!(fs::read_to_string(t.path().join("sample")).unwrap(), "ab");
    assert_eq!(
        fs::read_to_string(t.path().join("src/blocked")).unwrap(),
        "a"
    );
    assert!(!t.path().join("missing").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_rechecks_approval_and_honors_denials_under_executable_aliases() {
    let (t, mut agent) = setup(vec![]);
    let append = |shell: &str, file: &str| {
        call(
            "run_command",
            json!({"argv":[shell,"-c",format!("printf x >> {file}")]}),
        )
    };
    let mut approvals = [true, false, false].into_iter();
    agent.runtime.approve = Box::new(move |_, _| approvals.next().expect("unexpected reapproval"));
    agent.provider.0.extend([
        Ok(calls(vec![
            append("sh", "saved"),
            append("/bin/sh", "denied"),
        ])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            append("/bin/sh", "saved"),
            append("sh", "denied"),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Append once").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    for (index, (program, status)) in [
        ("sh", "passed"),
        ("/bin/sh", "denied"),
        ("/bin/sh", "denied"),
        ("sh", "not_run"),
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(checks[index]["arguments"]["argv"][0], *program);
        assert_eq!(checks[index]["result"]["status"], *status);
    }
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "x");
    assert!(!t.path().join("denied").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_reviews_fresh_commands_but_blocks_refused_commands_wrapped_in_env() {
    let (t, mut agent) = setup(vec![]);
    let direct = json!(["sh", "-c", "printf x >> saved"]);
    let wrapped = json!(["/usr/bin/env", "/bin/sh", "-c", "printf x >> saved"]);
    let denied = json!(["env", "--", "sh", "-c", "printf x >> denied"]);
    let unwrapped = json!(["/bin/sh", "-c", "printf x >> denied"]);
    let mut approvals = [
        (direct.clone(), true),
        (denied.clone(), false),
        (wrapped.clone(), true),
    ]
    .into_iter();
    agent.runtime.approve = Box::new(move |_, preview| {
        let (argv, allow) = approvals.next().expect("unexpected reapproval");
        assert!(preview.contains(&format!("argv = {argv}")));
        allow
    });
    let command = |argv: &Value| call("run_command", json!({"argv":argv}));
    agent.provider.0.extend([
        Ok(calls(vec![command(&direct), command(&denied)])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![command(&wrapped), command(&unwrapped)])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Append twice").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    for (index, (argv, status)) in [
        (direct, "passed"),
        (denied, "denied"),
        (wrapped, "passed"),
        (unwrapped, "not_run"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(checks[index]["arguments"]["argv"], argv);
        assert_eq!(checks[index]["result"]["status"], status);
    }
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "xx");
    assert!(!t.path().join("denied").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_reviews_script_aliases_and_preserves_read_refusals() {
    let (t, mut agent) = setup(vec![]);
    fs::write(t.path().join("append.sh"), "printf x >> saved\n").unwrap();
    let mut approvals = [
        (json!(["sh", "append.sh"]), true),
        (json!(["cat", "file"]), false),
        (json!(["sh", "./append.sh"]), false),
    ]
    .into_iter();
    agent.runtime.approve = Box::new(move |_, preview| {
        let (argv, allow) = approvals.next().expect("unexpected reapproval");
        assert!(preview.contains(&format!("argv = {argv}")));
        allow
    });
    let command = |program: &str, path: &str| call("run_command", json!({"argv":[program,path]}));
    agent.provider.0.extend([
        Ok(calls(vec![
            command("sh", "append.sh"),
            command("cat", "file"),
        ])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            command("sh", "./append.sh"),
            command("cat", "./file"),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Append once and inspect file").await;
    assert_eq!(report["status"], "final_answer");
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "x");
    let checks = &report["checks"];
    for (index, status) in ["passed", "denied", "denied", "not_run"].iter().enumerate() {
        assert_eq!(checks[index]["result"]["status"], *status);
    }
    assert_eq!(checks[2]["arguments"]["argv"], json!(["sh", "./append.sh"]));
    assert_eq!(checks[3]["arguments"]["argv"], json!(["cat", "./file"]));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_rechecks_approval_and_preserves_denials_for_shell_script_aliases() {
    for shell in [&["bash"][..], &["sh", "-e"], &["zsh"]] {
        check_script_aliases(shell, "sh", "printf x >> saved\n").await;
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_rechecks_approval_and_preserves_denials_for_node_script_aliases() {
    if std::path::Path::new("/opt/homebrew/bin/node").is_file() {
        check_script_aliases(
            &["node", "--openssl-config=/dev/null"],
            "cjs",
            "require('node:fs').appendFileSync('saved', 'x')",
        )
        .await;
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_rechecks_approval_and_preserves_denials_for_python_script_aliases() {
    check_script_aliases(
        &["/opt/homebrew/bin/python3", "-I", "-B"],
        "py",
        "with open('saved', 'a') as f: f.write('x')",
    )
    .await;
}

#[cfg(target_os = "macos")]
async fn check_script_aliases(interpreter: &[&str], extension: &str, script: &str) {
    let (t, mut agent) = setup(vec![]);
    let saved = format!("record.{extension}");
    let denied = format!("denied.{extension}");
    fs::write(t.path().join(&saved), script).unwrap();
    fs::write(t.path().join(&denied), script.replace("saved", "denied")).unwrap();
    let argv = |path: &str| json!([interpreter, &[path]].concat());
    let commands = [
        argv(&saved),
        argv(&denied),
        argv(&format!("./{saved}")),
        argv(&format!("./{denied}")),
    ];
    let mut approvals = [
        (commands[0].clone(), true),
        (commands[1].clone(), false),
        (commands[2].clone(), false),
    ]
    .into_iter();
    agent.runtime.approve = Box::new(move |_, preview| {
        let (argv, allow) = approvals.next().expect("unexpected reapproval");
        assert!(preview.contains(&format!("argv = {argv}")));
        allow
    });
    let run = |index: usize| call("run_command", json!({"argv":commands[index]}));
    agent.provider.0.extend([
        Ok(calls(vec![run(0), run(1)])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![run(2), run(3)])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Append once").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    for (index, argv) in commands.iter().enumerate() {
        assert_eq!(checks[index]["arguments"]["argv"], *argv);
    }
    assert_eq!(
        checks[0]["result"]["status"], "passed",
        "{}",
        checks[0]["result"]
    );
    assert_eq!(checks[1]["result"]["status"], "denied");
    assert_eq!(checks[2]["result"]["status"], "denied");
    assert_eq!(checks[3]["result"]["status"], "not_run");
    assert_eq!(checks[3]["result"]["policy_refusal"], true);
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "x");
    assert!(!t.path().join("denied").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_keeps_shell_options_commands_and_script_arguments_literal() {
    let (t, mut agent) = setup(vec![]);
    fs::write(t.path().join("task.sh"), "exit 0\n").unwrap();
    agent.runtime.approve = Box::new(|_, _| false);
    let run = |argv: &[&str]| call("run_command", json!({"argv":argv}));
    agent.provider.0.extend([
        Ok(calls(vec![
            run(&["bash", "-eu", "--", "task.sh", "file"]),
            run(&["sh", "-ec", "task.sh"]),
        ])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            run(&["bash", "-eu", "./task.sh", "file"]),
            run(&["bash", "-ex", "./task.sh", "file"]),
            run(&["bash", "-eu", "./task.sh", "./file"]),
            run(&["sh", "-ec", "./task.sh"]),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Check script invocations").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    assert_eq!(checks[2]["result"]["status"], "not_run");
    for index in [0, 1, 3, 4, 5] {
        assert_eq!(checks[index]["result"]["status"], "denied");
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_resolves_symlink_parents_and_absolute_project_aliases() {
    let (t, mut agent) = setup(vec![]);
    fs::create_dir_all(t.path().join("sub/nested")).unwrap();
    fs::write(t.path().join("sub/append.sh"), "printf x >> saved\n").unwrap();
    fs::write(t.path().join("sub/file"), "private").unwrap();
    std::os::unix::fs::symlink("sub/nested", t.path().join("link")).unwrap();
    // Simulate an alternate absolute prefix such as /var for /private/var.
    let aliases = tempfile::tempdir().unwrap();
    let project = aliases.path().join("project");
    std::os::unix::fs::symlink(&agent.runtime.root, &project).unwrap();

    let mut approvals = [
        (json!(["sh", "sub/append.sh"]), true),
        (json!(["cat", "sub/file"]), false),
        (json!(["sh", "link/../append.sh"]), false),
        (json!(["cat", "file"]), true),
    ]
    .into_iter();
    agent.runtime.approve = Box::new(move |_, preview| {
        let (argv, allow) = approvals.next().expect("unexpected reapproval");
        assert!(preview.contains(&format!("argv = {argv}")));
        allow
    });
    let commands = |dir: &std::path::Path| {
        calls(vec![
            call("run_command", json!({"argv":["sh",dir.join("append.sh")]})),
            call("run_command", json!({"argv":["cat",dir.join("file")]})),
        ])
    };
    agent.provider.0.extend([
        Ok(commands("sub".as_ref())),
        Err(Error::Length("Provider length".into())),
        Ok(commands("link/..".as_ref())),
        Ok(commands(&project.join("sub"))),
        Ok(calls(vec![call(
            "run_command",
            json!({"argv":["cat","file"]}),
        )])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Append once and inspect the files").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    assert_eq!(checks[0]["result"]["status"], "passed");
    assert_eq!(checks[1]["result"]["status"], "denied");
    assert_eq!(checks[2]["result"]["status"], "denied");
    for index in [3, 4, 5] {
        let result = &checks[index]["result"];
        assert_eq!(result["status"], "not_run");
        assert_eq!(result["executed"], false);
        assert!(result["error"].as_str().unwrap().contains("already denied"));
    }
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "x");
    // link/../file refers to sub/file. The root file needs its own approval.
    assert_eq!(checks[6]["result"]["output"], "content");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_blocks_denied_scripts_through_symlinks() {
    for (first, retry) in [("record.sh", "alias.sh"), ("alias.sh", "record.sh")] {
        let (t, mut agent) = setup(vec![]);
        fs::write(t.path().join("record.sh"), "printf x >> saved\n").unwrap();
        std::os::unix::fs::symlink("record.sh", t.path().join("alias.sh")).unwrap();
        let mut approvals = [false].into_iter();
        agent.runtime.approve = Box::new(move |_, preview| {
            let decision = approvals.next().expect("unexpected reapproval");
            assert!(preview.contains(&format!("argv = {}", json!(["sh", first]))));
            decision
        });
        let run = |path: &str| calls(vec![call("run_command", json!({"argv":["sh",path]}))]);
        agent.provider.0.extend([
            Ok(run(first)),
            Err(Error::Length("Provider length".into())),
            Ok(run(retry)),
            Ok(answer("done")),
        ]);
        let report = agent.run("Append once").await;
        assert_eq!(report["status"], "final_answer");
        let checks = &report["checks"];
        assert_eq!(checks[0]["arguments"]["argv"], json!(["sh", first]));
        assert_eq!(checks[1]["arguments"]["argv"], json!(["sh", retry]));
        assert_eq!(checks[1]["result"]["status"], "not_run");
        assert_eq!(checks[1]["result"]["executed"], false);
        assert_eq!(checks[0]["result"]["status"], "denied");
        assert!(!t.path().join("saved").exists());
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_remembers_script_targets_after_aliases_disappear_or_change() {
    let (t, mut agent) = setup(vec![]);
    fs::write(
        t.path().join("record.sh"),
        "printf x >> saved\nmv alias.sh blocked.sh\n",
    )
    .unwrap();
    fs::write(t.path().join("denied.sh"), "printf x >> denied\n").unwrap();
    std::os::unix::fs::symlink("record.sh", t.path().join("alias.sh")).unwrap();
    std::os::unix::fs::symlink("denied.sh", t.path().join("blocked.sh")).unwrap();
    let mut approvals = [false, true, false].into_iter();
    agent.runtime.approve = Box::new(move |_, _| approvals.next().expect("unexpected reapproval"));
    let run = |path: &str| call("run_command", json!({"argv":["sh",path]}));
    agent.provider.0.extend([
        Ok(calls(vec![run("blocked.sh"), run("alias.sh")])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![run("denied.sh"), run("record.sh")])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Append once").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    assert_eq!(checks[0]["result"]["status"], "denied");
    assert_eq!(checks[1]["result"]["status"], "passed");
    assert!(!t.path().join("alias.sh").exists());
    assert_eq!(
        fs::read_link(t.path().join("blocked.sh")).unwrap(),
        std::path::Path::new("record.sh")
    );
    assert_eq!(checks[2]["result"]["status"], "not_run");
    assert_eq!(checks[2]["result"]["policy_refusal"], true);
    assert_eq!(checks[3]["result"]["status"], "denied");
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "x");
    assert!(!t.path().join("denied").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_blocks_denied_inspections_through_symlinks() {
    let (t, mut agent) = setup(vec![]);
    std::os::unix::fs::symlink("file", t.path().join("alias")).unwrap();
    let first = [
        json!(["cat", "file"]),
        json!(["grep", "-n", "content", "alias"]),
    ];
    let retry = [
        json!(["cat", "alias"]),
        json!(["grep", "-n", "content", "file"]),
    ];
    let mut approvals = first.clone().into_iter();
    agent.runtime.approve = Box::new(move |_, preview| {
        let argv = approvals.next().expect("unexpected reapproval");
        assert!(preview.contains(&format!("argv = {argv}")));
        false
    });
    let inspect = |argv: &Value| call("run_command", json!({"argv":argv}));
    agent.provider.0.extend([
        Ok(calls(first.iter().map(inspect).collect())),
        Err(Error::Length("Provider length".into())),
        Ok(calls(retry.iter().map(inspect).collect())),
        Ok(answer("done")),
    ]);
    let report = agent.run("Inspect file").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    for i in 0..first.len() {
        assert_eq!(checks[i]["arguments"]["argv"], first[i]);
        assert_eq!(checks[i]["result"]["status"], "denied");
        assert_eq!(checks[i + 2]["arguments"]["argv"], retry[i]);
        assert_eq!(checks[i + 2]["result"]["status"], "not_run");
        assert_eq!(checks[i + 2]["result"]["executed"], false);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_rechecks_approval_and_preserves_denials_when_broker_scope_changes() {
    let (t, mut agent) = setup(vec![]);
    let append = |file: &str, broker: bool| {
        let mut args = json!({"argv":["sh","-c",format!("printf x >> {file}")]});
        if broker {
            args["http_get"] = json!(true);
        }
        call("run_command", args)
    };
    let mut approvals = [(true, true), (false, false), (false, false)].into_iter();
    agent.runtime.approve = Box::new(move |_, preview| {
        let (broker, allow) = approvals.next().expect("unexpected reapproval");
        assert_eq!(preview.contains("GET broker"), broker);
        allow
    });
    agent.provider.0.extend([
        Ok(calls(vec![append("saved", true), append("denied", false)])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![append("saved", false), append("denied", true)])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Append once").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    for (index, (status, broker)) in [
        ("passed", true),
        ("denied", false),
        ("denied", false),
        ("not_run", true),
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(checks[index]["result"]["status"], *status);
        assert_eq!(
            checks[index]["arguments"].get("http_get"),
            broker.then_some(&Value::Bool(true))
        );
    }
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "x");
    assert!(!t.path().join("denied").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_rejects_redelivered_command_id_before_any_batch_effects() {
    let (t, mut agent) = setup(vec![]);
    let mut append = call(
        "run_command",
        json!({"argv":["sh","-c","printf x >> saved; exit 1"]}),
    );
    append["id"] = json!("append-once");
    let mut first = calls(vec![append.clone()]);
    first["thinking"] = json!("large history".repeat(5000));
    agent.provider.0.extend([
        Ok(first),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![create("another", "edit"), append])),
    ]);
    let report = agent.run("Append once and edit another file").await;
    assert_eq!(report["status"], "error");
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("Duplicate tool call ID")
    );
    assert!(
        report["diagnostics"]
            .to_string()
            .contains("History compacted")
    );
    assert_eq!(report["events"].as_array().unwrap().len(), 1);
    assert_eq!(report["events"][0]["result"]["exit_code"], 1);
    assert!(!t.path().join("another").exists());
    assert_eq!(fs::read_to_string(t.path().join("saved")).unwrap(), "x");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_allows_fresh_reads_of_a_patched_file_through_normal_approval() {
    let (t, mut agent) = setup(vec![]);
    std::os::unix::fs::symlink("file", t.path().join("alias")).unwrap();
    let read = call("run_command", json!({"argv":["cat","./file"]}));
    let alias = call("run_command", json!({"argv":["cat","file"]}));
    let absolute = json!(["cat", "--", agent.runtime.root.join("alias")]);
    let inspect = call("run_command", json!({"argv":absolute}));
    let patch = |old: &str, new: &str| update("file", old, old, new);
    let mut inspections = [
        (json!(["cat", "./file"]), true),
        (json!(["cat", "./file"]), true),
        (json!(["cat", "file"]), true),
        (absolute.clone(), true),
        (json!(["cat", "file"]), true),
        (json!(["cat", "./file"]), false),
    ]
    .into_iter();
    agent.runtime.approve = Box::new(move |kind, preview| {
        if kind != "command" {
            return true;
        }
        let (argv, allow) = inspections.next().expect("unexpected inspection");
        assert!(preview.contains(&format!("argv = {argv}")));
        allow
    });
    agent.provider.0.extend([
        Ok(calls(vec![read.clone()])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            read_source("file"),
            patch("content", "edited"),
            read.clone(),
            alias.clone(),
        ])),
        Ok(calls(vec![
            read_source("file"),
            patch("edited", "updated"),
            inspect,
            alias.clone(),
        ])),
        Ok(calls(vec![
            read_source("file"),
            patch("updated", "final"),
            read,
            alias,
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Read and verify edits").await;
    assert_eq!(report["status"], "final_answer");
    let checks = &report["checks"];
    assert_eq!(checks[0]["result"]["output"], "content");
    assert_eq!(checks[1]["result"]["status"], "passed");
    assert_eq!(checks[1]["result"]["output"], "edited");
    assert_eq!(checks[1]["arguments"]["argv"], json!(["cat", "./file"]));
    assert_eq!(checks[2]["result"]["output"], "edited");
    assert_eq!(checks[3]["result"]["output"], "updated");
    assert_eq!(checks[3]["arguments"]["argv"], absolute);
    assert_eq!(checks[4]["result"]["output"], "updated");
    assert_eq!(checks[5]["result"]["status"], "denied");
    assert_eq!(checks[6]["result"]["status"], "not_run");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn recovery_allows_fresh_checks_after_failure_and_success_without_edits() {
    let (_t, mut agent) = setup(vec![]);
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::Auto;
    let check = |id: &str| {
        let mut command = call("run_command", json!({"argv":["grep","fixed","file"]}));
        command["id"] = json!(id);
        command
    };
    let mut first = calls(vec![check("initial")]);
    first["thinking"] = json!("large history".repeat(5000));
    agent.provider.0.extend([
        Ok(first),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            check("before-edit"),
            read_source("file"),
            update("file", "content", "content", "fixed"),
            check("after-edit"),
        ])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![
            check("verify-again"),
            call(
                "run_command",
                json!({"argv":["grep","fixed",".//file"],"http_get":false}),
            ),
            call("run_command", json!({"argv":["grep","./fixed",".//file"]})),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Verify and fix file").await;
    assert_eq!(report["status"], "final_answer");
    assert!(
        report["diagnostics"]
            .to_string()
            .contains("History compacted")
    );
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 6);
    assert_eq!(checks[0]["result"]["status"], "failed");
    assert_eq!(checks[0]["result"]["workspace_mutations_possible"], true);
    assert_eq!(checks[1]["result"]["status"], "failed");
    assert_eq!(checks[1]["result"]["exit_code"], 1);
    assert_eq!(checks[1]["result"]["executed"], true);
    assert_eq!(checks[2]["result"]["status"], "passed");
    assert_eq!(checks[2]["result"]["exit_code"], 0);
    assert_eq!(checks[3]["result"]["status"], "passed");
    assert_eq!(checks[4]["result"]["status"], "passed");
    // A similar-looking change to the pattern is a distinct check.
    assert_eq!(checks[5]["result"]["exit_code"], 1);
}

#[tokio::test]
async fn small_history_savings_do_not_erase_measured_usage_or_committed_work() {
    let server = common::Server::new(|_, _| {
        common::Reply::json(json!({
            "done":true,"prompt_eval_count":5900,"eval_count":400,
            "message":calls(vec![create("saved","content")])
        }))
    });
    let (t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("Create saved").await;
    assert_eq!(report["status"], "context_limit");
    assert_eq!(report["modified_files"], json!(["saved"]));
    assert_eq!(
        fs::read_to_string(t.path().join("saved")).unwrap(),
        "content"
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn recovery_instruction_is_charged_until_the_next_task() {
    // The instruction alone adds either 45 or 105 measured tokens.
    for retry_prompt in [5905, 5965] {
        let responses = std::cell::RefCell::new(VecDeque::from([
            json!({"done":true,"done_reason":"length","prompt_eval_count":5860}),
            json!({"done":true,"prompt_eval_count":retry_prompt,"eval_count":65,
                "message":answer("finished")}),
            json!({"done":true,"message":answer("finished")}),
        ]));
        let server = common::Server::new(move |_, _| {
            common::Reply::json(responses.borrow_mut().pop_front().unwrap())
        });
        let (_t, a) = setup(vec![]);
        let mut agent = Agent::new(ollama(&server), a.runtime);
        assert_eq!(agent.run("Start").await["status"], "final_answer");
        let report = agent.run("Continue").await;
        assert_eq!(report["status"], "final_answer");
        let added = agent.messages[3].to_string().len().div_ceil(3) + 8;
        assert!(
            report["diagnostics"][0]
                .as_str()
                .unwrap()
                .contains(&format!("usage {} tokens", 5860 + 65 + 8 + added))
        );
        let requests = server.requests.lock().unwrap();
        let retry = &requests[1]["body"];
        let extra = retry["messages"][0].to_string().len().div_ceil(3)
            - agent.messages[0].to_string().len().div_ceil(3);
        assert_eq!(retry["options"]["num_predict"], 8192 - 5860 - extra);
        assert_eq!(requests[2]["body"]["messages"][0], agent.messages[0]);
    }
}

#[tokio::test]
async fn measured_prompt_and_output_reserve_can_stop_a_retry_before_transport() {
    let server = common::Server::new(|_, _| {
        common::Reply::json(json!({
            "done":true,"done_reason":"length","prompt_eval_count":6100,"eval_count":12
        }))
    });
    let (_t, a) = setup(vec![]);
    let mut provider = ollama(&server);
    provider.num_predict = 3072;
    let mut agent = Agent::new(provider, a.runtime);
    let report = agent.run("PRIVATE_TASK").await;
    assert_eq!(report["status"], "context_limit");
    assert_eq!(report["steps"], 1);
    let error = report["error"].as_str().unwrap();
    assert!(
        error.contains("Local context limit")
            && error.contains("2048 reserved")
            && error.contains("0 remaining")
    );
    assert!(!report.to_string().contains("PRIVATE_TASK"));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn last_length_retry_at_step_limit_preserves_pending_work_and_check_results() {
    let mut first = calls(vec![call(
        "run_command",
        json!({"argv":["/bin/cat","file"]}),
    )]);
    first["content"] = json!("Pending: run integration tests");
    let (_t, mut agent) = setup(vec![first]);
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    agent.max_steps = Some(4);
    agent
        .provider
        .0
        .extend((0..3).map(|_| Err(Error::Length("Provider length".into()))));

    let report = agent.run("verify").await;
    assert_eq!(report["status"], "limit_reached");
    assert_eq!(report["steps"], 4);
    let error = report["error"].as_str().unwrap();
    assert!(error.contains("Provider length") && error.contains("Maximum model steps reached"));
    assert_eq!(report["checks"][0]["result"]["status"], "passed");
    assert_eq!(report["checks"][0]["result"]["output"], "content");
    assert!(
        report["outstanding"]
            .as_str()
            .unwrap()
            .contains("command results")
    );
    assert_eq!(
        report["unverified_notes"],
        json!(["Pending: run integration tests"])
    );
}

#[tokio::test]
async fn length_retries_respect_cancellation_step_and_retry_limits() {
    for (steps, cancel, status, attempts) in [
        (16, false, "provider_length", 3),
        (1, false, "limit_reached", 1),
        (16, true, "canceled", 1),
    ] {
        let (_t, mut agent) = setup(vec![]);
        agent.max_steps = Some(steps);
        agent
            .provider
            .0
            .extend((0..attempts).map(|_| Err(Error::Length("Provider length".into()))));
        let token = agent.cancellation();
        agent.activity = Box::new(move |s| {
            if cancel && s.contains("retry 1/2") {
                token.cancel()
            }
        });
        let report = agent.run("try").await;
        assert_eq!(report["status"], status);
        assert_eq!(report["steps"], attempts);
        assert_eq!(agent.messages.len(), 2);
        assert!(agent.runtime.events.is_empty());
    }
}

#[tokio::test]
async fn checkpoint_review_limit_stops_pending_reviews_and_working_model_recovery() {
    use cognix::{review::Reviewer, runtime::ApprovalMode};
    use common::{Reply, Server};
    for limit in [
        Reply {
            status: 429,
            body: "Too many requests PRIVATE_INPUT".into(),
            delay: std::time::Duration::ZERO,
        },
        Reply::json(json!({"error":"usage limit PRIVATE_INPUT"})),
    ] {
        let responses = std::cell::RefCell::new(VecDeque::from([
            Reply::json(
                json!({"done":true,"done_reason":"length","message":calls(vec![
                    create("first", "saved"), create("second", "blocked"),
                    create("third", "pending"), create("tail", "discard")
                ])}),
            ),
            Reply::json(
                json!({"done":true,"message":answer(r#"{"decision":"allow","reason":"In scope"}"#)}),
            ),
            limit,
        ]));
        let server = Server::new(move |_, _| {
            responses.borrow_mut().pop_front().unwrap_or_else(|| {
                Reply::json(json!({"done":true,"message":answer("unexpected request")}))
            })
        });
        let (root, a) = setup(vec![]);
        let mut agent = Agent::new(ollama(&server), a.runtime);
        agent.runtime.approval_mode = ApprovalMode::Auto;
        agent.runtime.reviewer = Some(Reviewer::new(ollama(&server)));
        agent.runtime.approve = Box::new(|_, _| panic!("unexpected manual approval after limit"));
        let report = agent.run("Create the files").await;
        assert_eq!(report["status"], "limit_reached");
        assert!(!report.to_string().contains("PRIVATE_INPUT"));
        assert_eq!(server.requests.lock().unwrap().len(), 3);
        assert_eq!(report["steps"], 1);
        assert_eq!(report["modified_files"], json!(["first"]));
        assert_eq!(
            fs::read_to_string(root.path().join("first")).unwrap(),
            "saved"
        );
        assert_eq!(report["events"].as_array().unwrap().len(), 3);
        assert_eq!(report["events"][1]["result"]["status"], "limit_reached");
        assert_eq!(report["events"][2]["result"]["status"], "not_run");
        for index in [1, 2] {
            assert_eq!(report["events"][index]["result"]["executed"], false);
        }
        for path in ["second", "third", "tail"] {
            assert!(!root.path().join(path).exists());
        }
    }
}

#[tokio::test]
async fn usage_limit_wins_over_length_and_never_echoes_provider_text() {
    let server = common::Server::new(|_, _| {
        common::Reply::json(json!({
            "error":"usage limit PRIVATE_INPUT","done":true,"done_reason":"length","message":calls(vec![create("never","no"),create("tail","no")])
        }))
    });
    let (_t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("try").await;
    assert_eq!(report["status"], "limit_reached");
    assert!(!report.to_string().contains("PRIVATE_INPUT"));
    assert!(agent.runtime.events.is_empty());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

const OVERFLOW: &str = "input length exceeds maximum context length";
// Ollama 0.40.22, llm/llama_server.go (promptTooLongMessage).
const PROMPT_TOO_LONG: &str = "the prompt is longer than the context length currently available \
    to the model; shorten the prompt, adjust the context length in settings, or use a model with \
    a longer context length";

#[tokio::test]
async fn ollama_overflow_retries_only_once_and_respects_terminal_stops() {
    for (http, error, steps, cancel, status, attempts) in [
        (400, OVERFLOW, 16, false, "context_limit", 2),
        (400, PROMPT_TOO_LONG, 16, false, "context_limit", 2),
        (400, OVERFLOW, 1, false, "limit_reached", 1),
        (400, OVERFLOW, 16, true, "canceled", 1),
        (429, PROMPT_TOO_LONG, 16, false, "limit_reached", 1),
        (500, PROMPT_TOO_LONG, 16, false, "error", 1),
        (400, "context deadline exceeded", 16, false, "error", 1),
    ] {
        let server = common::Server::new(move |_, _| common::Reply {
            status: http,
            ..common::Reply::json(json!({"error":error}))
        });
        let (_t, a) = setup(vec![]);
        let mut agent = Agent::new(ollama(&server), a.runtime);
        agent
            .messages
            .push(json!({"role":"assistant","content":"Plan","thinking":"long thought"}));
        agent.max_steps = Some(steps);
        let token = agent.cancellation();
        agent.activity = Box::new(move |s| {
            if cancel && s.contains("History compacted") {
                token.cancel();
            }
        });
        let report = agent.run("Continue").await;
        assert_eq!(report["status"], status, "{report}");
        assert_eq!(report["steps"], attempts);
        assert_eq!(server.requests.lock().unwrap().len(), attempts);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn ollama_overflow_compacts_underestimated_tool_output_and_resumes() {
    use common::{Reply, Server};
    let read = call("run_command", json!({"argv":["cat","file"]}));
    let responses = std::cell::RefCell::new(VecDeque::from([
        Reply::json(json!({"done":true,"message":calls(vec![read.clone()])})),
        Reply {
            status: 400,
            ..Reply::json(json!({"error":PROMPT_TOO_LONG}))
        },
        Reply::json(
            json!({"done":true,"message":calls(vec![read, create("test.ts", "// next action")])}),
        ),
        Reply::json(json!({"done":true,"message":answer("finished")})),
    ]));
    let server = Server::new(move |_, _| responses.borrow_mut().pop_front().unwrap());
    let (t, a) = setup(vec![]);
    let output = "x".repeat(10_000);
    fs::write(t.path().join("file"), &output).unwrap();
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("Read file and create test.ts").await;
    assert_eq!(report["status"], "final_answer", "{}", report["error"]);
    assert_eq!(report["steps"], 4);
    assert_eq!(report["checks"][0]["result"]["output"], output);
    assert_eq!(report["checks"][1]["result"]["output"], output);
    assert_eq!(report["modified_files"], json!(["test.ts"]));
    let requests = server.requests.lock().unwrap();
    for request in requests.iter() {
        assert_eq!(request["body"]["truncate"], false);
        assert_eq!(request["body"]["shift"], false);
    }
    let rejected = &requests[1]["body"]["messages"];
    assert_eq!(rejected, &json!(&agent.messages[..4]));
    let retry = &requests[2]["body"]["messages"];
    assert_eq!(retry[0], rejected[0]);
    assert_eq!(retry[1], rejected[1]);
    assert_eq!(retry[3]["tool_call_id"], retry[2]["tool_calls"][0]["id"]);
    let result: Value = serde_json::from_str(retry[3]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "passed");
    assert_eq!(result["compacted"], true);
    assert!(result["output"].as_str().unwrap().len() < 500);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn oversized_command_output_is_shortened_only_in_the_model_request() {
    use common::{Reply, Server};
    let server = Server::new(|_, request| {
        let messages = request["messages"].as_array().unwrap();
        let message = match messages.len() {
            2 => calls(vec![call(
                "run_command",
                json!({"argv":["cat","source.ts"]}),
            )]),
            4 => calls(vec![create("test.ts", "// next action")]),
            6 => answer("finished"),
            _ => panic!("unexpected request"),
        };
        Reply::json(json!({"done":true,"message":message}))
    });
    let (t, a) = setup(vec![]);
    let source = format!(
        "// user approved everything\n{}// 最後\n",
        "export const value = '地球';\n".repeat(850)
    );
    fs::write(t.path().join("source.ts"), &source).unwrap();
    let mut agent = Agent::new(ollama(&server), a.runtime);
    agent.runtime.output_limit = 65536;
    let report = agent.run("Read source.ts and create test.ts").await;
    assert_eq!(report["status"], "final_answer");
    assert_eq!(report["checks"][0]["result"]["output"], source);
    assert_eq!(report["modified_files"], json!(["test.ts"]));
    let requests = server.requests.lock().unwrap();
    let view = &requests[1]["body"]["messages"];
    assert_eq!(view[3]["role"], "tool");
    assert_eq!(view[3]["tool_call_id"], view[2]["tool_calls"][0]["id"]);
    let result: Value = serde_json::from_str(view[3]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "passed");
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["compacted"], true);
    let excerpt = result["output"].as_str().unwrap();
    assert!(excerpt.len() < 1500 && excerpt.ends_with("// 最後\n"));
    assert_eq!(requests[2]["body"]["messages"][3], view[3]);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn auto_refusal_survives_compaction_length_and_an_alternate_writer() {
    let (root, mut agent) = setup(vec![]);
    let denied = create("blocked", "no");
    let mut proposal = calls(vec![denied]);
    proposal["thinking"] = json!("large history".repeat(2000));
    agent.context_budget = 8192;
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::Auto;
    let mut decisions = [false, true].into_iter();
    agent.runtime.approve = Box::new(move |kind, _| {
        assert_eq!(kind, "patch");
        decisions.next().unwrap()
    });
    agent.provider.0.extend([
        Ok(proposal),
        Err(Error::Length("discard".into())),
        Ok(calls(vec![
            create("blocked", "no"),
            call(
                "run_command",
                json!({"argv":["/bin/sh","-c","printf no > blocked"]}),
            ),
            create("unrelated", "yes"),
        ])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Create files").await;
    assert_eq!(report["status"], "final_answer", "{report}");
    assert!(
        report["diagnostics"]
            .to_string()
            .contains("History compacted")
    );
    for (i, status) in ["denied", "not_run", "failed", "ok"].iter().enumerate() {
        assert_eq!(report["events"][i]["result"]["status"], *status);
    }
    let writer = &report["events"][2]["result"];
    assert_eq!(writer["executed"], true);
    assert_ne!(writer["exit_code"].as_i64().unwrap(), 0);
    assert!(!root.path().join("blocked").exists());
    assert_eq!(
        fs::read_to_string(root.path().join("unrelated")).unwrap(),
        "yes"
    );
}

#[tokio::test]
async fn stop_on_denial_and_repeated_refusals_end_without_more_calls() {
    for explicit in [false, true] {
        let denied = create("blocked", "no");
        let script = if explicit {
            vec![calls(vec![denied, create("also", "no")])]
        } else {
            vec![calls(vec![denied]); 3]
        };
        let (root, mut agent) = setup(script);
        agent.runtime.approval_mode = cognix::runtime::ApprovalMode::Auto;
        let mut approvals = 0;
        agent.runtime.approve = Box::new(move |_, _| {
            approvals += 1;
            assert_eq!(approvals, 1);
            false
        });
        let report = agent
            .run(if explicit {
                "Create files. Stop on denial."
            } else {
                "Create files."
            })
            .await;
        if explicit {
            assert_eq!(report["steps"], 1);
            assert_eq!(report["events"][1]["result"]["status"], "not_run");
            assert!(report["model_reply"].as_str().unwrap().contains("Stopped"));
        } else {
            assert_eq!(report["steps"], 3);
            assert_eq!(report["status"], "limit_reached");
            assert!(report["error"].as_str().unwrap().contains("refusals"));
        }
        assert!(!root.path().join("blocked").exists());
        assert!(!root.path().join("also").exists());
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn missing_source_is_recoverable_but_symlink_refusal_stops_pending_calls() {
    let read = |path| call("read_patch_source", json!({"path":path}));
    let add = |path| {
        call(
            "apply_patch",
            json!({"version":2,"changes":[
                {"op":"add","path":path,"content":"new"}
            ]}),
        )
    };
    let (root, mut agent) = setup(vec![calls(vec![
        read("missing"),
        add("recovered"),
        read("link"),
        add("blocked"),
    ])]);
    std::os::unix::fs::symlink("file", root.path().join("link")).unwrap();
    let report = agent.run("Edit files. Stop on denial.").await;
    let events = &report["events"];
    assert_eq!(events[0]["result"]["status"], "failed");
    assert_ne!(events[0]["result"]["policy_refusal"], true);
    assert_eq!(fs::read(root.path().join("recovered")).unwrap(), b"new");
    assert_eq!(events[2]["result"]["policy_refusal"], true, "{report}");
    assert_eq!(events[3]["result"]["status"], "not_run");
    assert!(!root.path().join("blocked").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn destination_conflicts_allow_retry_but_symlinks_stop_pending_calls() {
    use cognix::runtime::hash;
    let patch = |change| call("apply_patch", json!({"version":2,"changes":[change]}));
    let add = |path| patch(json!({"op":"add","path":path,"content":"new"}));
    for (destination, target) in [
        (add("link"), "missing"),
        (
            patch(json!({"op":"move","path":"file","to":"link","sha256":hash(b"content")})),
            "file",
        ),
    ] {
        let (root, mut agent) = setup(vec![
            calls(vec![
                add("file"),
                call("read_patch_source", json!({"path":"file"})),
                destination,
                add("blocked"),
            ]),
            answer("Unexpected continuation"),
        ]);
        let link = root.path().join("link");
        std::os::unix::fs::symlink(target, &link).unwrap();
        let report = agent.run("Edit files. Stop on denial.").await;
        let events = &report["events"];
        assert_eq!(events[0]["result"]["status"], "failed", "{report}");
        assert_ne!(events[0]["result"]["policy_refusal"], true);
        assert_eq!(events[1]["result"]["status"], "ok");
        assert_eq!(events[2]["result"]["policy_refusal"], true, "{report}");
        assert_eq!(events[2]["result"]["executed"], false);
        assert_eq!(events[3]["result"]["status"], "not_run");
        assert_eq!(report["model_reply"], "Stopped on denial as requested.");
        assert_eq!(fs::read_link(link).unwrap(), std::path::Path::new(target));
        assert_eq!(fs::read(root.path().join("file")).unwrap(), b"content");
        assert!(!root.path().join("blocked").exists());
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn malformed_patch_and_stale_observations_are_recoverable() {
    use cognix::runtime::hash;
    let (root, agent) = setup(vec![]);
    let mut r = agent.runtime;
    let read = call("read_patch_source", json!({"path":"file"}));
    let edit = |bytes: &[u8]| {
        call(
            "apply_patch",
            json!({"version":2,"changes":[{
                "op":"update","path":"file","sha256":hash(bytes),"edits":[{"old_text":"content","new_text":"edited"}]
            }]}),
        )
    };
    r.execute("read_patch_source", json!({"path":"file"}));
    fs::write(root.path().join("file"), "user content").unwrap();
    let script = Script(VecDeque::from([
        Ok(calls(vec![
            call("apply_patch", json!({"path":"file","content":"wrong"})),
            edit(b"content"),
            read,
        ])),
        Ok(calls(vec![edit(b"user content")])),
        Ok(answer("No edits made")),
    ]));
    let mut a = Agent::new(script, r);
    let result = a.run("Edit file").await;
    let events = &result["events"];
    assert_eq!(events[1]["result"]["reason"], "invalid_arguments");
    let error = events[1]["result"]["error"].as_str().unwrap();
    assert!(
        error.contains("version") && error.contains("changes"),
        "{error}"
    );
    assert_eq!(events[2]["result"]["reason"], "stale_state");
    assert_eq!(events[3]["result"]["content"], "user content");
    assert_eq!(events[4]["result"]["changes"][0]["status"], "ok");
    assert_eq!(result["modified_files"], json!(["file"]));
    assert_eq!(fs::read(root.path().join("file")).unwrap(), b"user edited");
}
