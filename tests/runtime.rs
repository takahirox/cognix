use cognix::{Cancellation, runtime::Runtime};
use serde_json::{Value, json};
use std::{cell::RefCell, fs, os::unix::fs::symlink, rc::Rc};

fn setup() -> (tempfile::TempDir, Runtime) {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("main.py"),
        "# user note\ndef divide(a, b):\n    return a / b\n",
    )
    .unwrap();
    let runtime =
        Runtime::new(temp.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    (temp, runtime)
}

#[test]
fn complete_key_at_truncation_cut_is_hidden_even_when_it_ends_in_its_own_prefix() {
    let (project, mut runtime) = setup();
    runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    runtime.set_brave_api_keys(Some("sample123s".into()), None);
    fs::write(
        project.path().join("keys"),
        format!("sample123s{}", ".".repeat(50)),
    )
    .unwrap();
    runtime.output_limit = 25;
    let result = runtime.execute("run_command", json!({"argv":["/bin/cat","keys"]}));
    assert_eq!(result["output"], "[REDACTED]\n…\n..........");
    assert_eq!(result["omitted_bytes"], 40);
    assert_eq!(runtime.events[0]["result"], result);
}

#[test]
fn command_output_limit_hides_partial_brave_keys_in_results_and_events() {
    let (project, mut runtime) = setup();
    runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    runtime.set_brave_api_keys(Some("token-extended".into()), Some("token".into()));
    fs::write(
        project.path().join("keys"),
        "token token-extended token-extended",
    )
    .unwrap();
    runtime.output_limit = "token token-extended token-ext".len();
    let result = runtime.execute("run_command", json!({"argv":["/bin/cat","keys"]}));
    assert_eq!(result["status"], "passed");
    assert_eq!(result["truncated"], true);
    let output = result["output"].as_str().unwrap();
    assert!(
        output.starts_with("* *\n…\n") && output.ends_with("************"),
        "{result}"
    );
    assert_eq!(runtime.events[0]["result"], result);
}

fn update(path: &str, old: &str, new: &str) -> Value {
    json!({"version":2,"changes":[{"op":"update","path":path,"edits":[{"old_text":old,"new_text":new}]}]})
}

fn edit(r: &mut Runtime) -> Value {
    let args = update("main.py", "return a / b", "return a / b if b else None");
    r.execute("apply_patch", args)
}

#[test]
fn consecutive_updates_match_current_content_and_reject_bad_anchors() {
    let (t, mut r) = setup();
    let path = "main.py";
    for (old, new) in [("return a / b", "return a + b"), ("a + b", "a + a")] {
        let result = r.execute("apply_patch", update(path, old, new));
        assert_eq!(result["status"], "ok", "{result}");
    }
    let expected = "# user note\ndef divide(a, b):\n    return a + a\n";
    r.approve = Box::new(|_, _| panic!("Invalid anchors must fail before approval"));
    for (old, detail) in [("a + b", "absent"), ("a", "exactly once")] {
        let result = r.execute("apply_patch", update(path, old, "other"));
        assert_eq!(result["reason"], "invalid_arguments", "{result}");
        assert!(result["error"].as_str().unwrap().contains(detail));
        assert_eq!(result["executed"], false);
    }
    assert_eq!(fs::read_to_string(t.path().join(path)).unwrap(), expected);
}

