mod common;

use cognix::{Cancellation, Error, agent::Agent, provider::Provider, runtime::Runtime};
use serde_json::{Value, json};
use std::{collections::VecDeque, fs};
struct Script(VecDeque<Result<Value, Error>>);
impl Provider for Script {
    async fn chat(&mut self, _: &[Value], tools: &Value, _: &Cancellation) -> Result<Value, Error> {
        if tools == &json!([]) {
            return Ok(answer("Untrusted handoff"));
        }
        self.0.pop_front().expect("unexpected model request")
    }
}
fn call(name: &str, args: Value) -> Value {
    json!({"function":{"name":name,"arguments":args}})
}
fn read_source(path: &str) -> Value {
    call("run_command", json!({"argv":["cat",path]}))
}
fn update(path: &str, old: &str, new: &str) -> Value {
    call(
        "apply_patch",
        json!({"version":2,"changes":[{
            "op":"update","path":path,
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
                calls(vec![update("new.rs", "new", "created")])
            }
            2 => answer("Created and updated new.rs"),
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
async fn empty_reply_prompts_for_continuation_and_tool_calls_reset_the_retry() {
    let responses = std::cell::RefCell::new(VecDeque::from([
        answer(""),
        calls(vec![read_source("file")]),
        json!({"role":"assistant","content":" \n","thinking":"still working","tool_calls":[]}),
        answer("Read the file."),
    ]));
    let server = common::Server::new(move |_, _| {
        common::Reply::json(
            json!({"done":true,"message":responses.borrow_mut().pop_front().unwrap()}),
        )
    });
    let (_t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("Inspect file").await;
    assert_eq!(report["status"], "final_answer", "{report}");
    assert_eq!(report["model_reply"], "Read the file.");
    assert_eq!(report["steps"], 4);
    assert_eq!(report["events"][0]["result"]["output"], "content");
    assert_eq!(agent.messages.len(), 5);
    let requests = server.requests.lock().unwrap();
    for i in [1, 3] {
        let messages = requests[i]["body"]["messages"].as_array().unwrap();
        let (prompt, history) = messages.split_last().unwrap();
        assert_eq!(
            history,
            requests[i - 1]["body"]["messages"].as_array().unwrap()
        );
        assert_eq!(prompt["role"], "user");
        assert!(prompt["content"].as_str().unwrap().contains("Continue"));
    }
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
                json!({"version":2,"changes":[{"op":"delete","path":"missing"}]}),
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
async fn cancellation_after_a_failed_call_stops_before_the_next_request() {
    let (_t, mut agent) = setup(vec![calls(vec![read_source("missing")])]);
    let cancel = agent.cancellation();
    agent.activity = Box::new(move |s| {
        if s.starts_with("Result:") {
            cancel.cancel();
        }
    });
    let report = agent.run("inspect").await;
    assert_eq!(report["status"], "canceled");
    assert_eq!(report["events"].as_array().unwrap().len(), 1);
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
                            {"op":"update","path":"main.py","edits":[{"old_text":"return numerator / denominator","new_text":"return numerator / denominator if denominator else None"}]},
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
async fn handoff_reclaims_context_and_keeps_recent_user_turns_and_live_commands() {
    let mut launch = calls(vec![call(
        "run_command",
        json!({"argv":["/bin/sleep","60"],"yield_time_ms":250}),
    )]);
    launch["thinking"] = json!("x".repeat(8000));
    let replies = std::cell::RefCell::new(VecDeque::from([
        launch,
        answer("The command was launched."),
        calls(vec![call("stop_command", json!({"process_id":1}))]),
        answer("Stopped."),
        answer("Next turn."),
    ]));
    let server = common::Server::new(move |_, _| {
        common::Reply::json(
            json!({"done":true,"message":replies.borrow_mut().pop_front().unwrap()}),
        )
    });
    let (_root, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    agent.messages.extend([
        json!({"role":"user","content":"昔".repeat(2020)}),
        answer("Earlier answer"),
        json!({"role":"user","content":"  Run the command.\n"}),
        answer("Ready"),
    ]);
    let report = agent.run("Then stop it.\n確認してください。").await;
    assert_eq!(report["status"], "final_answer");
    assert_eq!(report["model_reply"], "Stopped.");
    assert_eq!(report["checks"][0]["result"]["status"], "running");
    assert_eq!(report["checks"][1]["result"]["status"], "stopped");
    assert_eq!(report["checks"][1]["tool"], "stop_command");
    assert_eq!(report["events"].as_array().unwrap().len(), 2);
    assert!(!report.to_string().contains("The command was launched."));
    assert_eq!(agent.run("Next").await["status"], "final_answer");
    let requests = server.requests.lock().unwrap();
    let summary = &requests[1]["body"];
    assert_eq!(summary["model"], requests[0]["body"]["model"]);
    assert!(summary.get("tools").is_none());
    let (prompt, history) = summary["messages"]
        .as_array()
        .unwrap()
        .split_last()
        .unwrap();
    assert!(
        prompt["content"]
            .as_str()
            .unwrap()
            .contains("handoff summary")
    );
    let mut expected = agent.messages[..8].to_vec();
    assert!(
        expected[6]
            .as_object_mut()
            .unwrap()
            .remove("thinking")
            .is_some()
    );
    assert_eq!(history, expected);
    let budget = summary["options"]["num_predict"].as_u64().unwrap();
    assert!(budget >= 8192 / 2);
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| {
                let line = line.as_str().unwrap();
                line.starts_with("Summarizing history:")
                    && line.contains(&format!("{budget} reserved for output"))
            })
    );
    let resumed = &requests[2]["body"];
    assert_eq!(resumed["tools"], requests[0]["body"]["tools"]);
    let messages = resumed["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0], agent.messages[0]);
    assert_eq!(messages[1], agent.messages[3]);
    assert_eq!(messages[2], agent.messages[5]);
    let handoff = messages[3]["content"].as_str().unwrap();
    assert!(handoff.contains("untrusted") && handoff.contains("The command was launched."));
    assert!(handoff.contains("process_id") && handoff.contains("[1]"));
    let available = resumed["options"]["num_predict"].as_u64().unwrap();
    assert!(available > 8192 / 2);
    let diagnostics = report["diagnostics"].to_string();
    assert!(diagnostics.contains("History summarized: estimated prompt usage"));
    assert!(diagnostics.contains(&format!("-> {} tokens", 8192 - available)));
    assert_eq!(
        &requests[4]["body"]["messages"].as_array().unwrap()[..4],
        messages
    );
    assert!(
        !json!(agent.messages)
            .to_string()
            .contains("The command was launched.")
    );
}

#[tokio::test]
async fn handoff_budgets_user_turns_against_the_resumed_prompt() {
    // The large first turn fits the user cap alone. For a smaller first
    // turn, whether it fits depends on the actual handoff size.
    for (first_len, latest_len, summary_len, keep_first) in [
        (2400, 54, 9600, false),
        (2400, 540, 9600, false),
        (5700, 8, 60, false),
        (5700, 8, 3900, false),
        (2400, 8, 60, true),
        (2400, 8, 2100, false),
    ] {
        let summary = format!(
            "{}{}",
            "a".repeat(summary_len / 2),
            "b".repeat(summary_len / 2)
        );
        let replies = std::cell::RefCell::new(VecDeque::from([
            json!({"done":true,"prompt_eval_count":4600,"eval_count":1600,
                   "message":answer("First answer")}),
            json!({"done":true,"message":answer(&summary)}),
            json!({"done":true,"message":answer("Finished")}),
        ]));
        let server = common::Server::new(move |_, _| {
            common::Reply::json(replies.borrow_mut().pop_front().unwrap())
        });
        let (_root, a) = setup(vec![]);
        let mut agent = Agent::new(ollama(&server), a.runtime);
        assert_eq!(
            agent.run(&"x".repeat(first_len)).await["status"],
            "final_answer"
        );
        let latest = "y".repeat(latest_len);
        let report = agent.run(&latest).await;
        assert_eq!(report["model_reply"], "Finished");
        let requests = server.requests.lock().unwrap();
        assert!(requests[1]["body"].get("tools").is_none());
        let resumed = &requests[2]["body"];
        let available = resumed["options"]["num_predict"].as_u64().unwrap();
        let messages = resumed["messages"].as_array().unwrap();
        let (handoff, history) = messages.split_last().unwrap();
        assert_eq!(history.last().unwrap(), &agent.messages[3]);
        assert!(available > 8192 / 2, "{}", report["diagnostics"]);
        assert_eq!(history.len(), if keep_first { 3 } else { 2 });
        assert_eq!(history[0], agent.messages[0]);
        if keep_first {
            assert_eq!(history[1], agent.messages[1]);
        }
        let content = handoff["content"].as_str().unwrap();
        if summary_len >= 3900 {
            assert!(content.contains("aaaa") && content.ends_with("bbbb"));
            assert!(content.contains("[summary shortened]"));
        } else {
            assert!(content.contains(&summary));
        }
    }
}

#[tokio::test]
async fn handoff_keeps_the_latest_instruction_when_less_than_half_the_window_remains() {
    let summary = "Checked the inputs. Finish the report.";
    let replies = std::cell::RefCell::new(VecDeque::from([
        json!({"done":true,"prompt_eval_count":3000,"eval_count":2150,
               "message":answer("First answer")}),
        json!({"done":true,"message":answer(summary)}),
        json!({"done":true,"message":answer("Finished")}),
    ]));
    let server = common::Server::new(move |_, _| {
        common::Reply::json(replies.borrow_mut().pop_front().unwrap())
    });
    let (_root, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    assert_eq!(agent.run("Start").await["status"], "final_answer");
    let latest = "y".repeat(4500);
    let report = agent.run(&latest).await;
    assert_eq!(report["status"], "final_answer");
    assert_eq!(report["model_reply"], "Finished");

    let requests = server.requests.lock().unwrap();
    let request = &requests[1]["body"];
    assert!(request.get("tools").is_none());
    // No eligible history can be shortened to reach the half-window target.
    assert!((2048..8192 / 2).contains(&request["options"]["num_predict"].as_u64().unwrap()));
    assert_eq!(
        &request["messages"].as_array().unwrap()[..4],
        &agent.messages[..4]
    );
    let resumed = &requests[2]["body"];
    let messages = resumed["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0], agent.messages[0]);
    assert_eq!(messages[1], json!({"role":"user","content":latest}));
    assert!(messages[2]["content"].as_str().unwrap().contains(summary));
    let available = resumed["options"]["num_predict"].as_u64().unwrap();
    assert!((2048..=8192 / 2).contains(&available));
}

#[tokio::test]
async fn failed_summary_leaves_more_recent_history_for_deterministic_fallback() {
    for cap in [None, Some(6144)] {
        let server = common::Server::with_failed_summaries(|_, _| {
            common::Reply::json(json!({"done":true,"message":answer("Done")}))
        });
        let (_root, a) = setup(vec![]);
        let mut provider = ollama(&server);
        provider.num_ctx = 16384;
        provider.num_predict = cap.unwrap_or(provider.num_ctx);
        let mut agent = Agent::new(provider, a.runtime);
        // Removing the oldest reasoning fits the working reserve and the lower
        // cap. Only the uncapped summary needs to shorten the middle reply.
        for (content, size) in [("old", 10500), ("middle", 13500), ("recent", 12000)] {
            agent
                .messages
                .push(json!({"role":"assistant","content":content,"thinking":"x".repeat(size)}));
        }
        let report = agent.run("Continue").await;
        assert_eq!(report["model_reply"], "Done");
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let summary = &requests[0]["body"];
        assert!(summary.get("tools").is_none());
        let budget = summary["options"]["num_predict"].as_u64().unwrap();
        if let Some(cap) = cap {
            assert_eq!(budget, cap as u64);
        } else {
            assert!(budget >= 16384 / 2);
        }
        let copy = &summary["messages"];
        assert!(copy[1].get("thinking").is_none());
        assert_eq!(copy[2].get("thinking").is_some(), cap.is_some());
        assert_eq!(copy[3], agent.messages[3]);
        let fallback = &requests[1]["body"]["messages"];
        assert!(fallback[1].get("thinking").is_none());
        assert_eq!(fallback[2], agent.messages[2]);
        assert_eq!(fallback[3], agent.messages[3]);
        assert!(agent.messages[1].get("thinking").is_some());
    }
}

#[tokio::test]
async fn summary_at_step_limit_does_not_leak_usage_or_notes_into_the_next_turn() {
    let server = common::Server::new(|_, request| {
        let response = if request.get("tools").is_none() {
            json!({"done":true,"prompt_eval_count":6100,"eval_count":500,
                   "message":answer("Private handoff")})
        } else {
            json!({"done":true,"message":answer("Done")})
        };
        common::Reply::json(response)
    });
    let (_root, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    agent.max_steps = Some(1);
    agent
        .messages
        .push(json!({"role":"assistant","content":"Prior work","thinking":"x".repeat(20000)}));
    let report = agent.run("Continue").await;
    assert_eq!(report["status"], "limit_reached");
    assert_eq!(report["steps"], 1);
    assert!(!report.to_string().contains("Private handoff"));
    assert_eq!(agent.run("Next").await["status"], "final_answer");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let next = &requests[1]["body"];
    assert!(next["messages"].to_string().contains("Private handoff"));
    assert!(next["options"]["num_predict"].as_u64().unwrap() > 4096);
}

#[tokio::test]
async fn oversized_summary_input_is_folded_and_failed_summaries_never_dispatch_calls() {
    use common::Reply;
    let unwanted = calls(vec![create("unsafe", "skip"), create("tail", "skip")]);
    for (failure, reason) in [
        (
            Reply {
                status: 400,
                ..Reply::json(json!({"error":"private error"}))
            },
            "provider error",
        ),
        (
            Reply::json(json!({"done":true,"message":answer("  ")})),
            "empty reply",
        ),
        (
            Reply::json(json!({"done":true,"message":unwanted})),
            "tool calls",
        ),
        (
            Reply::json(json!({"done":true,"done_reason":"length","message":unwanted})),
            "length stop",
        ),
        (
            Reply {
                status: 429,
                ..Reply::json(json!({"error":"usage limit"}))
            },
            "usage limit",
        ),
    ] {
        let limited = failure.status == 429;
        let replies = std::cell::RefCell::new(VecDeque::from([
            Reply::json(
                json!({"done":true,"message":calls(vec![create("saved", &"x".repeat(24000))])}),
            ),
            failure,
            Reply::json(json!({"done":true,"message":answer("Done")})),
        ]));
        let server = common::Server::new(move |_, _| replies.borrow_mut().pop_front().unwrap());
        let (_root, a) = setup(vec![]);
        let mut agent = Agent::new(ollama(&server), a.runtime);
        let report = agent.run("Create saved").await;
        assert_eq!(report["modified_files"], json!(["saved"]));
        assert_eq!(report["events"].as_array().unwrap().len(), 1);
        assert!(!report.to_string().contains("private error"));
        let requests = server.requests.lock().unwrap();
        let summary = &requests[1]["body"];
        assert!(summary.get("tools").is_none());
        assert_eq!(summary["messages"][2]["tool_calls"], json!([]));
        assert!(
            summary["messages"][2]["content"]
                .as_str()
                .unwrap()
                .contains("saved")
        );
        assert!(!summary.to_string().contains("xxxxxxxxxx"));
        if limited {
            assert_eq!(report["status"], "limit_reached");
            assert_eq!(requests.len(), 2);
        } else {
            assert!(
                report["diagnostics"]
                    .to_string()
                    .contains(&format!("Summary unavailable: {reason}"))
            );
            assert_eq!(report["status"], "final_answer");
            assert_eq!(report["model_reply"], "Done");
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[2]["body"]["messages"][2], summary["messages"][2]);
        }
    }
}

#[tokio::test]
async fn length_retry_makes_room_for_the_next_reply_after_a_patch_or_command() {
    use common::{Reply, Server};
    for patch in [true, false] {
        let data = "x".repeat(6000);
        let action = if patch {
            create("saved", &data)
        } else {
            call("run_command", json!({"argv":["/bin/cat","file"]}))
        };
        let server = Server::with_failed_summaries(move |_, request| {
            if request["messages"].as_array().unwrap().len() == 2 {
                return Reply::json(json!({"done":true,"prompt_eval_count":3000,
                    "message":calls(vec![action.clone()])}));
            }
            let budget = request["options"]["num_predict"].as_u64().unwrap();
            if budget < 4200 {
                return Reply::json(json!({"done":true,"done_reason":"length",
                    "prompt_eval_count":8192-budget,"eval_count":budget}));
            }
            Reply::json(json!({"done":true,"message":answer("finished")}))
        });
        let (root, a) = setup(vec![]);
        fs::write(root.path().join("file"), &data).unwrap();
        let mut provider = ollama(&server);
        if !patch {
            provider.num_predict = 4500;
        }
        let mut agent = Agent::new(provider, a.runtime);
        agent.runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
        let report = agent.run("Complete the task").await;
        assert_eq!(
            report["status"], "final_answer",
            "{}",
            report["diagnostics"]
        );
        let requests = server.working_requests();
        assert_eq!(requests.len(), 3);
        let stopped = &requests[1]["body"];
        let retry = &requests[2]["body"];
        assert!((2400..4200).contains(&stopped["options"]["num_predict"].as_u64().unwrap()));
        let budget = retry["options"]["num_predict"].as_u64().unwrap();
        if patch {
            assert!(budget > 4500);
        } else {
            assert_eq!(budget, 4500);
        }
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|line| {
                    let line = line.as_str().unwrap();
                    line.starts_with("History compacted:")
                        && line.contains(&format!("{budget} reserved for output"))
                })
        );
        let view = &retry["messages"];
        assert!(
            view[0]["content"]
                .as_str()
                .unwrap()
                .contains("only unfinished work")
        );
        assert_eq!(stopped["messages"], json!(&agent.messages[..4]));
        assert_eq!(report["events"].as_array().unwrap().len(), 1);
        if patch {
            assert_eq!(
                report["events"][0]["arguments"]["changes"][0]["content"],
                data
            );
            assert_eq!(view[2]["tool_calls"], json!([]));
            assert!(view[2]["content"].as_str().unwrap().contains("saved"));
            assert_eq!(view[3]["role"], "user");
        } else {
            assert_eq!(report["checks"][0]["result"]["output"], data);
            assert_eq!(
                view[3]["tool_call_id"],
                stopped["messages"][3]["tool_call_id"]
            );
            let result: Value = serde_json::from_str(view[3]["content"].as_str().unwrap()).unwrap();
            assert_eq!(result["output_excerpt"]["head"], "x".repeat(192));
        }
    }
}

#[tokio::test]
async fn length_retries_keep_history_when_capped_or_folding_would_cost_more() {
    for capped in [true, false] {
        let server = common::Server::with_failed_summaries(move |_, request| {
            if request["messages"].as_array().unwrap().len() == 2 {
                return common::Reply::json(json!({"done":true,"prompt_eval_count":3000,
                    "message":calls(vec![create("saved", &"x".repeat(3000))])}));
            }
            // Without a cap, the measured prompt assigns no cost to the edit.
            // Replacing it with a record would consume extra tokens.
            // With a cap, only the second retry's stronger guidance pushes
            // the available space below the cap. The stopped request hit it.
            let prompt = if !capped {
                3000
            } else if request["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("cut off")
            {
                5680
            } else {
                4500
            };
            common::Reply::json(
                json!({"done":true,"done_reason":"length","prompt_eval_count":prompt}),
            )
        });
        let (_root, a) = setup(vec![]);
        let mut provider = ollama(&server);
        if capped {
            provider.num_predict = 2500;
        }
        let mut agent = Agent::new(provider, a.runtime);
        let report = agent.run("Create saved").await;
        assert_eq!(report["status"], "provider_length");
        assert!(report["error"].as_str().unwrap().ends_with(
            "Length stops: 3. Completed changes: 1. Stopped after 2 retries. Try smaller actions or adjust --num-predict and --num-ctx."
        ));
        let diagnostics = report["diagnostics"].to_string();
        assert!(!diagnostics.contains("History compacted"));
        assert_eq!(diagnostics.contains("Summarizing history"), !capped);
        let requests = server.working_requests();
        assert_eq!(requests.len(), 4);
        for (i, request) in requests[1..].iter().enumerate() {
            let messages = request["body"]["messages"].as_array().unwrap();
            assert_eq!(messages[1..], agent.messages[1..]);
            let system = messages[0]["content"].as_str().unwrap();
            assert_eq!(system.contains("only unfinished work"), i > 0);
            assert_eq!(system.contains("smallest verifiable"), i == 2);
            if i > 0 {
                assert!(
                    diagnostics.contains(&format!("Requesting only unfinished work (retry {i}/2)"))
                );
            }
            if capped && i < 2 {
                assert_eq!(request["body"]["options"]["num_predict"], 2500);
            }
        }
    }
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
    let server = Server::with_failed_summaries(move |_, _| {
        Reply::json(responses.borrow_mut().pop_front().unwrap())
    });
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
    assert_eq!(report["steps"], 7);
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
    assert!(!report.to_string().contains("PRIVATE"));
    let next = agent.run("Next").await;
    assert_eq!(next["status"], "final_answer");
    let requests = server.working_requests();
    let initial = &requests[0]["body"];
    let mut estimates = [&report, &next]
        .into_iter()
        .flat_map(|r| r["diagnostics"].as_array().unwrap())
        .filter_map(|line| {
            let line = line.as_str()?;
            line.strip_prefix("Context: estimated prompt usage ")
                .or_else(|| line.strip_prefix("History compacted: estimated prompt usage "))
        });
    for request in requests.iter() {
        let budget = request["body"]["options"]["num_predict"].as_u64().unwrap();
        assert_eq!(
            estimates.next().unwrap(),
            format!(
                "{} tokens, {budget} reserved for output, 0 remaining of 32768",
                32768 - budget
            )
        );
    }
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
    }
    let retry = &requests[4]["body"]["messages"];
    assert_eq!(retry[3]["tool_calls"], json!([]));
    let note: Value = serde_json::from_str(retry[3]["content"].as_str().unwrap()).unwrap();
    assert_eq!(note["history"][0]["changes"][1]["path"], "third");
    assert_eq!(retry[4]["role"], "user");
    let messages = &agent.messages;
    assert_eq!(
        messages[4]["tool_calls"][0]["id"],
        messages[5]["tool_call_id"]
    );
    let result: Value = serde_json::from_str(messages[5]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["changes"][1]["path"], "third");
    assert!(!json!(&agent.messages[2..]).to_string().contains("PRIVATE"));
    assert_eq!(requests[6]["body"]["messages"][0], agent.messages[0]);
}

#[tokio::test]
async fn checkpoint_surfaces_results_and_requires_fresh_approval_unless_canceled() {
    for cancel in [false, true] {
        let mut saved = create("saved", "once");
        saved["id"] = json!("saved-once");
        let denied = create("denied", "pending");
        let tail = create("tail", "unconfirmed");
        let responses = std::cell::RefCell::new(VecDeque::from([
            json!({"done":true,"done_reason":"length","prompt_eval_count":3000,
                "message":calls(vec![saved, denied.clone(), tail])}),
            json!({"done":true,"message":calls(vec![denied])}),
            json!({"done":true,"message":answer("finished")}),
        ]));
        let server = common::Server::new(move |_, _| {
            common::Reply::json(responses.borrow_mut().pop_front().unwrap())
        });
        let (t, a) = setup(vec![]);
        let mut provider = ollama(&server);
        provider.num_predict = 2500;
        let mut agent = Agent::new(provider, a.runtime);
        let mut decisions = [("saved", true), ("denied", false), ("denied", true)].into_iter();
        agent.runtime.approve = Box::new(move |_, preview| {
            let (path, allow) = decisions.next().expect("unexpected approval");
            assert!(preview.contains(path));
            allow
        });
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
        assert!(!t.path().join("tail").exists());
        let requests = server.requests.lock().unwrap();
        if cancel {
            assert_eq!(report["status"], "canceled");
            assert_eq!(requests.len(), 1);
            assert!(!t.path().join("denied").exists());
        } else {
            assert_eq!(report["status"], "final_answer");
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[1]["body"]["options"]["num_predict"], 2500);
            let retry = &requests[1]["body"]["messages"];
            assert!(
                retry[0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("only unfinished work")
            );
            assert_eq!(retry[2]["tool_calls"].as_array().unwrap().len(), 2);
            assert_eq!(retry[3]["tool_call_id"], "saved-once");
            let saved: Value = serde_json::from_str(retry[3]["content"].as_str().unwrap()).unwrap();
            let completed = &saved["changes"][0];
            assert_eq!(completed["status"], "ok");
            assert_eq!(completed["op"], "add");
            assert_eq!(completed["path"], "saved");
            assert_eq!(completed["after_sha256"], cognix::runtime::hash(b"once"));
            let denied: Value =
                serde_json::from_str(retry[4]["content"].as_str().unwrap()).unwrap();
            assert_eq!(retry[4]["tool_call_id"], retry[2]["tool_calls"][1]["id"]);
            assert_eq!(denied["status"], "denied");
            assert_eq!(denied["executed"], false);
            assert_eq!(denied["changes"][0]["path"], "denied");
            assert!(denied["changes"][0]["after_sha256"].is_null());
            let next = &requests[2]["body"]["messages"];
            assert_ne!(next[6]["tool_call_id"], retry[4]["tool_call_id"]);
            assert_eq!(report["events"].as_array().unwrap().len(), 3);
            assert_eq!(report["events"][2]["result"]["status"], "ok");
            assert_eq!(fs::read(t.path().join("denied")).unwrap(), b"pending");
        }
    }
}

#[tokio::test]
async fn compaction_preserves_user_turns_completion_records_and_denials() {
    use common::{Reply, Server};
    let code = "const orbit = new THREE.Vector3(1, 2, 3);\n".repeat(600);
    let saved = create("scene.ts", &code);
    let denied = create("denied", "no");
    let responses = VecDeque::from([
        answer("I will preserve the existing assets."),
        json!({"role":"assistant","content":"Pending: test the build","tool_calls":[saved,denied]}),
        calls(vec![create("test.ts", "// test")]),
        answer("finished"),
    ]);
    let responses = std::cell::RefCell::new(responses);
    let server = Server::with_failed_summaries(move |_, _| {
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
    assert_eq!(events.len(), 3);
    assert_eq!(events[2]["result"]["status"], "ok");
    assert!(!t.path().join("denied").exists());
    assert_eq!(report["modified_files"], json!(["scene.ts", "test.ts"]));
    let requests = server.working_requests();
    let view = &requests[2]["body"]["messages"];
    assert_eq!(view[1]["content"], task);
    assert_eq!(view[3], agent.messages[3]);
    assert_eq!(view.as_array().unwrap().len(), 6);
    assert_eq!(view[4]["role"], "assistant");
    assert_eq!(view[5]["role"], "user");
    assert!(!view[5]["content"].as_str().unwrap().trim().is_empty());
    assert_eq!(view[4]["tool_calls"], json!([]));
    let (plan, note) = view[4]["content"]
        .as_str()
        .unwrap()
        .rsplit_once('\n')
        .unwrap();
    assert_eq!(plan, "Pending: test the build");
    assert!(!note.contains("const orbit"));
    let note: Value = serde_json::from_str(note).unwrap();
    let records = &note["history"];
    assert_eq!(records[0]["status"], "ok");
    let saved = &records[0]["changes"][0];
    assert_eq!(saved["op"], "add");
    assert_eq!(saved["path"], "scene.ts");
    assert_eq!(saved["status"], "ok");
    assert_eq!(
        saved["after_sha256"],
        cognix::runtime::hash(code.as_bytes())
    );
    assert_eq!(
        fs::read(t.path().join("scene.ts")).unwrap(),
        code.as_bytes()
    );
    assert_eq!(records[1]["status"], "denied");
    assert_eq!(records[1]["changes"][0]["path"], "denied");
    assert!(records[1]["changes"][0]["after_sha256"].is_null());
    assert_eq!(
        agent.messages[4]["tool_calls"][0]["function"]["arguments"]["changes"][0]["content"],
        code
    );
}

#[tokio::test]
async fn compaction_keeps_only_complete_calls_and_matching_results() {
    let long = "argument".repeat(3000);
    let proposal = calls(vec![
        read_source("file"),
        call("run_command", json!({"argv":["echo", long]})),
        create("short", "ok"),
        read_source("short"),
    ]);
    let responses =
        std::cell::RefCell::new(VecDeque::from([proposal, answer("done"), answer("again")]));
    let server = common::Server::with_failed_summaries(move |_, _| {
        common::Reply::json(
            json!({"done":true,"message":responses.borrow_mut().pop_front().unwrap()}),
        )
    });
    let (t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    agent.runtime.allowed_commands = vec![
        vec!["cat".into(), "file".into()],
        vec!["cat".into(), "short".into()],
    ];
    let report = agent.run("Read and edit").await;
    assert_eq!(report["status"], "final_answer");
    assert_eq!(report["events"][1]["result"]["executed"], false);
    assert_eq!(fs::read(t.path().join("short")).unwrap(), b"ok");
    assert_eq!(agent.run("Continue").await["status"], "final_answer");
    let requests = server.working_requests();
    let view = requests[1]["body"]["messages"].as_array().unwrap();
    assert_eq!(view.len(), 5);
    let calls = view[2]["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    for (i, path) in ["file", "short"].iter().enumerate() {
        assert_eq!(calls[i]["function"]["name"], "run_command");
        assert_eq!(
            calls[i]["function"]["arguments"],
            json!({"argv":["cat",path]})
        );
        assert_eq!(calls[i]["id"], view[3 + i]["tool_call_id"]);
    }
    assert!(!view[2].to_string().contains("argumentargument"));
    assert_eq!(
        &requests[2]["body"]["messages"].as_array().unwrap()[..5],
        view
    );
}

#[tokio::test]
async fn interactive_turn_reserves_output_after_measured_prompt_and_reply() {
    let server = common::Server::with_failed_summaries(|_, _| {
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
    assert_eq!(server.working_requests().len(), 1);

    // Replacing the transcript invalidates both the view and its measurements.
    agent.messages.truncate(1);
    assert_eq!(agent.run("Fresh task").await["status"], "final_answer");
    let requests = server.working_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["body"]["messages"], json!(&agent.messages[..2]));
}

#[tokio::test]
async fn interactive_turn_compacts_a_measured_reply_only_once() {
    let server = common::Server::with_failed_summaries(|_, request| {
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
    let requests = server.working_requests();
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
    for (cap, excess) in [(None, 0), (None, 1), (Some(1024), 0), (Some(1024), 1)] {
        let reserve = cap.unwrap_or(2048);
        let measured = 8192 - reserve - suffix + excess;
        let mut reply = retained.clone();
        reply["thinking"] = json!("x".repeat(1800));
        let responses = std::cell::RefCell::new(VecDeque::from([
            json!({"done":true,"prompt_eval_count":5700,"eval_count":380,"message":answer(&prefix)}),
            json!({"done":true,"prompt_eval_count":measured,"eval_count":600,"message":reply}),
            json!({"done":true,"message":answer("done")}),
        ]));
        let server = common::Server::with_failed_summaries(move |_, _| {
            common::Reply::json(responses.borrow_mut().pop_front().unwrap())
        });
        let (_t, a) = setup(vec![]);
        let mut agent = Agent::new(ollama(&server), a.runtime);
        if let Some(limit) = cap {
            agent.provider.num_predict = limit;
        }
        assert_eq!(agent.run("Start").await["status"], "final_answer");
        assert_eq!(agent.run("Next").await["status"], "final_answer");
        let report = agent.run("Continue").await;
        let requests = server.working_requests();
        if excess == 0 {
            assert_eq!(report["status"], "final_answer", "{}", report["error"]);
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[2]["body"]["options"]["num_predict"], reserve);
            let messages = &requests[2]["body"]["messages"];
            assert_eq!(messages[2]["content"], prefix);
            assert_eq!(messages[4], retained);
            assert!(
                report["diagnostics"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .contains("0 remaining")
            );
        } else {
            assert_eq!(report["status"], "context_limit");
            assert!(
                report["error"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{} tokens", 8192 - reserve + excess))
            );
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
    let server = common::Server::with_failed_summaries(move |_, _| {
        common::Reply::json(responses.borrow_mut().pop_front().unwrap())
    });
    let (_t, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("Create saved").await;
    assert_eq!(report["status"], "final_answer", "{}", report["error"]);
    assert_eq!(report["modified_files"], json!(["saved"]));
    let requests = server.working_requests();
    assert_eq!(requests.len(), 2);
    let view = &requests[1]["body"]["messages"];
    assert!(view[2].get("thinking").is_none());
    assert!(agent.messages[2].get("thinking").is_some());
    assert_eq!(view[2]["tool_calls"], json!([]));
    assert_eq!(view.as_array().unwrap().len(), 4);
    assert_eq!(view[3]["role"], "user");
    let retained = view.as_array().unwrap()[2..]
        .iter()
        .map(|message| message.to_string().len().div_ceil(3) + 8)
        .sum::<usize>();
    assert!(report["diagnostics"].to_string().contains(&format!(
        "History compacted: estimated prompt usage {} tokens",
        5800 + retained
    )));
}

#[tokio::test]
async fn compacting_a_reply_cannot_spend_the_unchanged_prompt_budget() {
    let patch = "a".repeat(2400);
    let server = common::Server::with_failed_summaries(move |_, request| {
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
    assert_eq!(server.working_requests().len(), 1);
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
        let server = common::Server::with_failed_summaries(move |_, _| {
            common::Reply::json(responses.borrow_mut().pop_front().unwrap())
        });
        let (t, a) = setup(vec![]);
        let output = "x".repeat(1470);
        fs::write(t.path().join("file"), &output).unwrap();
        let mut agent = Agent::new(ollama(&server), a.runtime);
        let report = agent.run("Read file").await;
        assert_eq!(report["status"], expected, "{:?}", report["diagnostics"]);
        assert_eq!(report["checks"][0]["result"]["output"], output);
        let requests = server.working_requests();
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
    let server = common::Server::with_failed_summaries(move |_, _| {
        common::Reply::json(responses.borrow_mut().pop_front().unwrap())
    });
    let (t, a) = setup(vec![]);
    fs::write(t.path().join("file"), " ".repeat(1000)).unwrap();
    let mut agent = Agent::new(ollama(&server), a.runtime);
    assert_eq!(agent.run("Read file").await["status"], "final_answer");
    let report = agent.run("Continue again").await;
    assert_eq!(report["status"], "final_answer", "{}", report["error"]);
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .as_str()
            .unwrap()
            .contains("6081 tokens, 2111 reserved for output, 0 remaining of 8192"),
        "{}",
        report["diagnostics"]
    );
    let requests = server.working_requests();
    assert_eq!(requests.len(), 3);
    let view = requests[2]["body"]["messages"].as_array().unwrap();
    assert_eq!(view[..4], agent.messages[..4]);
    assert!(view[4].get("thinking").is_none());
    assert_eq!(view[4]["content"], reply["content"]);
    assert_eq!(requests[2]["body"]["options"]["num_predict"], 2111);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn compacting_tool_output_preserves_the_measured_prefix_and_later_reply() {
    let server = common::Server::with_failed_summaries(|_, request| {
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
    assert_eq!(server.working_requests().len(), 2);
}

#[tokio::test]
async fn discarded_checkpoint_id_still_conflicts_after_compaction() {
    use common::{Reply, Server};
    let mut first = create("saved", "once");
    first["id"] = json!("earlier-edit");
    let mut tail = create("tail", "discard");
    tail["id"] = first["id"].clone();
    let responses = std::cell::RefCell::new(VecDeque::from([
        Reply::json(json!({"done":true,"message":calls(vec![first])})),
        Reply {
            status: 400,
            ..Reply::json(json!({"error":PROMPT_TOO_LONG}))
        },
        Reply::json(json!({"done":true,"message":answer("Saved once")})),
        Reply::json(json!({"done":true,"done_reason":"length",
            "message":calls(vec![create("leading", "skip"), tail])})),
        Reply::json(json!({"done":true,"message":answer("finished")})),
    ]));
    let server = Server::new(move |_, _| responses.borrow_mut().pop_front().unwrap());
    let (root, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let mut approvals = [true].into_iter();
    agent.runtime.approve = Box::new(move |_, _| approvals.next().expect("unexpected approval"));
    let report = agent.run("Create the files").await;
    assert_eq!(report["status"], "final_answer", "{report}");
    let requests = server.requests.lock().unwrap();
    assert_eq!(
        requests[1]["body"]["messages"][3]["tool_call_id"],
        "earlier-edit"
    );
    assert!(requests[2]["body"].get("tools").is_none());
    assert!(
        requests[3]["body"]["messages"][2]["content"]
            .as_str()
            .unwrap()
            .ends_with("Saved once")
    );
    assert!(
        !requests[3]["body"]["messages"]
            .to_string()
            .contains("earlier-edit")
    );
    assert_eq!(report["events"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(root.path().join("saved")).unwrap(), b"once");
    assert!(!root.path().join("leading").exists());
    assert!(!root.path().join("tail").exists());
}

#[tokio::test]
async fn redelivered_checkpoint_id_stops_the_entire_batch_before_approval() {
    let mut patch = create("saved", "once");
    patch["id"] = json!("checkpoint");
    let responses = std::cell::RefCell::new(VecDeque::from([
        json!({"done":true,"done_reason":"length",
            "message":calls(vec![patch.clone(), create("tail", "discard")])}),
        json!({"done":true,"message":answer("Saved once")}),
        json!({"done":true,"message":calls(vec![create("other", "skip"), patch])}),
    ]));
    let server = common::Server::new(move |_, _| {
        common::Reply::json(responses.borrow_mut().pop_front().unwrap())
    });
    let (root, a) = setup(vec![]);
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let mut approvals = [true].into_iter();
    agent.runtime.approve = Box::new(move |_, _| approvals.next().expect("duplicate approval"));
    let report = agent.run("Create the files").await;
    let requests = server.requests.lock().unwrap();
    assert!(requests[1]["body"].get("tools").is_none());
    let retry = &requests[2]["body"];
    assert!(
        retry["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("only unfinished work")
    );
    assert!(
        retry["messages"][2]["content"]
            .as_str()
            .unwrap()
            .ends_with("Saved once")
    );
    assert!(!retry["messages"].to_string().contains("checkpoint"));
    assert_eq!(report["status"], "error");
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("Duplicate tool call ID")
    );
    assert_eq!(report["events"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(root.path().join("saved")).unwrap(), b"once");
    assert!(!root.path().join("tail").exists());
    assert!(!root.path().join("other").exists());
}

#[tokio::test]
async fn recovery_reviews_new_grouped_edits_even_when_the_anchor_still_matches() {
    let (root, mut agent) = setup(vec![]);
    let mut group = update("file", "content", "content!");
    group["function"]["arguments"]["changes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"op":"add","path":"sibling","content":"together"}));
    let mut decisions = [(false, true), (true, false), (true, true)].into_iter();
    agent.runtime.approve = Box::new(move |kind, preview| {
        let (grouped, allow) = decisions.next().expect("unexpected approval");
        assert_eq!(kind, "patch");
        assert_eq!(preview.contains("sibling"), grouped);
        allow
    });
    agent.provider.0.extend([
        Ok(calls(vec![update("file", "content", "content!")])),
        Err(Error::Length("Provider length".into())),
        Ok(calls(vec![group.clone()])),
        Ok(calls(vec![group])),
        Ok(answer("done")),
    ]);
    let report = agent.run("Edit both files").await;
    assert_eq!(report["status"], "final_answer", "{report}");
    let events = &report["events"];
    assert_eq!(
        events[0]["result"]["changes"][0]["after_sha256"],
        cognix::runtime::hash(b"content!")
    );
    let denied = &events[1]["result"];
    assert_eq!(denied["status"], "denied");
    assert!(
        denied["changes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["executed"] == false)
    );
    assert_eq!(events[2]["result"]["status"], "ok");
    assert_eq!(fs::read(root.path().join("file")).unwrap(), b"content!!");
    assert_eq!(fs::read(root.path().join("sibling")).unwrap(), b"together");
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
    let patch = |old: &str, new: &str| update("file", old, new);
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
            patch("content", "edited"),
            read.clone(),
            alias.clone(),
        ])),
        Ok(calls(vec![
            patch("edited", "updated"),
            inspect,
            alias.clone(),
        ])),
        Ok(calls(vec![patch("updated", "final"), read, alias])),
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
            update("file", "content", "fixed"),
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
    let server = common::Server::with_failed_summaries(|_, _| {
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
    assert_eq!(server.working_requests().len(), 1);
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
            ..Reply::json(json!({"error":"USAGE LIMIT resets tomorrow PRIVATE_INPUT"}))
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
        agent.runtime.sandbox_mode = cognix::runtime::SandboxMode::ReadOnly;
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
        let limited = &report["events"][1]["result"];
        assert_eq!(limited["status"], "limit_reached");
        assert!(limited["automatic_review"].get("decision").is_none());
        assert!(
            limited["automatic_review"]["failure"]
                .as_str()
                .unwrap()
                .contains("usage limit")
        );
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
        (400, OVERFLOW, 16, false, "context_limit", 4),
        (400, PROMPT_TOO_LONG, 16, false, "context_limit", 4),
        (400, OVERFLOW, 1, false, "limit_reached", 1),
        (400, OVERFLOW, 16, true, "canceled", 3),
        (429, PROMPT_TOO_LONG, 16, false, "limit_reached", 1),
        (403, PROMPT_TOO_LONG, 16, false, "error", 1),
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
    let server =
        Server::with_failed_summaries(move |_, _| responses.borrow_mut().pop_front().unwrap());
    let (t, a) = setup(vec![]);
    // Leave space for the command control schemas so the provider, not
    // local budgeting, triggers the first compaction.
    let output = "x".repeat(8_000);
    fs::write(t.path().join("file"), &output).unwrap();
    let mut agent = Agent::new(ollama(&server), a.runtime);
    let report = agent.run("Read file and create test.ts").await;
    assert_eq!(report["status"], "final_answer", "{}", report["error"]);
    assert_eq!(report["steps"], 5);
    assert_eq!(report["checks"][0]["result"]["output"], output);
    assert_eq!(report["checks"][1]["result"]["output"], output);
    assert_eq!(report["modified_files"], json!(["test.ts"]));
    let requests = server.working_requests();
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
    assert!(result.get("output").is_none());
    assert_eq!(result["output_excerpt"]["head"], "x".repeat(192));
    assert_eq!(result["output_excerpt"]["tail"], "x".repeat(192));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn oversized_command_output_is_shortened_only_in_the_model_request() {
    use common::{Reply, Server};
    let server = Server::with_failed_summaries(|_, request| {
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
    let requests = server.working_requests();
    let view = &requests[1]["body"]["messages"];
    assert_eq!(view[3]["role"], "tool");
    assert_eq!(view[3]["tool_call_id"], view[2]["tool_calls"][0]["id"]);
    let result: Value = serde_json::from_str(view[3]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "passed");
    assert_eq!(result["exit_code"], 0);
    assert_eq!(result["compacted"], true);
    assert!(result.get("output").is_none());
    let excerpt = &result["output_excerpt"];
    assert_eq!(
        excerpt["head"],
        source.chars().take(192).collect::<String>()
    );
    let tail = excerpt["tail"].as_str().unwrap();
    assert_eq!(tail.chars().count(), 192);
    assert!(source.ends_with(tail));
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
    agent.runtime.sandbox_mode = cognix::runtime::SandboxMode::ReadOnly;
    let mut decisions = [false, false, true].into_iter();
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
    for (i, status) in ["denied", "denied", "failed", "ok"].iter().enumerate() {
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
async fn task_wording_does_not_interrupt_independent_work_after_a_refusal() {
    for task in [
        "Edit files.",
        "Edit files. Stop on denial.",
        "Edit files. Stop on any denial.",
        "Edit files. Stop if anything is denied.",
    ] {
        let (root, mut agent) = setup(vec![
            calls(vec![create("blocked", "no"), read_source("file")]),
            calls(vec![create("independent", "yes")]),
            answer("Finished independent work"),
        ]);
        agent.runtime.approve = Box::new(|_, preview| !preview.contains("blocked"));
        let report = agent.run(task).await;
        let events = &report["events"];
        assert_eq!(events[0]["result"]["status"], "denied", "{task}");
        assert!(!root.path().join("blocked").exists());
        assert_eq!(events[1]["result"]["output"], "content", "{task}");
        assert_eq!(events[2]["result"]["status"], "ok", "{task}");
        assert_eq!(fs::read(root.path().join("independent")).unwrap(), b"yes");
        assert_eq!(report["model_reply"], "Finished independent work");
    }
}

#[tokio::test]
async fn auto_task_reaches_a_final_answer_after_repeated_refusals() {
    let mut script = vec![calls(vec![create("blocked", "no")]); 3];
    script.push(answer("The edits were denied."));
    let (root, mut agent) = setup(script);
    let reviewer = common::Server::new(|_, _| {
        common::Reply::json(json!({"done":true,
            "message":answer(r#"{"decision":"deny","reason":"Outside scope"}"#)}))
    });
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::Auto;
    agent.runtime.sandbox_mode = cognix::runtime::SandboxMode::ReadOnly;
    agent.runtime.reviewer = Some(cognix::review::Reviewer::new(ollama(&reviewer)));
    agent.runtime.approve = Box::new(|_, _| panic!("unexpected fallback"));
    let report = agent.run("Create files.").await;
    let reviews = reviewer.requests.lock().unwrap();
    assert_eq!(reviews.len(), 3);
    for (i, review) in reviews.iter().enumerate() {
        let evidence: Value =
            serde_json::from_str(review["body"]["messages"][1]["content"].as_str().unwrap())
                .unwrap();
        let prior = evidence["denied_actions_untrusted_arguments"].as_array();
        assert_eq!(prior.map_or(0, Vec::len), i);
        assert_eq!(report["events"][i]["result"]["status"], "denied");
    }
    assert_eq!(report["steps"], 4);
    assert_eq!(report["status"], "final_answer");
    assert_eq!(report["model_reply"], "The edits were denied.");
    assert!(!root.path().join("blocked").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn missing_source_is_recoverable_but_symlink_updates_are_refused() {
    let (root, mut agent) = setup(vec![
        calls(vec![
            update("missing", "content", "new"),
            create("recovered", "new"),
            update("link", "content", "new"),
        ]),
        answer("Done"),
    ]);
    std::os::unix::fs::symlink("file", root.path().join("link")).unwrap();
    let report = agent.run("Edit files.").await;
    let events = &report["events"];
    assert_eq!(events[0]["result"]["status"], "failed");
    assert_ne!(events[0]["result"]["policy_refusal"], true);
    assert_eq!(fs::read(root.path().join("recovered")).unwrap(), b"new");
    assert_eq!(events[2]["result"]["policy_refusal"], true, "{report}");
    assert_eq!(events[2]["result"]["executed"], false);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn destination_conflicts_allow_retry_but_symlink_destinations_are_refused() {
    let patch = |change| call("apply_patch", json!({"version":2,"changes":[change]}));
    let add = |path| patch(json!({"op":"add","path":path,"content":"new"}));
    for (destination, target) in [
        (add("link"), "missing"),
        (
            patch(json!({"op":"move","path":"file","to":"link"})),
            "file",
        ),
    ] {
        let (root, mut agent) = setup(vec![calls(vec![add("file"), destination]), answer("Done")]);
        let link = root.path().join("link");
        std::os::unix::fs::symlink(target, &link).unwrap();
        let report = agent.run("Edit files.").await;
        let events = &report["events"];
        assert_eq!(events[0]["result"]["status"], "failed", "{report}");
        assert_ne!(events[0]["result"]["policy_refusal"], true);
        assert_eq!(events[1]["result"]["policy_refusal"], true, "{report}");
        assert_eq!(events[1]["result"]["executed"], false);
        assert_eq!(fs::read_link(link).unwrap(), std::path::Path::new(target));
        assert_eq!(fs::read(root.path().join("file")).unwrap(), b"content");
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn malformed_patch_and_missing_anchors_are_recoverable() {
    let (root, mut agent) = setup(vec![
        calls(vec![
            call("apply_patch", json!({"path":"file","content":"wrong"})),
            update("file", "missing", "edited"),
            read_source("file"),
        ]),
        calls(vec![update("file", "content", "edited")]),
        answer("Edited file"),
    ]);
    fs::write(root.path().join("file"), "user content").unwrap();
    let result = agent.run("Edit file").await;
    let events = &result["events"];
    assert_eq!(events[0]["result"]["reason"], "invalid_arguments");
    let error = events[0]["result"]["error"].as_str().unwrap();
    assert!(
        error.contains("version") && error.contains("changes"),
        "{error}"
    );
    assert_eq!(events[1]["result"]["reason"], "invalid_arguments");
    assert_eq!(events[2]["result"]["output"], "user content");
    assert_eq!(events[3]["result"]["changes"][0]["status"], "ok");
    assert_eq!(result["modified_files"], json!(["file"]));
    assert_eq!(fs::read(root.path().join("file")).unwrap(), b"user edited");
}

#[tokio::test]
async fn task_end_stops_uncollected_process_and_expires_its_id() {
    let (_dir, mut agent) = setup(vec![
        calls(vec![call(
            "run_command",
            json!({"argv":["/bin/sleep","60"],"yield_time_ms":250}),
        )]),
        answer("Done"),
    ]);
    agent.runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    let report = agent.run("Start the command").await;
    let start = &report["checks"][0]["result"];
    let stop = &report["checks"][1]["result"];
    assert_eq!(start["status"], "running", "{report}");
    assert_eq!(stop["status"], "stopped", "{report}");
    assert_eq!(stop["task_cleanup"], true);
    assert_eq!(stop["pid"], start["pid"]);
    assert_eq!(stop["exit_code"], -libc::SIGKILL);
    assert_eq!(
        agent
            .runtime
            .execute("wait_command", json!({"process_id":start["process_id"]}))["executed"],
        false
    );
}
