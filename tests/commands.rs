#[cfg(not(target_os = "macos"))]
use cognix::commands::sandbox_argv;
#[cfg(target_os = "macos")]
mod common;
use cognix::{
    Cancellation,
    commands::{parse_command, run},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};
fn execute(
    root: &Path,
    code: &str,
    cancel: &Cancellation,
    timeout: Duration,
    limit: usize,
) -> Value {
    run(
        &root.canonicalize().unwrap(),
        &["/opt/homebrew/bin/python3".into(), "-c".into(), code.into()],
        cancel,
        timeout,
        limit,
    )
    .unwrap()
}
#[test]
fn invalid_command_policy() {
    for s in [
        "[]",
        "{}",
        "[2]",
        "[\"cognix-test-missing-command\"]",
        "[\"./cat\"]",
        "[\"/missing\"]",
        "[\"/bin/sh\",\"\"]",
    ] {
        assert!(parse_command(s).is_err(), "{s}");
    }
    assert_eq!(
        parse_command("[\"/bin/sh\",\"-c\",\"echo x\"]").unwrap(),
        vec!["/bin/sh", "-c", "echo x"]
    );
    assert_eq!(
        parse_command("[\"cat\",\"main.py\"]").unwrap(),
        ["cat", "main.py"]
    );
}
#[cfg(not(target_os = "macos"))]
#[test]
fn unsupported_fails_closed() {
    assert!(
        sandbox_argv(
            Path::new("/project"),
            Path::new("/scratch"),
            &["/bin/true".into()]
        )
        .is_err()
    );
    let root = tempfile::tempdir().unwrap();
    let mut runtime =
        cognix::runtime::Runtime::new(root.path(), Box::new(|_, _| true), Cancellation::default())
            .unwrap();
    let result = runtime.execute("run_command", json!({"argv":["touch","marker"]}));
    assert_eq!(result["executed"], false);
    assert!(!root.path().join("marker").exists());
}
#[cfg(target_os = "macos")]
#[test]
fn real_sandbox_isolation_and_environment() {
    let t = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret");
    fs::write(&secret, "private").unwrap();
    std::os::unix::fs::symlink(&secret, t.path().join("link")).unwrap();
    fs::create_dir(t.path().join(".git")).unwrap();
    fs::write(t.path().join(".git/config"), "metadata").unwrap();
    fs::create_dir_all(t.path().join("dep/.git")).unwrap();
    fs::write(t.path().join("dep/.git/config"), "nested").unwrap();
    let cancel = Cancellation::default();
    let exec = |code: &str| execute(t.path(), code, &cancel, Duration::from_secs(5), 16384);
    assert_eq!(exec("print('yes')")["output"], "yes\n");
    assert_eq!(exec("raise SystemExit(3)")["exit_code"], 3);
    let read = exec(&format!(
        "print(open({}).read(), open('link').read(), open('.git/config').read(), open('dep/.git/config').read())",
        json!(secret)
    ));
    assert_eq!(
        read["output"], "private private metadata nested\n",
        "{read}"
    );
    for code in [
        "open('created','w').write('bad')".into(),
        format!("open({},'w').write('bad')", json!(secret)),
        "import socket; socket.create_connection(('127.0.0.1',11434),timeout=1)".into(),
        "open('.git/config','w')".into(),
        "open('dep/.git/config','w')".into(),
        "import os;os.fork()".into(),
        "import subprocess;subprocess.run(['/usr/bin/true'],check=True)".into(),
    ] {
        let r = exec(&code);
        assert_eq!(r["status"], "failed", "{code}: {r}");
        assert_eq!(r["executed"], true);
    }
    assert_eq!(fs::read_to_string(secret).unwrap(), "private");
    assert!(!t.path().join("created").exists());
    let result = exec(
        r#"
import os, tempfile
assert os.environ['npm_config_update_notifier'] == 'false'
assert set(os.environ) <= set('''
    PATH HOME TMPDIR TMP TEMP LANG PYTHONDONTWRITEBYTECODE PYTHONNOUSERSITE
    GIT_CONFIG_NOSYSTEM GIT_CONFIG_GLOBAL GIT_TERMINAL_PROMPT LC_CTYPE
    npm_config_update_notifier
'''.split())
with tempfile.TemporaryFile() as f:
    f.write(b'ok')
print('scratch')
"#,
    );
    assert_eq!(result["status"], "passed", "{result}");
}
#[cfg(target_os = "macos")]
#[test]
fn time_output_and_closed_pipe_limits() {
    let t = tempfile::tempdir().unwrap();
    for code in [
        "import time;time.sleep(20)",
        "import os,time;os.close(1);os.close(2);time.sleep(20)",
    ] {
        let start = Instant::now();
        let r = execute(
            t.path(),
            code,
            &Cancellation::default(),
            Duration::from_millis(200),
            16384,
        );
        assert_eq!(r["status"], "limit_reached", "{r}");
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(r["executed"], true);
    }
    let r = execute(
        t.path(),
        "print('x'*100000)",
        &Cancellation::default(),
        Duration::from_secs(5),
        100,
    );
    assert_eq!(r["status"], "limit_reached");
    assert!(r["output"].as_str().unwrap().len() <= 100);
    let r = execute(
        t.path(),
        "import os;os.write(1,bytes([255])*1000)",
        &Cancellation::default(),
        Duration::from_secs(5),
        100,
    );
    assert_eq!(r["status"], "limit_reached");
    assert!(r["output"].as_str().unwrap().len() <= 100);
}
#[cfg(target_os = "macos")]
#[test]
fn cancellation_reaps_and_preserves_launch_evidence() {
    let t = tempfile::tempdir().unwrap();
    let cancel = Cancellation::default();
    let timer = cancel.clone();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        timer.cancel();
    });
    let r = execute(
        t.path(),
        "import time;time.sleep(20)",
        &cancel,
        Duration::from_secs(10),
        16384,
    );
    worker.join().unwrap();
    assert_eq!(r["status"], "canceled");
    assert_eq!(r["executed"], true);
    assert_eq!(r["exit_code"], -libc::SIGKILL);
    assert_eq!(
        unsafe { libc::kill(r["pid"].as_i64().unwrap() as i32, 0) },
        -1
    );
    let r = execute(
        t.path(),
        "raise Exception('should not launch')",
        &cancel,
        Duration::from_secs(5),
        16384,
    );
    assert_eq!(r, json!({"status":"canceled","executed":false}));
}