#[test]
fn preview_and_unrelated_changes() {
    let (t, mut r) = setup();
    fs::write(t.path().join("unrelated"), "uncommitted").unwrap();
    let path = t.path().join("main.py");
    r.approve = Box::new(move |kind, preview| {
        assert_eq!(kind, "patch");
        assert!(preview.contains("-    return a / b"));
        assert!(!fs::read_to_string(&path).unwrap().contains("if b"));
        true
    });
    assert_eq!(edit(&mut r)["status"], "ok");
    assert!(
        fs::read_to_string(t.path().join("main.py"))
            .unwrap()
            .starts_with("# user note")
    );
    assert_eq!(
        fs::read_to_string(t.path().join("unrelated")).unwrap(),
        "uncommitted"
    );
    assert!(r.modified.contains("main.py"));
}
#[test]
fn denial_and_cancellation_at_approval() {
    let (t, mut r) = setup();
    let original = fs::read(t.path().join("main.py")).unwrap();
    r.approve = Box::new(|_, _| false);
    assert_eq!(edit(&mut r)["status"], "denied");
    let cancel = r.cancel.clone();
    r.approve = Box::new(move |_, _| {
        cancel.cancel();
        true
    });
    assert_eq!(edit(&mut r)["status"], "canceled");
    assert_eq!(fs::read(t.path().join("main.py")).unwrap(), original);
    assert!(r.modified.is_empty());
}
#[test]
fn concurrent_edit_and_parent_swap_are_preserved() {
    let (t, mut r) = setup();
    let path = t.path().join("main.py");
    r.approve = Box::new(move |_, _| {
        fs::write(&path, "new user content").unwrap();
        true
    });
    assert_eq!(edit(&mut r)["status"], "failed");
    assert_eq!(
        fs::read_to_string(t.path().join("main.py")).unwrap(),
        "new user content"
    );
    fs::create_dir(t.path().join("dir")).unwrap();
    fs::write(t.path().join("dir/file"), "before").unwrap();
    let root = t.path().to_owned();
    r.approve = Box::new(move |_, _| {
        fs::rename(root.join("dir"), root.join("old")).unwrap();
        symlink(root.join("old"), root.join("dir")).unwrap();
        true
    });
    let args = update("dir/file", "before", "after");
    assert_eq!(r.execute("apply_patch", args)["status"], "failed");
    assert_eq!(
        fs::read_to_string(t.path().join("old/file")).unwrap(),
        "before"
    );
}
#[test]
fn root_symlink_hardlink_and_git_boundaries() {
    let (t, mut r) = setup();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("secret");
    fs::write(&target, "outside").unwrap();
    symlink(&target, t.path().join("escape")).unwrap();
    symlink(outside.path(), t.path().join("linkdir")).unwrap();
    fs::hard_link(&target, t.path().join("hardlink")).unwrap();
    fs::create_dir(t.path().join(".git")).unwrap();
    fs::write(t.path().join(".git/config"), "outside").unwrap();
    fs::create_dir(t.path().join("nested")).unwrap();
    fs::write(t.path().join("nested/.GiT"), "outside").unwrap();
    let traversal = format!(
        "../{}/secret",
        outside.path().file_name().unwrap().to_str().unwrap()
    );
    r.approve = Box::new(|_, _| panic!("Unsafe path must not reach approval"));
    for p in [
        target.to_str().unwrap(),
        &traversal,
        "a/../../secret",
        "escape",
        "linkdir/secret",
        "hardlink",
        ".git/config",
        ".GIT/config",
        "nested/.GiT",
    ] {
        let result = r.execute("apply_patch", update(p, "x", "y"));
        assert_eq!(result["status"], "failed", "{p}: {result}");
        assert_eq!(result["policy_refusal"], true, "{p}: {result}");
    }
    assert_eq!(fs::read_to_string(target).unwrap(), "outside");
}
#[test]
fn invalid_schema_and_file_types() {
    let (t, mut r) = setup();
    for (n, a) in [
        ("unknown", json!({})),
        ("list_files", json!({"path":"."})),
        ("read_file", json!({"path":"main.py"})),
        (
            "apply_patch",
            json!({"version":2,"changes":[{"op":"add","path":2,"content":"text"}]}),
        ),
        ("run_command", json!({"argv":"sh"})),
        ("run_command", json!({"argv":[]})),
        ("run_command", json!({"argv":["x\0y"]})),
        ("run_command", json!({"argv":vec!["x";65]})),
    ] {
        assert_ne!(r.execute(n, a)["status"], "ok");
    }
    for (name, data, detail) in [
        ("large", vec![b'x'; 65537], "exceeds 64 KiB"),
        ("binary", vec![0], "NUL text"),
        ("bad_utf8", vec![255], "invalid utf-8"),
    ] {
        fs::write(t.path().join(name), data).unwrap();
        let result = r.execute("apply_patch", update(name, "x", "y"));
        assert_eq!(
            result["status"],
            if name == "large" {
                "limit_reached"
            } else {
                "failed"
            }
        );
        assert!(
            result["error"].as_str().unwrap().contains(detail),
            "{result}"
        );
    }
    let fifo = std::ffi::CString::new(t.path().join("fifo").to_str().unwrap()).unwrap();
    unsafe {
        assert_eq!(libc::mkfifo(fifo.as_ptr(), 0o600), 0);
    }
    let result = r.execute("apply_patch", update("fifo", "x", "y"));
    assert_eq!(result["status"], "failed");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("regular single-link source")
    );
    assert!(
        r.execute("apply_patch", update("missing", "x", "y"))["error"]
            .as_str()
            .unwrap()
            .contains("Source file is absent")
    );
}
#[test]
fn exact_command_policy_and_denial() {
    let (_t, mut r) = setup();
    r.allowed_commands = vec![vec!["true".into()]];
    r.approve = Box::new(|_, _| panic!("Commands outside policy must not reach approval"));
    for argv in [json!(["true", "different"]), json!(["/usr/bin/true"])] {
        let result = r.execute("run_command", json!({"argv":argv}));
        assert_eq!(result["status"], "not_run");
        assert!(result["error"].as_str().unwrap().contains("allow-command"));
    }
    r.approve = Box::new(|_, _| false);
    let denied = r.execute("run_command", json!({"argv":["true"]}));
    assert_eq!(denied["executed"], false);
    assert_eq!(
        denied["status"],
        if cfg!(target_os = "macos") {
            "denied"
        } else {
            "not_run"
        }
    );
}

