mod common;
use cognix::{
    Cancellation, Error,
    agent::Agent,
    provider::{Generation, Ollama, Provider},
    runtime::Runtime,
};
use common::{Reply, Server, ready};
use serde_json::json;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};
fn provider(url: &str) -> Ollama {
    Ollama::new("deepseek-local:test", url, Duration::from_secs(2), 16384).unwrap()
}
#[tokio::test]
async fn readiness_and_native_roundtrip() {
    let server = Server::new(|p, b| {
        if p == "/api/chat" && b["messages"][0]["content"] == "inspect" {
            Reply::json(
                json!({"done":true,"message":{"role":"assistant","content":"","thinking":"thought","tool_calls":[{"id":"native","function":{"name":"run_command","arguments":{"argv":["cat","file"]}}}]}}),
            )
        } else {
            ready(p, b)
        }
    });
    let mut p = provider(&server.url);
    p.num_predict = 12000;
    let c = Cancellation::default();
    p.validate(&c).await.unwrap();
    assert_eq!(p.version, "fixture-1");
    let tools = cognix::schema::tools();
    let mut history = vec![json!({"role":"user","content":"inspect"})];
    let message = p.chat(&history, &tools, &c).await.unwrap();
    assert_eq!(message["tool_calls"][0]["id"], "native");
    assert_eq!(message["thinking"], "thought");
    // A tool result can leave less room than the cap without requiring compaction.
    history.push(message);
    history.push(json!({"role":"tool","tool_call_id":"native","content":"x".repeat(9000)}));
    p.chat(&history, &tools, &c).await.unwrap();
    let requests = server.requests.lock().unwrap();
    let follow_up = &requests.last().unwrap()["body"];
    assert_eq!(follow_up["messages"], json!(history));
    assert!(follow_up["options"]["num_predict"].as_u64().unwrap() < 12000);
    let body = &requests[requests.len() - 2]["body"];
    assert_eq!(body["model"], "deepseek-local:test");
    assert_eq!(
        body["options"],
        json!({"num_ctx": 16384, "num_predict": 12000})
    );
    assert_eq!(body["truncate"], false);
    assert_eq!(body["shift"], false);
    assert_eq!(body["stream"], true);
    let names: Vec<_> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "web_search",
            "apply_patch",
            "run_command",
            "wait_command",
            "stop_command",
        ]
    );
    assert_eq!(
        body["tools"][0]["function"]["parameters"],
        json!({"type":"object","properties":{"query":{"type":"string","minLength":1,"maxLength":256},"provider":{"type":"string","enum":["exa","brave","both"]}},
               "required":["query"],"additionalProperties":false})
    );
    let command = &body["tools"][2]["function"]["parameters"];
    assert_eq!(command["required"], json!(["argv"]));
    assert_eq!(
        command["properties"]["sandbox_permissions"]["enum"],
        json!(["use_default", "require_escalated"])
    );
    assert_eq!(command["properties"]["justification"]["type"], "string");
}

#[tokio::test]
async fn default_prediction_uses_the_entire_remaining_context() {
    let server = Server::new(ready);
    let mut p = Ollama::new("fixture", &server.url, Duration::from_secs(2), 32768).unwrap();
    // 128 template tokens + 1 for [] + 8 framing + 3,363 for the ASCII message.
    let message = json!({"role":"user","content":"x".repeat(10061)});
    p.chat(&[message], &json!([]), &Cancellation::default())
        .await
        .unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0]["body"]["options"]["num_predict"], 32768 - 3500);
}