#[cfg(target_os = "macos")]
#[test]
fn only_workspace_write_can_write_under_tmp() {
    use cognix::runtime::{Runtime, SandboxMode};

    let project = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let path = tmp.path().join("probe");
    let mut runtime = Runtime::new(
        project.path(),
        Box::new(|_, _| true),
        Cancellation::default(),
    )
    .unwrap();
    let result = runtime.execute(
        "run_command",
        json!({"argv":["/bin/sh", "-c", r#"printf x > "$1" && cat "$1" && rm "$1""#, "sh", path]}),
    );
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(result["output"], "x");
    assert!(!path.try_exists().unwrap());

    runtime.sandbox_mode = SandboxMode::ReadOnly;
    let result = runtime.execute(
        "run_command",
        json!({"argv":["/bin/sh", "-c", r#"printf x > "$1""#, "sh", path]}),
    );
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["executed"], true);
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("Operation not permitted"),
        "{result}"
    );
    assert!(!path.try_exists().unwrap());
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_write_runs_build_children_and_enforces_file_and_network_boundaries() {
    use cognix::runtime::{Runtime, SandboxMode};
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().canonicalize().unwrap().join("secret");
    let nonexistent = outside.path().canonicalize().unwrap().join("new");
    fs::write(&secret, "private").unwrap();
    fs::create_dir(project.path().join(".git")).unwrap();
    std::os::unix::fs::symlink(&secret, project.path().join("outside-link")).unwrap();
    fs::write(
        project.path().join("verify.sh"),
        "set -e\n/bin/mkdir -p build\n/bin/echo built > build/result\n/bin/cat build/result\n",
    )
    .unwrap();
    let mut runtime = Runtime::new(
        project.path(),
        Box::new(|_, _| true),
        Cancellation::default(),
    )
    .unwrap();
    let build = json!({"argv":["/bin/bash","verify.sh"]});
    let result = runtime.execute("run_command", build);
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(
        fs::read_to_string(project.path().join("build/result")).unwrap(),
        "built\n"
    );

    let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    endpoint.set_nonblocking(true).unwrap();
    let probe = r#"
import os, sys
pid = os.posix_spawn(sys.executable, [sys.executable, '-c', sys.argv[1]], os.environ)
_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 1
"#;
    let read = runtime.execute("run_command", json!({"argv":["cat",secret,"outside-link"]}));
    assert_eq!(read["status"], "passed", "{read}");
    assert_eq!(read["output"], "privateprivate");
    for code in [
        format!("open({},'w').write('bad')", json!(secret)),
        format!("open({},'w').write('bad')", json!(nonexistent)),
        format!("import os; os.link({}, 'outside-hardlink')", json!(secret)),
        "open('outside-link','w').write('bad')".into(),
        "open('.git/config','w').write('bad')".into(),
        "import os; os.rename('.git','metadata')".into(),
        format!(
            "import socket; socket.create_connection(('127.0.0.1',{}), timeout=1)",
            endpoint.local_addr().unwrap().port()
        ),
    ] {
        let result = runtime.execute(
            "run_command",
            json!({"argv":[common::FRAMEWORK_PYTHON,"-c",probe,code]}),
        );
        assert_eq!(result["status"], "passed", "{code} {result}");
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("PermissionError:"),
            "{code} {result}"
        );
    }
    assert!(endpoint.accept().is_err());
    assert_eq!(fs::read_to_string(secret).unwrap(), "private");
    assert!(!nonexistent.exists());
    assert!(project.path().join(".git").is_dir());
    assert!(!project.path().join(".git/config").exists());

    runtime.sandbox_mode = SandboxMode::ReadOnly;
    let result = runtime.execute(
        "run_command",
        json!({"argv":["/bin/mkdir","readonly-output"]}),
    );
    assert_eq!(result["status"], "failed", "{result}");
    assert!(!project.path().join("readonly-output").exists());
}

#[cfg(target_os = "macos")]
fn workspace_command(root: &Path, argv: Value, timeout_secs: u64) -> Value {
    use cognix::runtime::Runtime;

    let mut runtime = Runtime::new(root, Box::new(|_, _| true), Cancellation::default()).unwrap();
    runtime.timeout = Duration::from_secs(timeout_secs);
    runtime.execute("run_command", json!({"argv": argv}))
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_protects_only_the_project_root_git_metadata() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("project [1]+");
    for name in [".git", ".GIT"] {
        fs::create_dir_all(root.join(name)).unwrap();
        fs::write(root.join(name).join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }
    let script = r#"
import os, subprocess
from pathlib import Path
for directory in (Path('build/_deps/dep'), Path(os.environ['TMPDIR']) / 'dep'):
    subprocess.run(['git', 'init', '-q', directory], check=True)
    metadata = directory / '.git'
    assert (metadata / 'HEAD').read_text().startswith('ref: ')
    (metadata / 'note').write_text('ok')
    assert (metadata / 'note').read_text() == 'ok'
Path('.gitignore').write_text('build/')
for metadata in (Path('.git'), Path('.GIT')):
    head = metadata / 'HEAD'
    assert head.read_text() == 'ref: refs/heads/main\n'
    for operation in ((metadata / 'new').touch, lambda: head.write_text('bad'), head.unlink):
        try:
            operation()
        except PermissionError:
            continue
        raise AssertionError((metadata, operation))
"#;
    let result = workspace_command(&root, json!([common::FRAMEWORK_PYTHON, "-c", script]), 10);
    assert_eq!(result["status"], "passed", "{result}");
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_creates_python_venv_with_pip() {
    let project = tempfile::tempdir_in("/private/tmp").unwrap();
    let result = workspace_command(
        project.path(),
        json!(["python3", "-m", "venv", ".venv"]),
        30,
    );
    assert_eq!(result["status"], "passed", "{result}");
    assert!(project.path().join(".venv/bin/pip").is_file());
    let pip = workspace_command(
        project.path(),
        json!([".venv/bin/python", "-m", "pip", "--version"]),
        10,
    );
    assert_eq!(pip["status"], "passed", "{pip}");
    assert!(pip["output"].as_str().unwrap().contains(".venv/"), "{pip}");
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_runs_homebrew_node_and_offline_npm_scripts() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::write(
        root.join("hello.js"),
        r#"
const assert = require('node:assert/strict');
assert.equal(process.env.OPENSSL_CONF, undefined);
assert.equal(process.env.npm_config_update_notifier, 'false');
console.log('hello from Node');
"#,
    )
    .unwrap();
    fs::write(
        root.join("package.json"),
        r#"{"scripts":{"check":"node hello.js"}}"#,
    )
    .unwrap();
    for (argv, expected) in [
        (
            json!(["node", "-p", "process.version"]),
            r"^v\d+\.\d+\.\d+$",
        ),
        (json!(["node", "hello.js"]), "^hello from Node$"),
        (json!(["npm", "--version"]), r"^\d+\.\d+\.\d+$"),
        (json!(["npm", "run", "check"]), "(?m)^hello from Node$"),
    ] {
        let result = workspace_command(root, argv.clone(), 10);
        assert_eq!(result["status"], "passed", "{argv} {result}");
        assert_eq!(result["exit_code"], 0, "{argv} {result}");
        assert!(result.get("network_requests").is_none(), "{result}");
        let output = result["output"].as_str().unwrap().trim();
        assert!(
            regex::Regex::new(expected).unwrap().is_match(output),
            "{argv} {result}"
        );
    }
    assert!(!root.join(".npmrc").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_signals_reach_children_without_network_access() {
    let project = tempfile::tempdir().unwrap();
    let probe = r#"
import os, signal, subprocess
for sig in (signal.SIGTERM, signal.SIGKILL):
    child = subprocess.Popen(['/bin/sleep', '10'])
    os.kill(child.pid, sig)
    assert child.wait(timeout=2) == -sig, (sig, child.returncode)
"#;
    let result = workspace_command(
        project.path(),
        json!([common::FRAMEWORK_PYTHON, "-c", probe]),
        5,
    );
    assert_eq!(result["status"], "passed", "{result}");
    assert!(result.get("local_dev").is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_signals_cannot_reach_host_or_another_command() {
    use common::FRAMEWORK_PYTHON;
    use std::{
        process::{Command, Stdio},
        thread,
    };

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    // Both targets must live until released by the test and then exit normally.
    let mut host = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let target = r#"
import os, time
from pathlib import Path
Path('pid.tmp').write_text(str(os.getpid()))
os.rename('pid.tmp', 'peer.pid')
while not Path('done').exists():
    time.sleep(.01)
"#;
    let probe = r#"
import errno, os, signal, sys, time
from pathlib import Path
while not Path('peer.pid').exists():
    time.sleep(.01)
for pid in (int(sys.argv[1]), int(Path('peer.pid').read_text())):
    assert pid > 1
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.kill(pid, sig)
        except PermissionError as e:
            assert e.errno == errno.EPERM, e
        else:
            raise AssertionError(f'unexpected {sig.name} to {pid}')
"#;
    let (sender, peer) = thread::scope(|scope| {
        let peer =
            scope.spawn(|| workspace_command(root, json!([FRAMEWORK_PYTHON, "-c", target]), 10));
        let argv = json!([FRAMEWORK_PYTHON, "-c", probe, host.id().to_string()]);
        let sender = workspace_command(root, argv, 5);
        fs::write(root.join("done"), "").unwrap();
        (sender, peer.join().unwrap())
    });
    let host_status = host.wait().unwrap();
    assert_eq!(sender["status"], "passed", "{sender}");
    assert_eq!(peer["status"], "passed", "{peer}");
    assert!(host_status.success(), "{host_status}");
}

#[cfg(target_os = "macos")]
#[test]
fn fixed_inspection_bypasses_approval_but_options_and_hard_policy_do_not() {
    use cognix::runtime::Runtime;
    let project = tempfile::tempdir().unwrap();
    let mut runtime = Runtime::new(
        project.path(),
        Box::new(|_, _| false),
        Cancellation::default(),
    )
    .unwrap();
    assert_eq!(
        runtime.execute("run_command", json!({"argv":["ls"]}))["status"],
        "passed"
    );
    assert_eq!(
        runtime.execute("run_command", json!({"argv":["ls","-l"]}))["status"],
        "denied"
    );
    runtime.allowed_commands = vec![vec!["cat".into(), "file".into()]];
    assert_eq!(
        runtime.execute("run_command", json!({"argv":["ls"]}))["status"],
        "not_run"
    );
}

#[test]
fn full_access_requires_opt_in_and_uses_the_project_executable() {
    use cognix::runtime::{ApprovalMode, Runtime};
    use std::os::unix::fs::PermissionsExt;

    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let destination = outside.path().join("full-access-only");
    let program = project.path().join("local-script");
    fs::write(&program, "#!/bin/sh\nprintf confirmed > \"$1\"\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut runtime = Runtime::new(
        project.path(),
        Box::new(|_, _| panic!("unexpected approval")),
        Cancellation::default(),
    )
    .unwrap();
    runtime.allowed_commands = vec![vec!["/usr/bin/true".into()]];
    let args = json!({"argv":["./local-script",destination]});
    assert_eq!(
        runtime.execute("run_command", args.clone())["status"],
        "not_run"
    );
    assert!(!destination.exists());
    let escalated = json!({"argv":args["argv"],"sandbox_permissions":"require_escalated",
                           "justification":"Write the fixture outside the project"});
    assert_eq!(
        runtime.execute("run_command", escalated.clone())["policy_refusal"],
        true
    );
    runtime.approval_mode = ApprovalMode::FullAccess;
    assert_eq!(
        runtime.execute("run_command", escalated)["status"],
        "passed"
    );
    let result = runtime.execute("run_command", args);
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(fs::read_to_string(destination).unwrap(), "confirmed");
}

#[test]
fn escalation_validates_scope_before_approval_even_for_pwd() {
    let project = tempfile::tempdir().unwrap();
    let mut runtime = cognix::runtime::Runtime::new(
        project.path(),
        Box::new(|_, _| panic!("invalid request reached approval")),
        Cancellation::default(),
    )
    .unwrap();
    let mut args = json!({"argv":["/bin/pwd"],"sandbox_permissions":"require_escalated"});
    for invalid in [None, Some(json!("  ")), Some(json!(false))] {
        if let Some(value) = invalid {
            args["justification"] = value;
        }
        let result = runtime.execute("run_command", args.clone());
        assert_eq!(result["executed"], false);
        assert!(result["error"].as_str().unwrap().contains("justification"));
    }
    args["justification"] = json!("Verify the working directory");
    for (key, value) in [
        ("sandbox_permissions", json!("always")),
        ("http_get", json!(true)),
        ("network_scope", json!("session")),
        ("tcp_relay", json!("example.org:443")),
        ("local_http", json!({"path":"/","expect":"ok"})),
    ] {
        let mut invalid = args.clone();
        invalid[key] = value;
        let result = runtime.execute("run_command", invalid);
        assert_eq!(result["executed"], false);
        assert!(result["error"].as_str().unwrap().contains(key), "{result}");
    }
    runtime.sandbox_mode = cognix::runtime::SandboxMode::ReadOnly;
    runtime.approve = Box::new(|_, _| false);
    let denied = runtime.execute("run_command", args);
    assert_eq!(denied["escalation_decision"], "deny");
    assert_eq!(denied["executed"], false);
    assert!(
        denied["error"]
            .as_str()
            .unwrap()
            .contains("Manual confirmation")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn escalation_leaves_workspace_sandbox_in_force_for_the_next_launch() {
    let project = tempfile::tempdir().unwrap();
    fs::create_dir(project.path().join(".git")).unwrap();
    let mut runtime = cognix::runtime::Runtime::new(
        project.path(),
        Box::new(|_, _| true),
        Cancellation::default(),
    )
    .unwrap();
    runtime.local_dev = Some("session".parse().unwrap());
    let argv = json!(["/bin/sh", "-c", "printf x >> .git/marker"]);
    let ordinary = runtime.execute("run_command", json!({"argv":argv}));
    assert_eq!(ordinary["status"], "failed", "{ordinary}");
    let marker = project.path().join(".git/marker");
    assert!(!marker.exists());
    let escalated = runtime.execute(
        "run_command",
        json!({"argv":argv,
        "sandbox_permissions":"require_escalated","justification":"Test the protected write"}),
    );
    assert_eq!(escalated["status"], "passed", "{escalated}");
    assert_eq!(escalated["escalation_decision"], "allow");
    assert!(escalated["local_dev"].is_null());
    let next = runtime.execute(
        "run_command",
        json!({"argv":argv,"sandbox_permissions":"use_default"}),
    );
    assert_eq!(next["status"], "failed", "{next}");
    assert_eq!(fs::read(marker).unwrap(), b"x");
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_reads_project_and_creates_virtual_environment() {
    let project = tempfile::tempdir().unwrap();
    check_workspace_project(project.path());
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires a TCC-protected Documents directory and terminal access"]
fn workspace_reads_documents_and_creates_virtual_environment() {
    let documents = Path::new(&std::env::var_os("HOME").unwrap()).join("Documents");
    let project = tempfile::Builder::new()
        .prefix("cognix-probe-")
        .tempdir_in(documents)
        .unwrap();
    check_workspace_project(project.path());
}

#[cfg(target_os = "macos")]
fn check_workspace_project(project: &Path) {
    let root = project.canonicalize().unwrap();
    fs::write(root.join("a.txt"), "hi\n").unwrap();
    let run = |argv: Value| {
        let result = workspace_command(&root, argv.clone(), 30);
        println!(
            "{argv} exit {}\n{}",
            result["exit_code"],
            result["output"].as_str().unwrap_or_default()
        );
        assert_eq!(result["status"], "passed", "{result}");
        result["output"].as_str().unwrap().to_owned()
    };
    assert!(run(json!(["ls", "-la"])).contains("a.txt"));
    assert_eq!(run(json!(["pwd"])).trim_end(), root.to_str().unwrap());
    assert_eq!(run(json!(["cat", "a.txt"])), "hi\n");
    let probe = "import os;print(os.getppid(),os.getpid()==os.getpgrp(),os.getcwd())";
    assert_eq!(
        run(json!([common::FRAMEWORK_PYTHON, "-c", probe])),
        format!("{} True {}\n", std::process::id(), root.display())
    );
    run(json!(["python3", "-m", "venv", "--without-pip", ".venv"]));
    assert!(root.join(".venv/pyvenv.cfg").is_file());
    assert!(root.join(".venv/bin/python").is_file());
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_cleanup_stops_double_forked_writers_after_exit_and_cancellation() {
    use cognix::runtime::Runtime;

    let code = r#"
import os, sys, time
from pathlib import Path

group = os.getpgrp()
for name in ('first', 'second'):
    pid = os.fork()
    if pid == 0:
        if os.fork() != 0:
            os._exit(0)
        # Reparent before signaling readiness, keeping stdout and stderr open.
        while os.getppid() != 1:
            time.sleep(0.005)
        assert os.getpgrp() == group
        with open(name + '.writes', 'wb', buffering=0) as output:
            output.write(b'x')
            Path(name).touch()
            for _ in range(300):
                time.sleep(0.01)
                output.write(b'x')
        os._exit(0)
    assert os.waitpid(pid, 0)[1] == 0
deadline = time.monotonic() + 3
while not all(Path(name).is_file() for name in ('first', 'second')):
    assert time.monotonic() < deadline
    time.sleep(0.005)
if sys.argv[1] == 'wait':
    time.sleep(5)
print('parent stdout', flush=True)
print('x' * 8192, file=sys.stderr, flush=True)
sys.exit(23)
"#;
    for (action, status, exit_code) in
        [("exit", "failed", 23), ("wait", "canceled", -libc::SIGKILL)]
    {
        let project = tempfile::tempdir().unwrap();
        let cancel = Cancellation::default();
        let mut runtime =
            Runtime::new(project.path(), Box::new(|_, _| true), cancel.clone()).unwrap();
        runtime.timeout = Duration::from_secs(2);
        let root = project.path().to_owned();
        let timer = (action == "wait").then(|| {
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(2);
                let started = || {
                    ["first", "second"]
                        .iter()
                        .all(|name| root.join(name).is_file())
                };
                while !started() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                cancel.cancel();
                assert!(
                    started(),
                    "double-forked children did not start before cancellation"
                );
            })
        });
        let result = runtime.execute(
            "run_command",
            json!({"argv":[common::FRAMEWORK_PYTHON,"-c",code,action]}),
        );
        if let Some(timer) = timer {
            timer.join().unwrap();
        }
        assert_eq!(result["status"], status, "{result}");
        assert_eq!(result["executed"], true);
        assert_eq!(result["exit_code"], exit_code);
        if action == "exit" {
            assert_eq!(
                result["output"],
                format!("parent stdout\n{}\n", "x".repeat(8192))
            );
        }
        let lengths = || {
            ["first.writes", "second.writes"]
                .map(|name| fs::metadata(project.path().join(name)).unwrap().len())
        };
        let at_return = lengths();
        assert!(at_return.iter().all(|&len| len < 301));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(lengths(), at_return);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn workspace_proxy_and_tcp_relay_reject_foreign_and_detached_clients() {
    use cognix::runtime::Runtime;
    use std::{
        io::{Read, Write},
        net::TcpStream,
        thread,
    };

    let project = tempfile::tempdir().unwrap();
    let root = project.path().to_owned();
    let outsider = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !root.join("ready").exists() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        for port in fs::read_to_string(root.join("ports")).unwrap().lines() {
            let mut stream =
                TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let _ = stream
                .write_all(b"CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n");
            match stream.read(&mut [0]) {
                Ok(0) => (),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
                other => panic!("foreign client received a response: {other:?}"),
            }
        }
        fs::write(root.join("done"), "").unwrap();
    });
    let script = r#"
import os, socket, sys, time, urllib.parse
from pathlib import Path
ports = [urllib.parse.urlsplit(os.environ['HTTP_PROXY']).port, int(os.environ['COGNIX_TCP_PORT'])]
if len(sys.argv) > 1:
    assert os.getpgrp() != int(sys.argv[1])
    for port in ports:
        with socket.create_connection(('127.0.0.1', port), timeout=2) as s:
            try:
                s.sendall(b'CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n\r\n')
                assert s.recv(1) == b''
            except (ConnectionResetError, BrokenPipeError):
                pass
else:
    Path('ports').write_text('\n'.join(map(str, ports)))
    Path('ready').touch()
    for flags in ({'setsid': True}, {'setpgroup': 0}):
        pid = os.posix_spawn(sys.executable, [sys.executable, 'client.py', str(os.getpgrp())], os.environ, **flags)
        assert os.waitpid(pid, 0)[1] == 0
    while not Path('done').exists():
        time.sleep(.005)
"#;
    fs::write(project.path().join("client.py"), script).unwrap();
    let mut runtime = Runtime::new(
        project.path(),
        Box::new(|kind, _| kind != "network"),
        Cancellation::default(),
    )
    .unwrap();
    let result = runtime.execute(
        "run_command",
        json!({"argv":[common::FRAMEWORK_PYTHON,"client.py"],"tcp_relay":"example.test:443"}),
    );
    outsider.join().unwrap();
    assert_eq!(result["status"], "passed", "{result}");
    assert!(
        result["network_requests"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "{result}"
    );
}