#[cfg(target_os = "macos")]
#[test]
fn missing_or_non_executable_commands_fail_before_review() {
    let (t, mut r) = setup();
    let program = t.path().join("cognix-test-project-program");
    fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
    r.approve = Box::new(|_, _| panic!("Invalid executable must not reach approval"));
    for (executable, hint) in [
        ("cognix-test-missing-command", "PATH"),
        ("./cognix-test-project-program", "execute permission"),
        ("/usr/bin", "not executable"),
        (program.to_str().unwrap(), "not executable"),
    ] {
        let result = r.execute("run_command", json!({"argv":[executable]}));
        assert_eq!(result["status"], "not_run");
        assert_eq!(result["executed"], false);
        assert_ne!(result["policy_refusal"], true);
        assert!(result["error"].as_str().unwrap().contains(hint), "{result}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn approved_python_alias_uses_the_project_virtual_environment() {
    let (t, mut r) = setup();
    // The framework launcher uses a same-process posix_spawn in this profile.
    r.sandbox_mode = cognix::runtime::SandboxMode::ReadOnly;
    let venv = t.path().canonicalize().unwrap().join(".venv");
    fs::create_dir_all(venv.join("bin")).unwrap();
    fs::write(
        venv.join("pyvenv.cfg"),
        "home = /opt/homebrew/bin\ninclude-system-site-packages = false\n",
    )
    .unwrap();
    let python = venv.join("bin/python3");
    symlink("/opt/homebrew/bin/python3", &python).unwrap();
    let argv = vec![
        ".venv/bin/python3".into(),
        "-c".into(),
        "import sys; print(sys.prefix)".into(),
    ];
    r.allowed_commands = vec![argv.clone()];

    let result = r.execute("run_command", json!({"argv":argv}));
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(result["output"], format!("{}\n", venv.display()));
}

#[cfg(target_os = "macos")]
#[test]
fn approval_is_bound_to_the_resolved_executable() {
    use std::os::unix::fs::symlink;

    let (t, mut r) = setup();
    let alias = t.path().join("command");
    symlink("/usr/bin/true", &alias).unwrap();
    let args = json!({"argv":[alias]});
    r.allow_command(&args["argv"].to_string()).unwrap();
    r.approve = Box::new(|_, _| panic!("The resolved argv is outside the submitted allowlist"));
    let result = r.execute("run_command", json!({"argv":["/usr/bin/true"]}));
    assert_eq!(result["status"], "not_run");
    assert!(result["error"].as_str().unwrap().contains("allow-command"));

    let approve = |preview: &str| {
        assert!(
            preview.contains("Resolved executable = \"/usr/bin/true\""),
            "{preview}"
        );
        true
    };
    r.approve = Box::new(move |_, preview| approve(preview));
    let result = r.execute("run_command", args.clone());
    assert_eq!(result["status"], "passed", "{result}");

    r.approve = Box::new(move |_, preview| {
        assert!(approve(preview));
        fs::remove_file(&alias).unwrap();
        symlink("/usr/bin/false", &alias).unwrap();
        true
    });
    let result = r.execute("run_command", args.clone());
    assert_eq!(result["status"], "not_run", "{result}");
    assert_eq!(result["executed"], false);
    r.approve = Box::new(|_, _| panic!("A changed --allow-command target cannot reach review"));
    let changed = r.execute("run_command", args);
    assert_eq!(changed["policy_refusal"], true, "{changed}");
    assert!(
        changed["error"]
            .as_str()
            .unwrap()
            .contains("--allow-command")
    );
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("executable changed")
    );
}

#[test]
fn shared_approval_preserves_previews_and_stopped_result_shapes() {
    let mut tools = vec!["update", "create"];
    if cfg!(target_os = "macos") {
        tools.push("run_command");
    }
    for tool in tools {
        // A canceled callback must stop execution whether it answered yes or no.
        for (answer, interrupt) in [(false, false), (false, true), (true, true)] {
            let t = tempfile::tempdir().unwrap();
            fs::write(t.path().join("file"), "before\n").unwrap();
            let cancel = Cancellation::default();
            let mut r = Runtime::new(t.path(), Box::new(|_, _| true), cancel.clone()).unwrap();
            r.allowed_commands = vec![vec!["/usr/bin/true".into()]];
            let command_preview = format!(
                "argv = [\"/usr/bin/true\"]\nWorking directory = {:?}\nWrites to the live project and private scratch; no direct network or .git access. Child processes inherit the sandbox. Cleanup stops the command’s process group. Detached children may continue running.\nThe command and its grants may continue between calls until exit, stop or task end.\nPublic TCP requires destination approval. TLS clients can use the macOS certificate validation service.",
                r.root
            );
            let (args, expected_kind, expected_preview) = match tool {
                "update" => (
                    update("file", "before", "after"),
                    "patch",
                    "-before\n+after\n",
                ),
                "create" => (
                    json!({"version":2,"changes":[{"op":"add","path":"new","content":"after\n"}]}),
                    "patch",
                    "--- /dev/null\n+++ new\n@@ -0,0 +1 @@\n+after\n",
                ),
                _ => (
                    json!({"argv":["/usr/bin/true"]}),
                    "command",
                    command_preview.as_str(),
                ),
            };
            let expected_preview = expected_preview.to_owned();
            let count = Rc::new(RefCell::new(0));
            let calls = count.clone();
            let root = t.path().to_owned();
            r.approve = Box::new(move |kind, preview| {
                *calls.borrow_mut() += 1;
                assert_eq!(kind, expected_kind);
                if kind == "patch" {
                    assert!(preview.contains(&expected_preview), "{preview}");
                } else {
                    assert_eq!(preview, expected_preview);
                }
                // Preparation must leave neither targets nor staging effects.
                assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
                assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "before\n");
                if interrupt {
                    cancel.cancel();
                }
                answer
            });
            let name = if tool == "run_command" {
                tool
            } else {
                "apply_patch"
            };
            let result = r.execute(name, args.clone());
            assert_eq!(
                result["status"],
                if interrupt { "canceled" } else { "denied" }
            );
            assert_eq!(result["executed"], false);
            if tool != "run_command" {
                assert_eq!(result["changes"][0]["path"], args["changes"][0]["path"]);
                assert_eq!(result["changes"][0]["status"], "not_run");
                assert!(result["plan_sha256"].is_string());
            }
            assert_eq!(*count.borrow(), 1);
            assert!(r.modified.is_empty());
            assert_eq!(fs::read_dir(t.path()).unwrap().count(), 1);
            assert_eq!(r.events.len(), 1);
            assert_eq!(
                r.events.last().unwrap(),
                &json!({"tool":name,"arguments":args,"result":result})
            );
        }
    }
}