#[tokio::test]
async fn length_requires_a_validated_patch_and_a_separate_call_boundary() {
    let patch = json!({"id":"unit","function":{"name":"apply_patch","arguments":{
        "version":2,"changes":[{"op":"add","path":"sample","content":"saved"}]
    }}});
    let mut broken = patch.clone();
    broken["id"] = json!("tail");
    broken["function"]["arguments"]["changes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"op":"add","path":"missing-content"}));
    let command = json!({"function":{"name":"run_command","arguments":{"argv":["ls"]}}});
    let mut unnumbered = patch.clone();
    unnumbered.as_object_mut().unwrap().remove("id");
    for (calls, keep) in [
        (json!([patch]), false),
        (json!([broken, patch]), false),
        (json!([patch, patch]), false),
        (json!([command, broken]), false),
        (json!(vec![unnumbered; 9]), false),
        (json!([patch, broken]), true),
    ] {
        let server = Server::new(move |_, _| {
            let mut body = String::new();
            for call in calls.as_array().unwrap() {
                body.push_str(&format!("{}\n", json!({"done":false,"message":{
                    "role":"assistant","content":"discard","thinking":"discard","tool_calls":[call]
                }})));
            }
            body.push_str(r#"{"done":true,"done_reason":"length","prompt_eval_count":4000,"eval_count":4096}"#);
            Reply {
                status: 200,
                body,
                delay: Duration::ZERO,
            }
        });
        let mut client = provider(&server.url);
        let Generation::Length { checkpoint, .. } = client
            .chat_step(
                &[],
                &cognix::schema::tools(),
                4096,
                &Default::default(),
                &Cancellation::default(),
            )
            .await
            .unwrap()
        else {
            panic!("expected a length stop");
        };
        assert_eq!(
            checkpoint,
            keep.then(|| json!({"role":"assistant","content":"","tool_calls":[patch]}))
        );
        assert_eq!(client.last_usage().prompt, Some(4000));
        assert_eq!(client.last_usage().generated, Some(4096));
    }
}

#[test]
fn web_search_rejects_invalid_arguments() {
    use cognix::schema::validate;
    assert!(validate("web_search", &json!({"query":"Rust docs & examples"})).is_ok());
    for args in [
        json!({}),
        json!({"query":9}),
        json!({"query":"docs","provider":"unknown"}),
        json!({"query":"docs","provider":null}),
        json!({"query":"  "}),
        json!({"query":"docs\nnew line"}),
        json!({"query":"é".repeat(257)}),
        json!({"query":"Rust docs","url":"https://example.test"}),
    ] {
        assert!(validate("web_search", &args).is_err(), "{args}");
    }
}
#[tokio::test]
async fn unsupported_cloud_missing_and_behavior_failures() {
    for case in [
        "missing",
        "cloud",
        "caps",
        "bad_probe",
        "context",
        "metadata",
    ] {
        let server = Server::new(move |p, b| {
            if p == "/api/show" {
                return match case {
                    "missing" => Reply {
                        status: 404,
                        body:
                            json!({"error":"model missing; install a local tag using ollama pull"})
                                .to_string(),
                        delay: Duration::ZERO,
                    },
                    "cloud" => Reply::json(json!({"remote_host":"https://remote.example"})),
                    "caps" => Reply::json(json!({"capabilities":["completion"]})),
                    "context" => Reply::json(
                        json!({"capabilities":["tools","completion"],"model_info":{"test.context_length":4096}}),
                    ),
                    "metadata" => {
                        Reply::json(json!({"capabilities":["tools","completion"],"model_info":[]}))
                    }
                    _ => ready(p, b),
                };
            }
            if p == "/api/chat" && case == "bad_probe" {
                return Reply::json(
                    json!({"done":true,"message":{"role":"assistant","content":"I cannot call tools"}}),
                );
            }
            ready(p, b)
        });
        let e = provider(&server.url)
            .validate(&Cancellation::default())
            .await
            .unwrap_err();
        if case == "context" {
            assert!(matches!(e, Error::Context(_)));
        } else {
            assert!(matches!(e, Error::Provider(_)));
        }
    }
}
#[tokio::test]
async fn malformed_oversized_and_generation_errors_are_terminal() {
    for body in [
        "invalid".into(),
        "[]".into(),
        "x".repeat(1024 * 1024 + 1),
        json!({"done":true,"done_reason":"length"}).to_string(),
        json!({"done":true,"message":{"role":"tool"}}).to_string(),
        json!({"error":"context overflow"}).to_string(),
    ] {
        let server = Server::new(move |_, _| Reply {
            status: 200,
            body: body.clone(),
            delay: Duration::ZERO,
        });
        assert!(
            provider(&server.url)
                .chat(&[], &json!([]), &Cancellation::default())
                .await
                .is_err()
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}
#[tokio::test]
async fn cancel_timeout_and_missing_server() {
    let server = Server::new(|p, b| {
        let mut r = ready(p, b);
        r.delay = Duration::from_millis(300);
        r
    });
    let cancel = Cancellation::default();
    let c = cancel.clone();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        c.cancel();
    });
    let start = Instant::now();
    assert!(matches!(
        provider(&server.url)
            .request("/api/version", None, &cancel)
            .await,
        Err(Error::Canceled)
    ));
    assert!(start.elapsed() < Duration::from_millis(250));
    worker.join().unwrap();
    let p = Ollama::new("model", &server.url, Duration::from_millis(50), 16384).unwrap();
    assert!(
        p.request("/api/version", None, &Cancellation::default())
            .await
            .is_err()
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    assert!(
        provider(&url)
            .validate(&Cancellation::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("ollama serve")
    );
}
#[test]
fn only_local_origins_and_tags() {
    for url in [
        "https://127.0.0.1",
        "http://example.com",
        "http://localhost/path",
        "http://user@localhost",
        "http://localhost?x=1",
        "http://localhost#x",
        "ftp://localhost",
    ] {
        assert!(
            Ollama::new("model", url, Duration::from_secs(1), 16384).is_err(),
            "{url}"
        );
    }
    for tag in ["", " ", "bad tag", "model:cloud", "MODEL:CLOUD"] {
        assert!(Ollama::new(tag, "http://localhost:11434", Duration::from_secs(1), 16384).is_err());
    }
    assert!(
        Ollama::new(
            "deepseek:local",
            "http://[::1]:11434",
            Duration::from_secs(1),
            16384
        )
        .is_ok()
    );
}

#[tokio::test]
async fn tool_calls_propagate_cancellation_limits_and_client_errors() {
    let server = Server::new(|_, _| {
        Reply::json(json!({"error":"usage limit","done":true,
            "message":{"role":"assistant","tool_calls":[{"function":{}}]}}))
    });
    let mut client = provider(&server.url);
    let canceled = Cancellation::default();
    canceled.cancel();
    assert!(matches!(
        client.chat(&[], &cognix::schema::tools(), &canceled).await,
        Err(Error::Canceled)
    ));
    assert!(matches!(
        client
            .chat(&[], &cognix::schema::tools(), &Cancellation::default())
            .await,
        Err(Error::Limit(_))
    ));
    assert_eq!(server.requests.lock().unwrap().len(), 1);

    let failed = Server::new(|_, _| Reply {
        status: 408,
        body: json!({"error":"request timeout"}).to_string(),
        delay: Duration::ZERO,
    });
    assert!(matches!(
        provider(&failed.url)
            .chat(&[], &cognix::schema::tools(), &Cancellation::default())
            .await,
        Err(Error::Provider(_))
    ));
    assert_eq!(failed.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn patch_rejects_duplicate_wire_fields_before_value_normalization() {
    let server = Server::new(|_, _| {
        Reply {
        status:200,delay:Duration::ZERO,
        body:r#"{"done":true,"message":{"role":"assistant","tool_calls":[{"function":{"name":"apply_patch","arguments":{"version":2,"changes":[{"op":"add","path":"other","p\u0061th":"src/probe.txt","content":"ok"}]}}}]}}"#.into()
    }
    });
    let error = provider(&server.url)
        .chat(&[], &cognix::schema::tools(), &Cancellation::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Ambiguous JSON fields"));
}

const HEADERS: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n";
const PARTIAL: &str = r#"{"done":false,"message":{"role":"assistant","content":"discard","tool_calls":[{"function":{"name":"apply_patch","arguments":{"version":2,"changes":[{"op":"add","path":"never","content":"discard"}]}}}]}}"#;

fn scripted(mut handler: impl FnMut(&mut TcpStream, usize) + Send + 'static) -> Server {
    let mut attempt = 0;
    Server::script(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |stream, _, _| {
            attempt += 1;
            handler(stream, attempt);
        },
    )
}

// Retain the chat socket so the script can resume a silent stream while
// handling a version check on a separate connection.
fn with_version_checks(
    mut chat: impl FnMut(&mut TcpStream, usize) + Send + 'static,
    mut check: impl FnMut(&mut TcpStream, &mut TcpStream, usize) + Send + 'static,
) -> Server {
    let mut attempt = 0;
    let mut active = None;
    Server::script(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |stream, path, body| match path {
            "/api/chat" => {
                attempt += 1;
                active = Some(stream.try_clone().unwrap());
                chat(stream, attempt);
            }
            "/api/version" => {
                assert!(body.is_null());
                check(stream, active.as_mut().unwrap(), attempt);
            }
            _ => panic!("unexpected request to {path}"),
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn version_checks_keep_a_silent_tool_call_alive_without_spending_steps() {
    let timeout = Duration::from_millis(240);
    let mut silence = None;
    let server = with_version_checks(
        |stream, attempt| {
            if attempt == 1 {
                writeln!(
                    stream,
                    "{HEADERS}{}",
                    json!({"done":false,"message":{"role":"assistant","thinking":"plan"}})
                )
                .unwrap();
                writeln!(
                    stream,
                    "{}",
                    json!({"done":false,"message":{"role":"assistant","content":"writing"}})
                )
                .unwrap();
            } else {
                writeln!(
                    stream,
                    "{HEADERS}{}",
                    json!({"done":true,"message":{"role":"assistant","content":"finished"}})
                )
                .unwrap();
            }
        },
        move |probe, chat, attempt| {
            assert_eq!(attempt, 1);
            if silence.get_or_insert_with(Instant::now).elapsed() < 3 * timeout {
                writeln!(probe, "{HEADERS}{}", json!({"version":"fixture-1"})).unwrap();
                return;
            }
            // Finishing chat must interrupt even an unanswered check.
            let call = json!({"function":{"name":"apply_patch","arguments":{
                "version":2,"changes":[{"op":"add","path":"result","content":"saved"}]
            }}});
            writeln!(
                chat,
                "{}",
                json!({"done":true,"message":{"role":"assistant","tool_calls":[call]},
                "prompt_eval_count":900,"eval_count":45})
            )
            .unwrap();
            assert_eq!(probe.read(&mut [0]).unwrap(), 0);
        },
    );
    let mut client = Ollama::new("fixture", &server.url, timeout, 16384).unwrap();
    client.num_predict = 1024;
    let root = tempfile::tempdir().unwrap();
    let runtime =
        Runtime::new(root.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    let mut agent = Agent::new(client, runtime);
    agent.max_steps = Some(2);
    let report = agent.run("create result").await;
    assert_eq!(report["model_reply"], "finished");
    assert_eq!(report["steps"], 2);
    assert_eq!(
        std::fs::read_to_string(root.path().join("result")).unwrap(),
        "saved"
    );
    assert_eq!(agent.messages[2]["thinking"], "plan");
    assert_eq!(agent.messages[2]["content"], "writing");
    assert!(
        report["diagnostics"]
            .to_string()
            .contains("prompt 900, generated 45")
    );
    assert!(!report.to_string().contains("/api/version"));
    let requests = server.requests.lock().unwrap();
    let chats: Vec<_> = requests
        .iter()
        .filter(|r| r["path"] == "/api/chat")
        .collect();
    assert_eq!(chats.len(), 2);
    assert!(
        chats
            .iter()
            .all(|r| r["body"]["options"]["num_predict"] == 1024)
    );
    assert!(requests.len() > chats.len() + 1);
}

#[tokio::test]
async fn working_stream_renews_idle_timeout_on_bytes_and_assembles_native_calls() {
    let server = scripted(|stream, attempt| {
        write!(stream, "{HEADERS}").unwrap();
        if attempt > 1 {
            writeln!(
                stream,
                "{}",
                json!({"done":true,"message":{"role":"assistant","content":"finished"}})
            )
            .unwrap();
            return;
        }
        // No complete record for longer than the idle timeout. Even the UTF-8
        // sequence can straddle reads.
        let first =
            r#"{"done":false,"message":{"role":"assistant","thinking":"th","content":"海"}}"#;
        let split = first.find('海').unwrap() + 1;
        for bytes in first.as_bytes()[..split].chunks(12) {
            stream.write_all(bytes).unwrap();
            std::thread::sleep(Duration::from_millis(65));
        }
        stream.write_all(&first.as_bytes()[split..]).unwrap();
        writeln!(stream).unwrap();
        for _ in 0..6 {
            writeln!(
                stream,
                "{}",
                json!({"done":false,"message":{"role":"assistant","content":"!"}})
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(65));
        }
        for id in ["first", "second"] {
            let part = json!({"done":false,"message":{"role":"assistant","thinking":"a",
            "tool_calls":[{"id":id,"function":{"name":"apply_patch","arguments":{
                "version":2,"changes":[{"op":"add","path":id,"content":id}]
            }}}]}});
            writeln!(stream, "{part}").unwrap();
        }
        writeln!(
            stream,
            "{}",
            json!({"done":true,"done_reason":"stop",
            "message":{"role":"assistant","content":"."},"prompt_eval_count":900,"eval_count":45})
        )
        .unwrap();
    });
    let mut client =
        Ollama::new("fixture", &server.url, Duration::from_millis(300), 16384).unwrap();
    client.num_predict = 1024;
    let root = tempfile::tempdir().unwrap();
    let runtime =
        Runtime::new(root.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    let mut agent = Agent::new(client, runtime);
    let report = agent.run("create two files").await;
    assert_eq!(report["model_reply"], "finished");
    assert_eq!(report["modified_files"], json!(["first", "second"]));
    assert!(
        report["diagnostics"]
            .to_string()
            .contains("prompt 900, generated 45")
    );
    let message = &agent.messages[2];
    assert_eq!(message["content"], "海!!!!!!.");
    assert_eq!(message["thinking"], "thaa");
    assert_eq!(message["tool_calls"][0]["id"], "first");
    assert_eq!(message["tool_calls"][1]["id"], "second");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["path"], "/api/chat");
    assert_eq!(requests[0]["body"]["stream"], true);
    assert_eq!(requests[0]["body"]["options"]["num_predict"], 1024);
}

// Let the HTTP driver close the socket while Server::drop joins its reader.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn idle_before_and_after_stream_data_retries_until_the_step_cap() {
    let timeout = Duration::from_millis(150);
    let mut first_check = None;
    let server = with_version_checks(
        |stream, attempt| {
            if attempt >= 2 {
                write!(stream, "{HEADERS}").unwrap();
            }
            if attempt == 2 {
                writeln!(stream, "{PARTIAL}").unwrap();
            }
        },
        move |probe, chat, attempt| {
            match attempt {
                // Keep the first request alive before headers, then stop answering.
                1 if first_check.is_none() => {
                    first_check = Some(Instant::now());
                    writeln!(probe, "{HEADERS}{}", json!({"version":"fixture-1"})).unwrap();
                }
                1 => {
                    assert_eq!(probe.read(&mut [0]).unwrap(), 0);
                    assert_eq!(chat.read(&mut [0]).unwrap(), 0);
                    assert!(first_check.unwrap().elapsed() >= timeout);
                }
                2 => writeln!(
                    probe,
                    "HTTP/1.1 503 Unavailable\r\nConnection: close\r\n\r\n{}",
                    json!({"version":"fixture-1"})
                )
                .unwrap(),
                _ => writeln!(probe, "{HEADERS}{}", json!({"version":""})).unwrap(),
            }
        },
    );
    let client = Ollama::new("fixture", &server.url, timeout, 16384).unwrap();
    let root = tempfile::tempdir().unwrap();
    let runtime =
        Runtime::new(root.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    let start = Instant::now();
    let mut agent = Agent::new(client, runtime);
    agent.max_steps = Some(3);
    let report = tokio::time::timeout(Duration::from_secs(4), agent.run("try"))
        .await
        .unwrap();
    // Three idle windows and at least the two delays before the retries.
    assert!(start.elapsed() >= 3 * timeout + Duration::from_millis(540));
    assert_eq!(report["status"], "limit_reached");
    assert!(report["error"].as_str().unwrap().contains("timed out"));
    assert_eq!(report["steps"], 3);
    assert_eq!(report["events"], json!([]));
    assert!(!root.path().join("never").exists());
    let requests = server.requests.lock().unwrap();
    let chats: Vec<_> = requests
        .iter()
        .filter(|r| r["path"] == "/api/chat")
        .collect();
    assert_eq!(chats.len(), 3);
    assert!(chats.iter().all(|r| *r == chats[0]));
    assert!(requests.len() >= 6);
}

#[tokio::test]
async fn dropped_streams_restart_cleanly_within_the_task_step_cap() {
    for cap in [2, 3] {
        let server = scripted(|stream, attempt| match attempt {
            1 => write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 999\r\n\r\n{PARTIAL}\n{{"
            )
            .unwrap(),
            2 => writeln!(stream, "{HEADERS}{PARTIAL}").unwrap(),
            _ => writeln!(
                stream,
                "{HEADERS}{}",
                json!({"done":true,"message":{"role":"assistant","content":"finished"}})
            )
            .unwrap(),
        });
        let root = tempfile::tempdir().unwrap();
        let runtime =
            Runtime::new(root.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
        let mut agent = Agent::new(provider(&server.url), runtime);
        agent.max_steps = Some(cap);
        let report = agent.run("try").await;
        if cap == 2 {
            assert_eq!(report["status"], "limit_reached");
        } else {
            assert_eq!(report["status"], "final_answer");
            assert_eq!(report["model_reply"], "finished");
        }
        assert_eq!(report["steps"], cap);
        assert_eq!(report["events"], json!([]));
        assert!(!root.path().join("never").exists());
        assert_eq!(server.requests.lock().unwrap().len(), cap);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn cancellation_closes_an_open_stream_without_retrying() {
    let cancel = Cancellation::default();
    let token = cancel.clone();
    let server = with_version_checks(
        |stream, _| {
            writeln!(stream, "{HEADERS}{PARTIAL}").unwrap();
        },
        move |probe, chat, _| {
            token.cancel();
            for stream in [probe, chat] {
                stream
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            }
        },
    );
    assert!(matches!(
        provider(&server.url)
            .chat(&[], &cognix::schema::tools(), &cancel)
            .await,
        Err(Error::Canceled)
    ));
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn stream_errors_and_server_failures_retry_the_same_request_without_partial_calls() {
    for (failure, reason) in [
        (
            format!(
                "{HEADERS}{PARTIAL}\n{}\n",
                json!({"error":"XML syntax error on line 9: unexpected EOF"})
            ),
            "Ollama chat failed (HTTP 200 OK)",
        ),
        (
            format!("{HEADERS}{}", json!({"error":"context deadline exceeded"})),
            "Ollama chat failed (HTTP 200 OK)",
        ),
        (
            format!("{HEADERS}{}", json!({"done":false})),
            "Ollama stream ended before completion",
        ),
        (
            format!(
                "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\n{}",
                json!({"error":"context overflow"})
            ),
            "Ollama chat failed (HTTP 500 Internal Server Error)",
        ),
        (
            "HTTP/1.1 503 Unavailable\r\nConnection: close\r\n\r\nbusy".into(),
            "Ollama returned invalid JSON",
        ),
    ] {
        let server = scripted(move |stream, attempt| {
            if attempt == 1 {
                write!(stream, "{failure}").unwrap();
            } else {
                writeln!(
                    stream,
                    "{HEADERS}{}",
                    json!({"done":true,"message":{"role":"assistant","content":"finished"}})
                )
                .unwrap();
            }
        });
        let root = tempfile::tempdir().unwrap();
        let runtime =
            Runtime::new(root.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
        let mut agent = Agent::new(provider(&server.url), runtime);
        agent.max_steps = Some(2);
        let report = agent.run("try").await;
        assert_eq!(report["model_reply"], "finished");
        assert_eq!(report["steps"], 2);
        assert_eq!(report["events"], json!([]));
        assert!(!root.path().join("never").exists());
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .contains(&json!(format!("{reason}. Retrying model request")))
        );
        assert!(!report.to_string().contains("XML syntax error"));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["path"], "/api/chat");
        assert_eq!(requests[0], requests[1]);
    }
}

#[tokio::test]
async fn explicit_overflow_and_usage_limits_stop_without_retrying() {
    for detail in ["context overflow", "usage limit"] {
        let server = scripted(move |stream, _| {
            writeln!(stream, "{HEADERS}{PARTIAL}\n{}", json!({"error":detail})).unwrap();
        });
        let error = provider(&server.url)
            .chat(&[], &cognix::schema::tools(), &Cancellation::default())
            .await
            .unwrap_err();
        if detail == "context overflow" {
            assert!(matches!(error, Error::Context(_)));
        } else {
            assert!(matches!(error, Error::Limit(_)));
        }
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
    for (status, body) in [(429, ""), (503, r#"{"error":"usage limit"}"#)] {
        let server = Server::new(move |_, _| Reply {
            status,
            body: body.into(),
            delay: Duration::ZERO,
        });
        assert!(matches!(
            provider(&server.url)
                .chat(&[], &json!([]), &Cancellation::default())
                .await,
            Err(Error::Limit(_))
        ));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn stream_size_limit_bounds_assembled_output_without_counting_repeated_metadata() {
    for content in ["x".to_owned(), "x".repeat(1024)] {
        let oversized = content.len() > 1;
        let server = Server::new(move |_, _| {
            let record = json!({"model":"m".repeat(1024),"done":false,"message":{"role":"assistant","content":content}});
            Reply {
                status: 200,
                delay: Duration::ZERO,
                body: format!("{}{{\"done\":true}}\n", format!("{record}\n").repeat(1024)),
            }
        });
        let result = provider(&server.url)
            .chat(&[], &json!([]), &Cancellation::default())
            .await;
        if oversized {
            assert!(result.unwrap_err().to_string().contains("1 MiB"));
        } else {
            assert_eq!(result.unwrap()["content"], "x".repeat(1024));
        }
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}
