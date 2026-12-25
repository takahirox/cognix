mod common;
use cognix::{
    Cancellation, Error,
    provider::{Generation, Ollama, Provider},
};
use common::{Reply, Server, ready};
use serde_json::json;
use std::time::{Duration, Instant};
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
    assert_eq!(body["options"]["num_ctx"], 16384);
    assert_eq!(body["options"]["num_predict"], 12000);
    assert_eq!(body["truncate"], false);
    assert_eq!(body["shift"], false);
    assert_eq!(body["stream"], false);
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
    for (calls, keep) in [
        (json!([patch]), false),
        (json!([broken, patch]), false),
        (json!([patch, patch]), false),
        (json!([command, broken]), false),
        (json!([patch, broken]), true),
    ] {
        let server = Server::new(move |_, _| {
            Reply::json(json!({
                "done":true,"done_reason":"length","message":{
                    "role":"assistant","content":"discard","thinking":"discard","tool_calls":calls
                }
            }))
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
async fn malformed_oversized_incomplete_and_generation_errors() {
    for body in [
        "invalid".into(),
        "[]".into(),
        "x".repeat(1024 * 1024 + 1),
        json!({"done":false}).to_string(),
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
async fn tool_calls_propagate_cancellation_limits_and_server_errors() {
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
        status: 503,
        body: json!({"error":"unavailable"}).to_string(),
        delay: Duration::ZERO,
    });
    assert!(matches!(
        provider(&failed.url)
            .chat(&[], &cognix::schema::tools(), &Cancellation::default())
            .await,
        Err(Error::Provider(_))
    ));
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