#[test]
fn wait_collects_only_new_output_and_preserves_exit_without_restarting() {
    let (dir, mut runtime) = setup();
    runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    runtime.timeout = std::time::Duration::from_millis(150);
    runtime.output_limit = 32;
    let script = r#"
        echo $$ >> launches
        printf 'first%0100000dlast' 0
        while [ ! -e release ]; do sleep 0.02; done
        printf 'second%0100000dend' 0 >&2
        exit 23
    "#;
    let first = runtime.execute(
        "run_command",
        json!({"argv":["/bin/sh","-c",script],"yield_time_ms":500}),
    );
    assert_eq!(first["status"], "running", "{first}");
    assert!(first["exit_code"].is_null());
    let id = first["process_id"].as_u64().unwrap();
    assert_ne!(id, first["pid"].as_u64().unwrap());
    let check = |r: &Value, start: &str, end: &str| {
        let text = r["output"].as_str().unwrap();
        assert!(text.starts_with(start) && text.ends_with(end), "{r}");
        assert_eq!(text.len(), 32);
        assert_eq!(r["omitted_bytes"], 100_009 - 27);
        assert_eq!(r["truncated"], true);
    };
    check(&first, "first", "last");
    let args = json!({"process_id":id});
    for invalid in [
        json!({"process_id":id,"argv":["ls"]}),
        json!({"process_id":id,"yield_time_ms":-1}),
        json!({"process_id":"1"}),
    ] {
        assert_eq!(runtime.execute("wait_command", invalid)["executed"], false);
    }
    fs::write(dir.path().join("release"), "").unwrap();
    let last = runtime.execute("wait_command", args.clone());
    assert_eq!(last["status"], "failed", "{last}");
    assert_eq!(last["exit_code"], 23);
    assert_eq!(last["pid"], first["pid"]);
    assert_eq!(
        fs::read_to_string(dir.path().join("launches")).unwrap(),
        format!("{}\n", first["pid"])
    );
    check(&last, "second", "end");
    for name in ["wait_command", "stop_command"] {
        let result = runtime.execute(name, args.clone());
        assert_eq!(result["executed"], false);
        assert!(result["error"].as_str().unwrap().contains("finished"));
    }
}

#[test]
fn stopping_reaps_only_the_selected_process_and_session_drop_reaps_the_rest() {
    let (_dir, mut runtime) = setup();
    runtime.approval_mode = cognix::runtime::ApprovalMode::FullAccess;
    let launch = json!({"argv":["/bin/sleep","60"],"yield_time_ms":0});
    let a = runtime.execute("run_command", launch.clone());
    let b = runtime.execute("run_command", launch);
    assert_eq!(a["status"], "running", "{a}");
    assert_eq!(b["status"], "running", "{b}");
    let alive = |r: &Value| unsafe { libc::kill(r["pid"].as_i64().unwrap() as i32, 0) == 0 };
    let stopped = runtime.execute("stop_command", json!({"process_id":a["process_id"]}));
    assert_eq!(stopped["status"], "stopped", "{stopped}");
    assert_eq!(stopped["exit_code"], -libc::SIGKILL);
    assert!(!alive(&a) && alive(&b));
    assert!(!runtime.cancel.is_canceled());
    drop(runtime);
    assert!(!alive(&b));
}
