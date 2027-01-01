mod common;
use cognix::terminal;
use common::{Reply, Server, ready};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
fn cli(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_cognix"));
    c.env("HOME", home)
        .env_remove("COGNIX_MODEL")
        .env_remove("COGNIX_OLLAMA_URL")
        .env_remove("BRAVE_SEARCH_API_KEY")
        .env_remove("EXA_API_KEY");
    c
}
fn command(root: &Path, url: &str) -> Command {
    let mut c = cli(root);
    c.args([
        "--root",
        root.to_str().unwrap(),
        "--ollama-url",
        url,
        "--model",
        "fixture:local",
    ]);
    c
}
fn run(c: &mut Command, input: &str) -> std::process::Output {
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn startup_uses_the_configured_model_timeout_for_an_existing_server() {
    let project = tempfile::tempdir().unwrap();
    let server = Server::new(|path, body| {
        let mut reply = ready(path, body);
        if path == "/api/version" {
            reply.delay = Duration::from_millis(1300);
        }
        reply
    });
    let out = run(
        command(project.path(), &server.url).args(["--model-timeout", "5"]),
        "/exit\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("Ollama fixture-1"), "{stdout}");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests[0]["path"], "/api/version");
    assert_eq!(requests[1]["path"], "/api/show");
}

fn tool(name: &str, args: Value) -> Reply {
    Reply::json(
        json!({"done":true,"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":name,"arguments":args}}]}}),
    )
}
fn final_answer() -> Reply {
    Reply::json(
        json!({"done":true,"message":{"role":"assistant","content":"All tests passed!\u{1b}[31m"}}),
    )
}

#[test]
fn task_reaches_a_final_answer_after_repeated_failures_but_exits_unsuccessfully() {
    let project = tempfile::tempdir().unwrap();
    let path = project.path().join("result");
    let step = std::cell::Cell::new(0);
    let server = Server::new(move |endpoint, body| {
        let Some(messages) = body["messages"].as_array().filter(|m| m.len() > 1) else {
            return ready(endpoint, body);
        };
        let attempt = step.replace(step.get() + 1);
        if attempt > 0 {
            let last = messages.last().unwrap();
            assert_eq!(last["role"], "tool");
            let result: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
            if attempt == 6 {
                assert_eq!(result["status"], "passed");
                assert_eq!(result["output"], "ready");
                return final_answer();
            }
            assert_eq!(result["status"], "failed");
            assert_eq!(result["exit_code"], 1);
            if attempt == 5 {
                fs::write(&path, "ready").unwrap();
            }
        }
        tool("run_command", json!({"argv":["/bin/cat","result"]}))
    });
    let out = run(
        command(project.path(), &server.url).args([
            "--approval-mode",
            "full-access",
            "--task",
            "Read the result",
        ]),
        "",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Session: final_answer"), "{stdout}");
    assert!(!stdout.contains("limit_reached"), "{stdout}");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn task_and_interactive_steps_are_uncapped_unless_configured() {
    let project = tempfile::tempdir().unwrap();
    fs::create_dir(project.path().join(".cognix")).unwrap();
    for i in 0..41 {
        fs::write(project.path().join(format!("file{i}")), i.to_string()).unwrap();
    }
    for (interactive, config, flags, expected_requests) in [
        (true, "", &[][..], 42),
        (false, "", &[], 42),
        (false, "max_steps = 1", &[], 1),
        (true, "max_steps = 1", &["--max-steps", "2"], 2),
    ] {
        fs::write(project.path().join(".cognix/config.toml"), config).unwrap();
        let step = std::cell::Cell::new(0);
        let server = Server::new(move |path, request| {
            if request["messages"].as_array().is_none_or(|m| m.len() <= 1) {
                return ready(path, request);
            }
            let index = step.replace(step.get() + 1);
            if index == 41 {
                final_answer()
            } else {
                tool(
                    "run_command",
                    json!({"argv":["/bin/cat",format!("file{index}")]}),
                )
            }
        });
        let mut cli = command(project.path(), &server.url);
        cli.args(["--approval-mode", "full-access"]).args(flags);
        let out = if interactive {
            run(&mut cli, "inspect\n/exit\n")
        } else {
            run(cli.args(["--task", "inspect"]), "")
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.success(), config.is_empty(), "{stdout}");
        let requests = server.requests.lock().unwrap();
        let count = requests
            .iter()
            .filter(|r| {
                r["body"]["messages"]
                    .as_array()
                    .is_some_and(|m| m.len() > 1)
            })
            .count();
        assert_eq!(count, expected_requests, "{stdout}");
        if config.is_empty() {
            assert!(stdout.contains("Session: final_answer"), "{stdout}");
        } else {
            assert!(stdout.contains("Maximum model steps reached"), "{stdout}");
            assert!(stdout.contains("Outstanding:"), "{stdout}");
        }
    }
}

#[test]
fn search_keys_and_overrides_control_cli_search_availability() {
    let project = tempfile::tempdir().unwrap();
    let ollama = Server::new(|path, request| {
        if path == "/api/chat" && request["messages"].as_array().unwrap().len() > 1 {
            return final_answer();
        }
        ready(path, request)
    });
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".cognix")).unwrap();
    let config = home.path().join(".cognix/config.toml");
    let brave_key = "brave_api_key = 'saved-token'";
    let exa_key = "exa_api_key = 'saved-token'";
    let valid = Some("override-token");
    let invalid = Some("invalid token");
    let brave_only = &["brave"][..];
    let exa_only = &["exa"][..];
    let disabled = &[][..];
    for (contents, brave, exa, providers, warning) in [
        ("", None, None, disabled, None),
        (brave_key, None, None, brave_only, None),
        ("", valid, None, brave_only, None),
        (
            "brave_api_key = 'invalid token'",
            valid,
            None,
            brave_only,
            None,
        ),
        (
            brave_key,
            invalid,
            None,
            disabled,
            Some("Invalid or inactive"),
        ),
        (
            brave_key,
            Some(""),
            None,
            disabled,
            Some("Set brave_api_key"),
        ),
        (exa_key, None, None, exa_only, None),
        ("exa_api_key = 'invalid token'", None, valid, exa_only, None),
        (exa_key, None, Some(""), disabled, Some("exa_api_key")),
        (exa_key, valid, invalid, brave_only, None),
        (brave_key, None, valid, &["exa", "brave", "both"], None),
    ] {
        let enabled = !providers.is_empty();
        fs::write(&config, contents).unwrap();
        let mut cli = command(project.path(), &ollama.url);
        cli.env("HOME", home.path())
            .args(["--task", "Describe Widget API"]);
        if let Some(key) = brave {
            cli.env("BRAVE_SEARCH_API_KEY", key);
        }
        if let Some(key) = exa {
            cli.env("EXA_API_KEY", key);
        }
        let output = run(&mut cli, "");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        if let Some(reason) = warning {
            assert!(stdout.contains(reason), "{stdout}");
        }
        let requests = ollama.requests.lock().unwrap();
        for key in ["override-token", "saved-token", "invalid token"] {
            assert!(
                !stdout.contains(key) && !String::from_utf8_lossy(&output.stderr).contains(key)
            );
            assert!(!json!(*requests).to_string().contains(key));
        }
        let request = &requests.last().unwrap()["body"];
        let tools = request["tools"].as_array().unwrap();
        let search = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "web_search");
        assert_eq!(search.is_some(), enabled);
        if let Some(tool) = search {
            assert_eq!(
                tool["function"]["parameters"]["properties"]["provider"]["enum"],
                json!(providers)
            );
        }
        assert_eq!(
            request["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("web_search"),
            enabled
        );
    }
}

#[test]
fn search_config_errors_hide_keys_and_reject_project_readable_secrets() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".cognix")).unwrap();
    for (contents, reason) in [
        ("brave_api_key = 'fixture-key", "TOML parse error"),
        ("brave_search_api_key = 'fixture-key'", "unknown field"),
        ("BRAVE_SEARCH_API_KEY = 'fixture-key'", "unknown field"),
        ("max_steps = 2\nbrave_key = 'fixture-key", "line 2"),
        ("command_timeout = 'fixture-key'", "invalid type"),
        ("approval_mode = 'fixture-key'", "approval_mode"),
        ("brave_api_key = 'fixture-key'", "outside the project"),
        ("exa_api_key = 'fixture-key'", "outside the project"),
        ("exa_api_key = 'fixture-key", "TOML parse error"),
    ] {
        fs::write(home.path().join(".cognix/config.toml"), contents).unwrap();
        let output = run(cli(home.path()).arg("--root").arg(home.path()), "");
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.stdout.is_empty());
        assert!(stderr.contains(reason), "{stderr}");
        assert!(!stderr.contains("fixture-key"));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn sandbox_home_survives_interactive_tasks_and_is_removed_on_exit_or_error() {
    use std::os::unix::fs::PermissionsExt;

    let project = tempfile::tempdir().unwrap();
    let host = tempfile::tempdir().unwrap();
    let outside = host.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), "untouched").unwrap();
    let probe = r#"
import os, sys
from pathlib import Path
home = os.environ['HOME']
assert all(os.environ[name] == home for name in ('TMPDIR', 'TMP', 'TEMP'))
cache = Path(home) / 'go/pkg/mod/example'
if sys.argv[1] == 'save':
    cache.mkdir(parents=True)
    (cache / 'item').write_text('cached')
    (cache / 'link').symlink_to(sys.argv[2])
    cache.chmod(0o555)
    for mode in (0o111, 0o000):
        locked = cache.parent / oct(mode)
        locked.mkdir()
        (locked / 'item').write_text('cached')
        locked.chmod(mode)
else:
    assert cache.stat().st_mode & 0o777 == 0o555
    assert (cache / 'item').read_text() == 'cached'
    for mode in (0o111, 0o000):
        assert (cache.parent / oct(mode)).stat().st_mode & 0o777 == mode
print(home, end='')
"#;
    for (mode, fail) in [("workspace-write", false), ("read-only", true)] {
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
        let target = outside.clone();
        let step = std::cell::Cell::new(0);
        let server = Server::new(move |path, body| {
            if path != "/api/chat" || body["messages"].as_array().unwrap().len() == 1 {
                return ready(path, body);
            }
            let action = match step.replace(step.get() + 1) {
                0 => "save",
                1 => return final_answer(),
                2 => "load",
                _ if fail => {
                    // Two empty replies terminate the session with a provider error.
                    return Reply::json(
                        json!({"done":true,"message":{"role":"assistant","content":""}}),
                    );
                }
                _ => return final_answer(),
            };
            tool(
                "run_command",
                json!({"argv":[common::FRAMEWORK_PYTHON,"-c",probe,action,target]}),
            )
        });
        let out = run(
            command(project.path(), &server.url)
                .env("HOME", host.path())
                .args(["--sandbox-mode", mode]),
            "save\ny\nload\ny\n/exit\n",
        );
        let permissions = outside.metadata().unwrap().permissions();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(i32::from(fail)), "{stdout}");
        if fail {
            assert!(stdout.contains("two consecutive empty replies"), "{stdout}");
        }
        let requests = server.requests.lock().unwrap();
        let mut homes = Vec::new();
        for request in requests.iter() {
            let Some(last) = request["body"]["messages"]
                .as_array()
                .and_then(|m| m.last())
            else {
                continue;
            };
            if last["role"] == "tool" {
                let result: Value =
                    serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
                assert_eq!(result["status"], "passed", "{result}");
                homes.push(std::path::PathBuf::from(result["output"].as_str().unwrap()));
            }
        }
        assert_eq!(homes.len(), 2, "{stdout}");
        assert_eq!(homes[0], homes[1]);
        assert!(homes[0].is_absolute());
        assert!(!homes[0].starts_with(project.path().canonicalize().unwrap()));
        assert_ne!(homes[0], host.path().canonicalize().unwrap());
        assert_eq!(permissions.mode() & 0o777, 0o555);
        assert_eq!(
            fs::read_to_string(outside.join("keep")).unwrap(),
            "untouched"
        );
        assert!(!homes[0].try_exists().unwrap());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn search_keys_are_absent_from_child_environments_and_model_context() {
    let project = tempfile::tempdir().unwrap();
    let server = command_task_server(json!(["/usr/bin/env"]), false);
    for mode in ["manual", "full-access"] {
        let out = run(
            command(project.path(), &server.url)
                .env("BRAVE_SEARCH_API_KEY", "fixture-key")
                .env("EXA_API_KEY", "exa-fixture-key")
                .args([
                    "--approval-mode",
                    mode,
                    "--task",
                    "Show the command environment",
                ]),
            "y\n",
        );
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("HOME="));
        for name in ["BRAVE_SEARCH_API_KEY=", "EXA_API_KEY=", "fixture-key"] {
            assert!(!stdout.contains(name));
            assert!(
                !json!(*server.requests.lock().unwrap())
                    .to_string()
                    .contains(name)
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn sandbox_denies_host_config_and_symlinks_but_reads_neighboring_files() {
    use std::os::unix::fs::symlink;

    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".cognix");
    fs::create_dir(&dir).unwrap();
    let config = dir.join("config.toml");
    let target = home.path().join("saved settings");
    fs::write(&target, "exa_api_key = 'fixture-key'").unwrap();
    symlink(&target, &config).unwrap();
    symlink(&config, project.path().join("alias")).unwrap();
    fs::write(dir.join("neighbor"), "readable").unwrap();
    let probe = r#"
import os, sys
from pathlib import Path
config = Path(sys.argv[1])
assert config.with_name('neighbor').read_text() == 'readable'
for path in [config, Path(sys.argv[2]), Path('alias')]:
    try:
        path.read_bytes()
    except PermissionError:
        continue
    raise AssertionError(path)
try:
    os.link(sys.argv[2], Path.home() / 'new-alias')
except PermissionError:
    pass
else:
    raise AssertionError('created hard link to config in scratch')
"#;
    for mode in ["workspace-write", "read-only"] {
        let server = command_task_server(
            json!([common::FRAMEWORK_PYTHON, "-c", probe, config, target]),
            false,
        );
        let out = run(
            command(project.path(), &server.url)
                .env("HOME", home.path())
                .args(["--sandbox-mode", mode, "--task", "Check config isolation"]),
            "y\n",
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{mode}: {stdout}");
        assert!(
            stdout.contains("\"passed\"; executed=true; exit=0"),
            "{stdout}"
        );
    }
}

#[test]
fn full_access_config_reads_hide_saved_and_overriding_search_keys() {
    let project = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".cognix")).unwrap();
    let config = home.path().join(".cognix/config.toml");
    let saved = "saved-fixture-token";
    fs::write(
        &config,
        format!("max_steps = 4\nbrave_api_key = '{saved}'\nexa_api_key = 'saved-exa-token'\n"),
    )
    .unwrap();
    let copy = home.path().join("another-file");
    let server = command_task_server(json!(["/bin/cat", config, copy]), false);

    for overrides in [
        None,
        Some(("override-fixture-token", "override-exa-token")),
        Some(("", "")),
    ] {
        let mut cli = command(project.path(), &server.url);
        cli.env("HOME", home.path()).args([
            "--approval-mode",
            "full-access",
            "--task",
            "Read settings",
        ]);
        let mut extra = String::new();
        if let Some((brave, exa)) = overrides {
            cli.env("BRAVE_SEARCH_API_KEY", brave)
                .env("EXA_API_KEY", exa);
            extra = format!("{brave} {exa}");
        }
        // Exercise output filtering independently of child environment isolation.
        fs::write(&copy, extra).unwrap();
        let out = run(&mut cli, "");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let requests = server.requests.lock().unwrap();
        let messages = requests.last().unwrap()["body"]["messages"]
            .as_array()
            .unwrap();
        let tool = messages.last().unwrap();
        assert_eq!(tool["role"], "tool");
        let result: Value = serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["status"], "passed");
        assert!(result["output"].as_str().unwrap().contains("max_steps = 4"));
        assert!(stdout.contains("max_steps = 4"));
        for key in [
            saved,
            "override-fixture-token",
            "saved-exa-token",
            "override-exa-token",
        ] {
            assert!(!json!(*requests).to_string().contains(key));
            assert!(!stdout.contains(key) && !stderr.contains(key));
        }
    }
}

fn command_task_server(argv: Value, http_get: bool) -> Server {
    Server::new(move |p, b| {
        if p != "/api/chat" || b["messages"].as_array().unwrap().len() == 1 {
            ready(p, b)
        } else if b["messages"].as_array().unwrap().len() == 2 {
            tool("run_command", json!({"argv":argv,"http_get":http_get}))
        } else {
            final_answer()
        }
    })
}

#[test]
fn single_task_succeeds_after_explicitly_stopping_a_running_command() {
    let project = tempfile::tempdir().unwrap();
    let server = Server::new(|path, body| {
        let Some(messages) = body["messages"].as_array().filter(|m| m.len() > 1) else {
            return ready(path, body);
        };
        let last = messages.last().unwrap();
        match last["tool_name"].as_str() {
            None => tool(
                "run_command",
                json!({"argv":["/bin/sleep","60"],"yield_time_ms":250}),
            ),
            Some("run_command") => {
                let result: Value =
                    serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
                tool("stop_command", json!({"process_id":result["process_id"]}))
            }
            _ => final_answer(),
        }
    });
    let out = run(
        command(project.path(), &server.url).args([
            "--approval-mode",
            "full-access",
            "--task",
            "Start and stop sleep",
        ]),
        "",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Result: \"stopped\""), "{stdout}");
    assert!(out.status.success(), "{stdout}");
}

#[cfg(target_os = "macos")]
#[test]
fn sandbox_uses_project_tools_and_user_path_for_commands_and_children() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let project = tempfile::tempdir().unwrap();
    let home = std::env::var_os("HOME").unwrap();
    let bin = tempfile::Builder::new()
        .prefix(".cognix-test-")
        .tempdir_in(home)
        .unwrap();
    // Group execute permission doesn't let the owner run this earlier candidate.
    let first = tempfile::tempdir().unwrap();
    let blocked = first.path().join("ls");
    fs::write(&blocked, "#!/bin/sh\nexit 1\n").unwrap();
    let mode = if blocked.metadata().unwrap().uid() == 0 {
        0o644
    } else {
        0o654
    };
    fs::set_permissions(blocked, fs::Permissions::from_mode(mode)).unwrap();
    let path = format!(
        "{}:{}:/usr/bin:/bin",
        first.path().display(),
        bin.path().display()
    );
    let local = "./node_modules/.bin/check";
    fs::create_dir_all(project.path().join("node_modules/.bin")).unwrap();
    for (file, script) in [
        (bin.path().join("ls"), "printf 'user tool %s\\n' \"$PATH\""),
        (project.path().join(local), "ls && printf 'project tool\\n'"),
    ] {
        fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    }

    // Set PATH only in the CLI subprocess. Its cwd differs from --root.
    for (mode, program) in [
        ("workspace-write", local),
        ("workspace-write", "ls"),
        ("read-only", "ls"),
    ] {
        let argv = json!([program]);
        let server = command_task_server(argv.clone(), false);
        let out = run(
            command(project.path(), &server.url)
                .env("PATH", &path)
                .args([
                    "--sandbox-mode",
                    mode,
                    "--allow-command",
                    &argv.to_string(),
                    "--task",
                    "verify",
                ]),
            "y\n",
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{mode} {program}: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout.contains("Approve this action?"), "{stdout}");
        let requests = server.requests.lock().unwrap();
        let messages = requests.last().unwrap()["body"]["messages"]
            .as_array()
            .unwrap();
        let result: Value =
            serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap()).unwrap();
        let suffix = if program == local {
            "project tool\n"
        } else {
            ""
        };
        assert_eq!(
            result["output"],
            format!("user tool {path}\n{suffix}"),
            "{result}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn default_workspace_profile_builds_and_tests_a_ruby_gem() {
    let project = tempfile::tempdir().unwrap();
    for (path, content) in [
        (
            "Rakefile",
            r#"require 'openssl'
require 'rake/testtask'

task :build do
  sh '/usr/bin/ruby', '-S', 'gem', 'build', 'sample.gemspec'
end
Rake::TestTask.new { |t| t.pattern = 'test_sample.rb' }
task default: [:build, :test]
"#,
        ),
        (
            "sample.gemspec",
            r#"Gem::Specification.new do |s|
  s.name = 'sample'
  s.version = '0.1.0'
  s.summary = 'Sandbox test fixture'
  s.authors = ['Cognix']
  s.license = 'MIT'
  s.files = ['sample.rb']
end
"#,
        ),
        ("sample.rb", "def add(a, b)\n  a + b\nend\n"),
        (
            "test_sample.rb",
            r#"require 'minitest/autorun'
require_relative 'sample'

class TestSample < Minitest::Test
  def test_add
    assert_equal 5, add(2, 3)
  end
end
"#,
        ),
    ] {
        fs::write(project.path().join(path), content).unwrap();
    }
    let server = command_task_server(json!(["/usr/bin/ruby", "-S", "rake"]), false);
    let out = run(
        command(project.path(), &server.url).args(["--task", "Build and test the gem"]),
        "y\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("\"passed\"; executed=true; exit=0"),
        "{stdout}"
    );
    assert!(
        stdout.contains("1 runs, 1 assertions, 0 failures"),
        "{stdout}"
    );
    assert!(project.path().join("sample-0.1.0.gem").is_file());
}

#[cfg(target_os = "macos")]
#[test]
fn default_workspace_profile_builds_with_make_and_cargo() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    // Cargo would reject this inherited configuration if it reached the build.
    fs::write(outside.path().join("config.toml"), "invalid Cargo config").unwrap();
    for path in ["src", ".cargo", "vendor/sandbox-dependency/src"] {
        fs::create_dir_all(project.path().join(path)).unwrap();
    }
    for (path, content) in [
        ("Makefile", "all:\n\t/bin/echo built > make-artifact\n"),
        (
            "Cargo.toml",
            "[package]\nname = 'sandbox-fixture'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\nsandbox-dependency = '=0.1.0'\n",
        ),
        (
            "src/main.rs",
            "fn main() { println!(\"{}\", sandbox_dependency::message()); }\n",
        ),
        (
            ".cargo/config.toml",
            "[source.crates-io]\nreplace-with = 'vendored'\n[source.vendored]\ndirectory = 'vendor'\n",
        ),
        (
            "vendor/sandbox-dependency/Cargo.toml",
            "[package]\nname = 'sandbox-dependency'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "vendor/sandbox-dependency/src/lib.rs",
            "pub fn message() -> &'static str { \"built with a vendored dependency\" }\n",
        ),
        (
            "vendor/sandbox-dependency/.cargo-checksum.json",
            r#"{"package":null,"files":{}}"#,
        ),
    ] {
        fs::write(project.path().join(path), content).unwrap();
    }
    for (argv, artifact) in [
        (json!(["/usr/bin/make"]), "make-artifact"),
        (
            json!(["/opt/homebrew/bin/cargo", "build", "--offline"]),
            "target/debug/sandbox-fixture",
        ),
    ] {
        let server = command_task_server(argv, false);
        let out = run(
            command(project.path(), &server.url)
                .env("CARGO_HOME", outside.path())
                .args(["--task", "Build the fixture"]),
            "y\n",
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}");
        assert!(
            stdout.contains("\"passed\"; executed=true; exit=0"),
            "{stdout}"
        );
        assert!(project.path().join(artifact).is_file(), "{stdout}");
    }
    let artifact = Command::new(project.path().join("target/debug/sandbox-fixture"))
        .output()
        .unwrap();
    assert!(artifact.status.success());
    assert_eq!(artifact.stdout, b"built with a vendored dependency\n");
}

#[cfg(target_os = "macos")]
const BROKER_CURL: &str = r#"/usr/bin/curl --disable --silent --fail --unix-socket "$COGNIX_HTTP_SOCKET" --request-target "$1" http://localhost/"#;

#[cfg(target_os = "macos")]
#[test]
fn denied_broker_request_fails_task_and_preserves_parent_exit_code() {
    let project = tempfile::tempdir().unwrap();
    let destination = Server::new(|_, _| Reply::json(json!("must stay blocked")));
    let url = format!("{}/artifact", destination.url);
    let script = format!("if {BROKER_CURL}; then exit 2; fi; exit 0");
    let server = command_task_server(json!(["/bin/bash", "-c", script, "get", url]), true);
    let out = run(
        command(project.path(), &server.url).args(["--task", "Get the artifact"]),
        "y\nn\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("\"passed\"; executed=true; exit=0"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("Network GET \"{url}\" \"denied\"")),
        "{stdout}"
    );
    assert!(destination.requests.lock().unwrap().is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn failed_broker_request_fails_task_and_preserves_parent_exit_code() {
    let project = tempfile::tempdir().unwrap();
    // Accept the connection but close it without sending an HTTP response.
    let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/artifact", endpoint.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let (connection, _) = endpoint.accept().unwrap();
        drop(connection);
    });
    let script = format!("if {BROKER_CURL}; then exit 2; fi; exit 0");
    let server = command_task_server(json!(["/bin/bash", "-c", script, "get", url]), true);
    let out = run(
        command(project.path(), &server.url).args(["--task", "Get the artifact"]),
        "y\ny\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("\"passed\"; executed=true; exit=0"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("Network GET \"{url}\" \"failed\"")),
        "{stdout}"
    );
    worker.join().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn upstream_http_error_fails_task_even_when_the_parent_handles_it() {
    let project = tempfile::tempdir().unwrap();
    for status in [404, 503] {
        let destination = Server::new(move |_, _| Reply {
            status,
            ..Reply::json(json!("artifact unavailable"))
        });
        let url = format!("{}/artifact", destination.url);
        let script = format!("if {BROKER_CURL}; then exit 2; fi; exit 0");
        let server = command_task_server(json!(["/bin/bash", "-c", script, "get", url]), true);
        let out = run(
            command(project.path(), &server.url).args(["--task", "Get the artifact"]),
            "y\ny\n",
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(1), "{stdout}");
        assert!(
            stdout.contains("\"passed\"; executed=true; exit=0"),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!("Network GET \"{url}\" \"failed\" (HTTP {status})")),
            "{stdout}"
        );
        assert_eq!(destination.requests.lock().unwrap().len(), 1);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn broker_request_limit_fails_task_even_when_the_parent_handles_it() {
    let project = tempfile::tempdir().unwrap();
    let destination = Server::new(|_, _| Reply::json(json!("artifact")));
    let script = format!(
        r#"
        get() {{ {BROKER_CURL} --output /dev/null --write-out '%{{http_code}}'; }}
        for ((i=0; i<16; i++)); do
            [ "$(get "$1/artifact")" = 200 ] || exit 2
        done
        [ "$(get "$1/over-budget-first")" = 429 ] && [ "$(get "$1/over-budget-second")" = 429 ]
        "#
    );
    let server = command_task_server(
        json!(["/bin/bash", "-c", script, "get", destination.url]),
        true,
    );
    let out = run(
        command(project.path(), &server.url).args(["--task", "Get the artifacts"]),
        &"y\n".repeat(17),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"passed\"; executed=true; exit=0"),
        "{stdout}"
    );
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert_eq!(
        stdout
            .matches("Network GET \"failed\" (HTTP 429): Too many requests for this action")
            .count(),
        1,
        "{stdout}"
    );
    assert_eq!(stdout.matches("Approve this action?").count(), 17);
    let requests = destination.requests.lock().unwrap();
    assert_eq!(requests.len(), 16);
    assert!(
        requests
            .iter()
            .all(|request| request["path"] == "/artifact")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn broker_prompt_stops_when_command_exits_or_times_out() {
    let project = tempfile::tempdir().unwrap();
    let destination = Server::new(|_, _| Reply::json(json!("must stay blocked")));
    let url = format!("{}/artifact", destination.url);
    for (script, timeout, expected_code, expected_result) in [
        (
            BROKER_CURL.to_owned(),
            "1",
            1,
            "\"limit_reached\"; executed=true; exit=-9",
        ),
        (
            // Keep the output pipe open while the leader exits. The broker
            // must stop the prompt even before the command output reaches EOF.
            format!("{BROKER_CURL} & /bin/sleep 1; exit 0"),
            "10",
            0,
            "\"passed\"; executed=true; exit=0",
        ),
    ] {
        let server = command_task_server(json!(["/bin/bash", "-c", script, "get", url]), true);
        let mut child = command(project.path(), &server.url)
            .args(["--task", "Get the artifact", "--command-timeout", timeout])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Leave stdin open without answering the destination prompt.
        child.stdin.as_mut().unwrap().write_all(b"y\n").unwrap();
        let status = finished(&mut child);
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        assert_eq!(status.code(), Some(expected_code), "{stdout}");
        assert_eq!(
            stdout.matches("Approve this action?").count(),
            2,
            "{stdout}"
        );
        assert!(stdout.contains(expected_result), "{stdout}");
        assert!(
            stdout.contains(&format!("Network GET \"{url}\" \"stopped\"")),
            "{stdout}"
        );
    }
    assert!(destination.requests.lock().unwrap().is_empty());
}

#[test]
fn two_empty_replies_fail_the_task_and_preserve_the_patch_and_evidence() {
    let server = Server::new(|path, body| {
        let Some(messages) = body["messages"].as_array().filter(|m| m.len() > 1) else {
            return ready(path, body);
        };
        if messages.len() == 2 {
            tool(
                "apply_patch",
                json!({"version":2,"changes":[{"op":"add","path":"saved","content":"done"}]}),
            )
        } else {
            Reply::json(json!({"done":true,"message":{"role":"assistant","content":""}}))
        }
    });
    let project = tempfile::tempdir().unwrap();
    let out = run(
        command(project.path(), &server.url).args(["--task", "Create saved", "--max-steps", "4"]),
        "y\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("Session: error"), "{stdout}");
    assert!(stdout.contains("two consecutive empty replies"), "{stdout}");
    assert!(!stdout.contains("final_answer"), "{stdout}");
    let requests = server.requests.lock().unwrap();
    let steps = requests.iter().filter(|r| {
        r["body"]["messages"]
            .as_array()
            .is_some_and(|m| m.len() > 1)
    });
    assert_eq!(steps.count(), 3);
    assert_eq!(fs::read(project.path().join("saved")).unwrap(), b"done");
    assert!(stdout.contains("Modified files: [\"saved\"]"), "{stdout}");
    assert!(stdout.contains("Patch ok (executed=true)"), "{stdout}");
}

#[test]
fn escalation_requires_a_submitted_y_for_one_unsandboxed_command() {
    let server = Server::new(|path, body| {
        let Some(messages) = body["messages"].as_array().filter(|m| m.len() > 1) else {
            return ready(path, body);
        };
        if messages.len() == 2 {
            tool(
                "run_command",
                json!({
                    "argv":["/bin/sh","-ec",r#"test "$HOME" -ef . && test -z "$https_proxy" && printf x >> marker"#],
                    "sandbox_permissions":"require_escalated",
                    "justification":"Check inherited HOME"
                }),
            )
        } else {
            final_answer()
        }
    });
    for input in ["y\n", "Y\n", "yes\n", "", "y"] {
        let root = tempfile::tempdir().unwrap();
        let out = run(
            command(root.path(), &server.url)
                .env_remove("https_proxy")
                .args([
                    "--sandbox-mode",
                    "read-only",
                    "--task",
                    "Check the environment",
                ]),
            input,
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let (preview, _) = stdout.split_once("Approve this action? [y/N]").unwrap();
        for expected in [
            r#"argv = ["/bin/sh","-ec","#,
            "printf x >> marker",
            "Check inherited HOME",
            "outside the sandbox",
            "ordinary OS file and network access",
        ] {
            assert!(preview.contains(expected), "{stdout}");
        }
        let approved = input == "y\n";
        assert_eq!(out.status.success(), approved, "{stdout}");
        let marker = root.path().join("marker");
        if approved {
            assert_eq!(fs::read(marker).unwrap(), b"x");
        } else {
            assert!(stdout.contains("denied"));
            assert!(!marker.exists());
        }
    }
}

#[test]
fn add_preview_approval_defaults_and_eof() {
    for input in ["y\n", "n\n", "\n", "", "y"] {
        let server = Server::new(|p, b| {
            if p != "/api/chat" || b["messages"].as_array().unwrap().len() == 1 {
                ready(p, b)
            } else if b["messages"].as_array().unwrap().len() == 2 {
                tool(
                    "apply_patch",
                    json!({"version":2,"changes":[{"op":"add","path":"new.txt","content":"hello\n"}]}),
                )
            } else {
                final_answer()
            }
        });
        let t = tempfile::tempdir().unwrap();
        let out = run(
            command(t.path(), &server.url).args(["--task", "create a file"]),
            input,
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let preview = stdout.find("Proposed patch").unwrap();
        let addition = stdout.find("+hello").unwrap();
        let approval = stdout.find("Approve this action? [y/N]").unwrap();
        assert!(preview < addition && addition < approval, "{stdout}");
        assert!(stdout.contains("0 -> 6 bytes"));
        let approved = input == "y\n";
        assert_eq!(
            out.status.code(),
            Some(if approved { 0 } else { 1 }),
            "{stdout}"
        );
        assert_eq!(t.path().join("new.txt").exists(), approved);
        if approved {
            assert_eq!(
                fs::read_to_string(t.path().join("new.txt")).unwrap(),
                "hello\n"
            );
            assert!(stdout.contains("Modified files: [\"new.txt\"]"));
        } else {
            assert!(stdout.contains("denied"));
            assert!(stdout.contains("Modified files: []"));
            assert_eq!(fs::read_dir(t.path()).unwrap().count(), 0);
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn mixed_actions_require_separate_approval_and_preserve_committed_evidence() {
    let path = "new\u{1b}[31m.txt";
    let content = "before\u{202e}\n";
    let argv = json!(["/usr/bin/printf", "%s", "arg\n\"\u{1b}"]);
    let command_policy = argv.to_string();
    let results = Arc::new(Mutex::new(Vec::new()));
    let captured = results.clone();
    let server = Server::new(move |p, b| {
        if p != "/api/chat" || b["messages"].as_array().unwrap().len() == 1 {
            return ready(p, b);
        }
        if b["messages"].as_array().unwrap().len() == 2 {
            let calls = [
                ("apply_patch", json!({"version":2,"changes":[{"op":"add","path":path,"content":content}]})),
                ("apply_patch", json!({"version":2,"changes":[{"op":"update","path":path,"edits":[{"old_text":"before","new_text":"after"}]}]})),
                ("run_command", json!({"argv":argv})),
            ].into_iter().enumerate().map(|(i, (name, arguments))| {
                json!({"id":format!("action-{i}"),"function":{"name":name,"arguments":arguments}})
            }).collect::<Vec<_>>();
            return Reply::json(
                json!({"done":true,"message":{"role":"assistant","content":"","tool_calls":calls}}),
            );
        }
        *captured.lock().unwrap() = b["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .cloned()
            .collect();
        final_answer()
    });
    let t = tempfile::tempdir().unwrap();
    // Consent covers only creation. EOF must independently deny patch and command.
    let out = run(
        command(t.path(), &server.url).args([
            "--task",
            "edit and verify",
            "--allow-command",
            &command_policy,
        ]),
        "y\n",
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(fs::read_to_string(t.path().join(path)).unwrap(), content);
    assert_eq!(fs::read_dir(t.path()).unwrap().count(), 1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.matches("Approve this action? [y/N]").count(), 3);
    let creation = stdout.find("Proposed patch").unwrap();
    let patch = stdout.rfind("Proposed patch").unwrap();
    let command = stdout.find("Proposed command").unwrap();
    assert!(creation < patch && patch < command);
    assert!(stdout.contains("argv = [\"/usr/bin/printf\",\"%s\",\"arg\\n\\\"\\u001b\"]"));
    assert!(!stdout.contains('\u{1b}') && !stdout.contains('\u{202e}'));
    assert!(
        stdout.contains("\\u{1b}") && stdout.contains("\\u{202e}"),
        "{stdout}"
    );
    assert!(stdout.contains(&format!("Modified files: {}", json!([path]))));
    let results = results.lock().unwrap();
    assert_eq!(results.len(), 3);
    for (i, message) in results.iter().enumerate() {
        assert_eq!(message["tool_call_id"], format!("action-{i}"));
        let result: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        if i == 0 {
            assert_eq!(result["status"], "ok");
            assert_eq!(result["executed"], true);
            assert_eq!(
                result["changes"][0]["after_sha256"],
                cognix::runtime::hash(content.as_bytes())
            );
        } else {
            assert_eq!(result["status"], "denied");
            assert_eq!(result["executed"], false);
        }
    }
}
fn finished(child: &mut Child) -> std::process::ExitStatus {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s;
        }
        if Instant::now() > end {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("CLI did not terminate");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
#[test]
#[cfg(target_os = "macos")]
fn interactive_task_approval_and_exit() {
    let server = Server::new(|p, b| {
        if p != "/api/chat" || b["messages"].as_array().unwrap().len() == 1 {
            return ready(p, b);
        }
        if b["messages"].as_array().unwrap().len() == 2 {
            tool("run_command", json!({"argv":["/usr/bin/true"]}))
        } else {
            final_answer()
        }
    });
    let t = tempfile::tempdir().unwrap();
    let out = run(&mut command(t.path(), &server.url), "verify\ny\n/exit\n");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("Proposed command:\nargv = [\"/usr/bin/true\"]"));
    assert!(s.contains("Approve this action?"));
    assert!(s.contains("Tool: run_command"));
    assert!(s.contains("executed=true"));
    assert!(s.contains("not verification evidence"));
    assert!(!s.contains('\u{1b}'));
    assert!(s.contains("\\x1b"));
    let requests = server.requests.lock().unwrap();
    let messages = requests.last().unwrap()["body"]["messages"]
        .as_array()
        .unwrap();
    assert!(
        !messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("allowlist")
    );
    let result: Value =
        serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "passed");
    assert_eq!(result["executed"], true);
}
#[cfg(target_os = "macos")]
#[test]
fn approved_command_cannot_use_inherited_outside_descriptors() {
    use std::os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    };

    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret_path = outside.path().join("secret");
    fs::write(&secret_path, "outside descriptor marker").unwrap();
    let secret = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&secret_path)
        .unwrap();
    // Keep these CLOEXEC in the test runner so parallel tests cannot inherit them.
    // Only the Cognix subprocess clears the flags, simulating an embedding host.
    let duplicate = |min: i32| {
        let fd = unsafe { libc::fcntl(secret.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min) };
        assert!(fd >= min);
        unsafe { OwnedFd::from_raw_fd(fd) }
    };
    let low = duplicate(3);
    let high = duplicate(4096);
    let fds = [low.as_raw_fd(), high.as_raw_fd()];
    let code = format!(
        "import errno,os\nfor fd in {fds:?}:\n for action in [lambda:os.read(fd,100),lambda:os.write(fd,b'corrupt'),lambda:os.fstat(fd)]:\n  try: action()\n  except OSError as e: assert e.errno==errno.EBADF,e\n  else: raise AssertionError('inherited outside handle accessible')\nassert os.read(0,1)==b''\nos.write(1,b'stdout preserved\\n')\nos.write(2,b'stderr preserved\\n')"
    );
    let argv = json!([common::FRAMEWORK_PYTHON, "-c", code]);
    let request = argv.clone();
    let server = Server::new(move |p, b| {
        if p != "/api/chat" || b["messages"].as_array().unwrap().len() == 1 {
            ready(p, b)
        } else if b["messages"].as_array().unwrap().len() == 2 {
            tool("run_command", json!({"argv":request}))
        } else {
            final_answer()
        }
    });
    let mut c = command(project.path(), &server.url);
    c.args(["--task", "verify", "--allow-command", &argv.to_string()]);
    // Change only the subprocess's limits. The high descriptor remains open even
    // above the hard limit, defeating sanitizers that sweep only to that limit.
    unsafe {
        c.pre_exec(move || {
            for fd in fds {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            let limit = libc::rlimit {
                rlim_cur: 256,
                rlim_max: 256,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = run(&mut c, "y\n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("Approve this action?"), "{stdout}");
    // Inspect the actual tool result sent back to the model, not its final prose.
    let requests = server.requests.lock().unwrap();
    let result = requests
        .iter()
        .flat_map(|r| r["body"]["messages"].as_array().into_iter().flatten())
        .find(|m| m["role"] == "tool" && m["tool_name"] == "run_command")
        .unwrap();
    let result: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(result["executed"], true, "{result}");
    assert_eq!(result["exit_code"], 0, "{result}");
    assert_eq!(result["output"], "stdout preserved\nstderr preserved\n");
    assert_eq!(
        fs::read_to_string(&secret_path).unwrap(),
        "outside descriptor marker"
    );
}
#[cfg(target_os = "macos")]
#[test]
fn runtime_command_denial_and_eof_leave_it_unexecuted() {
    let server = Server::new(|p, b| {
        if p == "/api/chat" && b["messages"].as_array().unwrap().len() > 1 {
            if b["messages"].as_array().unwrap().len() == 2 {
                tool("run_command", json!({"argv":["/usr/bin/true"]}))
            } else {
                final_answer()
            }
        } else {
            ready(p, b)
        }
    });
    let t = tempfile::tempdir().unwrap();
    for answer in ["n\n", "", "y"] {
        let out = run(
            command(t.path(), &server.url).args(["--task", "verify"]),
            answer,
        );
        assert_eq!(out.status.code(), Some(1));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Proposed command"));
        assert!(
            stdout.contains("denied") && stdout.contains("executed=false"),
            "{stdout}"
        );
    }
}

#[test]
fn invalid_options_fail() {
    let t = tempfile::tempdir().unwrap();
    for (opts, detail) in [
        (vec!["--max-steps", "0"], "must be greater than zero"),
        (vec!["--num-ctx", "8191"], "must be at least 8192"),
        (vec!["--num-predict", "0"], "must be greater than zero"),
        (
            vec!["--num-predict", "16384"],
            "must be smaller than num_ctx",
        ),
        (vec!["--task", " "], "--task must contain a request"),
        (vec!["--root", "/missing-cognix-root"], "No such file"),
        (
            vec!["--allow-command", "[\"relative\"]"],
            "Command not found",
        ),
        (
            vec!["--command-timeout", "no"],
            "must be a positive integer",
        ),
        (vec!["--unknown"], "unexpected argument"),
    ] {
        let out = run(
            cli(t.path())
                .current_dir(t.path())
                .args(["--ollama-url", "http://127.0.0.1:1"])
                .args(opts),
            "",
        );
        let message = String::from_utf8_lossy(&out.stderr).into_owned()
            + &String::from_utf8_lossy(&out.stdout);
        assert!(
            !out.status.success() && message.contains(detail),
            "{message}"
        );
    }
}
#[test]
fn startup_configuration_precedence_from_a_project_directory() {
    let handler = |p: &str, b: &Value| {
        if p == "/api/chat" && b["messages"].as_array().unwrap().len() > 1 {
            // Exercise both the initial request and a retry with ample headroom.
            if !b["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("cut off")
            {
                return Reply::json(
                    json!({"done":true,"done_reason":"length","prompt_eval_count":2500}),
                );
            }
            final_answer()
        } else {
            ready(p, b)
        }
    };
    let config_server = Server::new(handler);
    let env_server = Server::new(handler);
    let flag_server = Server::new(handler);
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let config = home.path().join(".cognix");
    fs::create_dir(&config).unwrap();
    // With no settings file, only the endpoint flag is needed for the fixture.
    let mut defaults = cli(home.path());
    defaults.args(["--ollama-url", &flag_server.url]);
    let out = run(defaults.current_dir(project.path()), "/exit\n");
    assert!(out.status.success());
    let requests = flag_server.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap()["body"]["model"], "qwen3-coder:30b");
    assert_eq!(
        requests.last().unwrap()["body"]["options"]["num_ctx"],
        16384
    );
    drop(requests);

    fs::write(
        config.join("config.toml"),
        format!(
            r#"
model = "saved:local"
ollama_url = "{} "
num_ctx = 12288
num_predict = 5000
"#,
            config_server.url
        ),
    )
    .unwrap();
    // A project file cannot supply user configuration.
    fs::create_dir(project.path().join(".cognix")).unwrap();
    fs::write(project.path().join(".cognix/config.toml"), "broken").unwrap();

    for (layer, server, model, ctx) in [
        ("file", &config_server, "saved:local", 12288),
        ("env", &env_server, "env:local", 12288),
        ("flag", &flag_server, "flag:local", 16384),
    ] {
        let mut command = cli(home.path());
        command.current_dir(project.path());
        if layer != "file" {
            command
                .env("COGNIX_MODEL", "env:local")
                .env("COGNIX_OLLAMA_URL", &env_server.url);
        }
        if layer == "flag" {
            command.args([
                "--model",
                model,
                "--ollama-url",
                &server.url,
                "--num-ctx",
                "16384",
                "--num-predict",
                "6000",
            ]);
        }
        let out = run(&mut command, "inspect\n/exit\n");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout.contains(&format!(
                "Project: {}",
                project.path().canonicalize().unwrap().display()
            )),
            "{stdout}"
        );
        assert!(stdout.contains("Verification: not run"));
        let requests = server.requests.lock().unwrap();
        let body = &requests.last().unwrap()["body"];
        assert_eq!(body["model"], model);
        assert_eq!(body["options"]["num_ctx"], ctx);
        let limit = if layer == "flag" { 6000 } else { 5000 };
        for request in &requests[requests.len() - 2..] {
            assert_eq!(request["body"]["options"]["num_predict"], limit);
        }
        assert_eq!(body["messages"][1]["content"], "inspect");
    }
}

#[test]
fn relative_home_does_not_load_project_configuration() {
    let server = Server::new(ready);
    let project = tempfile::tempdir().unwrap();
    fs::create_dir(project.path().join(".cognix")).unwrap();
    fs::write(
        project.path().join(".cognix/config.toml"),
        "model = 'project:local'",
    )
    .unwrap();

    let out = run(
        cli(Path::new("."))
            .current_dir(project.path())
            .args(["--ollama-url", &server.url]),
        "/exit\n",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap()["body"]["model"], "qwen3-coder:30b");
}

#[test]
fn configuration_fifo_is_rejected_without_a_writer() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".cognix");
    fs::create_dir(&dir).unwrap();
    let config = dir.join("config.toml");
    let fifo = std::ffi::CString::new(config.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

    let mut child = cli(home.path())
        .args(["--ollama-url", "http://127.0.0.1:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(!finished(&mut child).success());
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.stdout.is_empty(),
        "invalid config must fail before startup"
    );
    assert!(
        stderr.contains(config.to_str().unwrap()) && stderr.contains("expected a regular file"),
        "{stderr}"
    );
}

#[test]
fn invalid_user_configuration_names_the_file_and_setting() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".cognix");
    fs::create_dir(&dir).unwrap();
    let config = dir.join("config.toml");
    for (contents, detail) in [
        ("model = [", "TOML parse error"),
        ("modle = 'typo'", "unknown field"),
        ("model = ''", "nonempty local model tag"),
        ("model = '../model'", "valid Ollama name"),
        ("ollama_url = 'https://example.com'", "local HTTP origin"),
        ("approval_mode = 'unsafe'", "approval_mode"),
        ("sandbox_mode = 'arbitrary'", "sandbox_mode"),
        ("allow_local_dev = 'true'", "invalid type"),
        ("review_model = 'remote-cloud'", "review_model"),
        (
            "deny_network = ['https://example.com/path']",
            "deny_network",
        ),
        ("max_steps = 0", "max_steps must be greater than zero"),
        ("num_ctx = 8191", "num_ctx must be at least 8192"),
        ("num_predict = 0", "num_predict must be greater than zero"),
        (
            "model_timeout = 86401",
            "model_timeout must be at most 86400 seconds",
        ),
        ("command_timeout = '30'", "invalid type"),
        ("download = [0, 0, 2]", "invalid type"),
        ("output_limit = 0", "output_limit must be greater than zero"),
    ] {
        fs::write(&config, contents).unwrap();
        let out = run(&mut cli(home.path()), "");
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(config.to_str().unwrap()) && stderr.contains(detail),
            "{stderr}"
        );
        assert!(
            out.stdout.is_empty(),
            "invalid config must fail before startup"
        );
    }
    assert!(
        cli(home.path())
            .arg("--help")
            .output()
            .unwrap()
            .status
            .success()
    );
}
#[test]
fn terminal_safety_and_all_evidence_statuses() {
    assert_eq!(
        terminal::text("é\u{202e}\u{200b}\\\"'"),
        "é\\x202e\\x200b\\\"'"
    );
    for status in [
        "passed",
        "failed",
        "not_run",
        "denied",
        "canceled",
        "limit_reached",
    ] {
        let event = json!({"tool":"run_command","arguments":{"argv":["/usr/bin/true"]},"result":{"status":status,"executed":status=="passed" || status=="failed","output":"\u{1b}[31m","exit_code":if status=="passed"{0}else{1}}});
        let report = json!({"status":"final_answer","error":null,"model_reply":"All tests passed!","modified_files":[],"checks":[event],"events":[event]});
        let rendered = terminal::render(&report);
        assert!(rendered.contains(status));
        assert!(rendered.contains("not verification evidence"));
        assert!(rendered.contains("Recorded execution evidence"));
        assert!(!rendered.contains('\u{1b}'));
    }
}
#[test]
fn terminal_explains_verified_server_shutdown_with_nonzero_exit() {
    let event = json!({
        "tool": "run_command",
        "arguments": {"argv": ["python3", "-m", "http.server"]},
        "result": {
            "status": "passed", "executed": true, "exit_code": -15,
            "local_dev": {"rule": {"mode": "serve"}},
            "http_endpoint": "http://127.0.0.1:43132/ready",
            "http_status": 200, "body_matched": true, "server_stopped": true
        }
    });
    let rendered = terminal::render(&json!({
        "status": "final_answer", "modified_files": [], "checks": [event], "events": [event]
    }));
    assert!(rendered.contains("\"passed\"; executed=true; exit=-15"));
    assert!(rendered.contains("HTTP endpoint: http://127.0.0.1:43132/ready"));
    assert!(rendered.contains("Expected body text matched: true"));
    assert!(rendered.contains("Server job stopped: true"));
    assert!(rendered.contains("  HTTP 200\n"));
    assert!(
        rendered.contains(
            "Cognix stops the server after verifying HTTP 200 and the expected body text"
        )
    );
    assert!(!rendered.contains("Recorded 'passed' means exit code 0."));
}
#[test]
fn sigint_during_input_and_model_wait() {
    for during_model in [false, true] {
        let reached = Arc::new(Mutex::new(false));
        let flag = reached.clone();
        let server = Server::new(move |p, b| {
            if p == "/api/chat" && b["messages"].as_array().unwrap().len() > 1 {
                *flag.lock().unwrap() = true;
                let mut r = final_answer();
                r.delay = Duration::from_millis(350);
                r
            } else {
                ready(p, b)
            }
        });
        let t = tempfile::tempdir().unwrap();
        let mut c = command(t.path(), &server.url);
        if during_model {
            c.args(["--task", "inspect"]);
        }
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        loop {
            let requests = server.requests.lock().unwrap().len();
            if (during_model && *reached.lock().unwrap()) || (!during_model && requests >= 3) {
                break;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(10));
        }
        // Allow the startup reply to finish before signaling the interactive prompt.
        if !during_model {
            std::thread::sleep(Duration::from_millis(50));
        }
        unsafe {
            libc::kill(child.id() as i32, libc::SIGINT);
        }
        assert_eq!(finished(&mut child).code(), Some(130));
    }
}
#[cfg(target_os = "macos")]
#[test]
fn sigint_after_patch_and_during_command_preserves_evidence() {
    for (command_running, yielded) in [(false, false), (true, false), (true, true)] {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("file"), "before").unwrap();
        let argv = json!([
            common::FRAMEWORK_PYTHON,
            "-c",
            "import time;print('launched',flush=True);time.sleep(20)"
        ]);
        let stage = Arc::new(Mutex::new(0usize));
        let state = stage.clone();
        let allow = argv.clone();
        let server = Server::new(move |p, b| {
            if p != "/api/chat" || b["messages"].as_array().unwrap().len() == 1 {
                return ready(p, b);
            }
            let n = *state.lock().unwrap();
            *state.lock().unwrap() += 1;
            match n {
                0 => tool(
                    "apply_patch",
                    json!({"version":2,"changes":[{"op":"update","path":"file","edits":[{"old_text":"before","new_text":"after"}]}]}),
                ),
                1 if yielded => tool("run_command", json!({"argv":allow,"yield_time_ms":250})),
                1 if command_running => tool("run_command", json!({"argv":allow})),
                1 => Reply::json(json!({"done":true,"done_reason":"length"})),
                _ => {
                    let mut r = final_answer();
                    r.delay = Duration::from_millis(400);
                    r
                }
            }
        });
        let mut child = command(t.path(), &server.url)
            .args(["--task", "fix", "--allow-command", &argv.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(b"y\ny\n").unwrap();
        let end = Instant::now() + Duration::from_secs(4);
        loop {
            if *stage.lock().unwrap() >= if command_running && !yielded { 2 } else { 3 } {
                break;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(10));
        }
        if command_running && !yielded {
            std::thread::sleep(Duration::from_millis(150));
        }
        unsafe {
            libc::kill(child.id() as i32, libc::SIGINT);
        }
        assert_eq!(finished(&mut child).code(), Some(130));
        let mut output = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        assert_eq!(fs::read_to_string(t.path().join("file")).unwrap(), "after");
        assert!(output.contains("Modified files: [\"file\"]"), "{output}");
        if !command_running {
            assert!(output.contains("Summarizing history"), "{output}");
            assert!(!output.contains("History summarized"), "{output}");
        }
        if yielded {
            assert!(
                output.contains("\"running\"") && output.contains("stop_command"),
                "{output}"
            );
        }
        if command_running {
            assert!(output.contains("executed=true"), "{output}");
            assert!(output.contains("canceled"));
            assert!(output.contains("exit=-9"));
        }
    }
}

#[test]
fn loopback_flag_requires_sandboxed_workspace_review() {
    let project = tempfile::tempdir().unwrap();
    let policy = r#"{"argv":["pwd"],"address":"127.0.0.1","port":3000,"operation":"listen"}"#;
    for flags in [
        ["--approval-mode", "full-access"],
        ["--sandbox-mode", "read-only"],
    ] {
        for rule in [
            ["--allow-loopback", policy],
            [
                "--allow-local-dev",
                r#"{"argv":["pwd"],"port":3000,"mode":"test"}"#,
            ],
        ] {
            let out = run(cli(project.path()).args(flags).args(rule), "");
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("requires workspace-write"));
        }
    }
}

#[test]
fn configured_local_dev_rejects_incompatible_flags() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".cognix")).unwrap();
    fs::write(
        home.path().join(".cognix/config.toml"),
        "allow_local_dev = true",
    )
    .unwrap();
    for (flags, reason) in [
        (
            ["--approval-mode", "full-access"],
            "requires workspace-write",
        ),
        (["--sandbox-mode", "read-only"], "requires workspace-write"),
        (
            [
                "--allow-loopback",
                r#"{"argv":["pwd"],"address":"127.0.0.1","port":3000,"operation":"listen"}"#,
            ],
            "--allow-loopback",
        ),
    ] {
        let out = run(cli(home.path()).args(flags), "");
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(reason), "{stderr}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn local_dev_cli_rule_overrides_the_session_setting() {
    let project = tempfile::tempdir().unwrap();
    fs::create_dir(project.path().join(".cognix")).unwrap();
    let config = project.path().join(".cognix/config.toml");
    let server = command_task_server(json!(["pwd"]), false);
    let fixed = r#"{"argv":["ls"],"port":3000,"mode":"test"}"#;
    for (saved, flags, session) in [
        (false, vec![], false),
        (true, vec![], true),
        (true, vec!["--allow-local-dev", fixed], false),
        (false, vec!["--allow-local-dev"], true),
    ] {
        fs::write(&config, format!("allow_local_dev = {saved}")).unwrap();
        let out = run(
            command(project.path(), &server.url)
                .args(flags)
                .args(["--task", "test"]),
            "y\n",
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}");
        assert_eq!(
            stdout.contains("Local development enabled for this session"),
            session,
            "{stdout}"
        );
        assert_eq!(stdout.contains("Direct local TCP"), session, "{stdout}");
        assert_eq!(stdout.contains("Approve this action?"), session, "{stdout}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn cli_reviews_and_reports_only_the_eligible_loopback_endpoint() {
    let project = tempfile::tempdir().unwrap();
    let server = Server::new(|path, request| {
        if path != "/api/chat" {
            return ready(path, request);
        }
        match request["messages"].as_array().unwrap().len() {
            1 => ready(path, request),
            2 => tool("run_command", json!({"argv":["pwd"]})),
            _ => final_answer(),
        }
    });
    let out = run(
        command(project.path(), &server.url).args(["--allow-local-dev", "--task", "test"]),
        "y\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    let (preview, report) = stdout.split_once("Approve this action?").unwrap();
    assert!(preview.contains("Local development enabled for this session"));
    for part in [preview, report] {
        assert!(
            part.contains("existing local services")
                && part.contains("reachable from the LAN")
                && part.contains("excluded_ports")
                && part.contains("unix_sockets"),
            "{stdout}"
        );
    }
    let ollama = reqwest::Url::parse(&server.url).unwrap().port().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    for endpoint in [ollama, port] {
        for (flag, policy, label) in [
            (
                "--allow-loopback",
                json!({"argv":["pwd"],"address":"127.0.0.1","port":endpoint,"operation":"listen"}),
                "Loopback relay",
            ),
            (
                "--allow-local-dev",
                json!({"argv":["pwd"],"port":endpoint,"mode":"test"}),
                "Direct local TCP",
            ),
        ] {
            let out = run(
                command(project.path(), &server.url).args([
                    "--task",
                    "test",
                    flag,
                    &policy.to_string(),
                ]),
                "y\n",
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            if endpoint == ollama {
                assert!(
                    !out.status.success() && !stdout.contains("Approve this action?"),
                    "{stdout}"
                );
                assert!(stdout.contains("Ollama port is prohibited"), "{stdout}");
            } else {
                assert!(out.status.success(), "{stdout}");
                let (preview, report) = stdout.split_once("Approve this action?").unwrap();
                assert!(report.contains(label));
                for part in [preview, report] {
                    assert!(
                        part.contains("127.0.0.1")
                            && part.contains("listen")
                            && part.contains(&port.to_string()),
                        "{stdout}"
                    );
                    if flag == "--allow-local-dev" {
                        for text in [
                            "pwd",
                            "timeout_ms",
                            "other local services",
                            "other local programs",
                        ] {
                            assert!(part.contains(text), "{stdout}");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod patch {
    use super::*;

    fn serve(handler: impl Fn(&[Value]) -> Reply + Send + 'static) -> Server {
        Server::new(move |path, request| {
            if path != "/api/chat" {
                return ready(path, request);
            }
            match request["tools"][0]["function"]["name"].as_str() {
                Some("cognix_probe") => ready(path, request),
                _ => handler(request["messages"].as_array().unwrap()),
            }
        })
    }

    #[test]
    fn one_closed_schema_edits_three_existing_files_without_reads() {
        let root = tempfile::tempdir().unwrap();
        let names = ["one", "two", "three"];
        for name in names {
            fs::write(root.path().join(name), format!("old {name}\n")).unwrap();
        }
        let server = serve(move |messages| match messages.len() {
            2 => {
                let changes = names.map(|name| json!({"op":"update","path":name,"edits":[{"old_text":"old","new_text":"new"}]}));
                tool("apply_patch", json!({"version":2,"changes":changes}))
            }
            _ => final_answer(),
        });
        let out = run(
            command(root.path(), &server.url).args([
                "--task",
                "Edit three files",
                "--full-patch-plan",
                "--sandbox-mode",
                "read-only",
            ]),
            "y\n",
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}");
        assert!(
            stdout.contains("Complete escaped plan") && stdout.contains("replaced"),
            "{stdout}"
        );
        assert_eq!(stdout.matches("Approve this action?").count(), 1);
        for name in names {
            assert_eq!(
                fs::read_to_string(root.path().join(name)).unwrap(),
                format!("new {name}\n")
            );
        }
        let requests = server.requests.lock().unwrap();
        let chats: Vec<_> = requests
            .iter()
            .filter(|r| r["path"] == "/api/chat")
            .collect();
        assert_eq!(chats.len(), 3);
        let schema = &chats[1]["body"]["tools"][0]["function"]["parameters"];
        let shapes = schema["properties"]["changes"]["items"]["oneOf"]
            .as_array()
            .unwrap();
        assert_eq!(shapes.len(), 5);
        assert_eq!(schema["additionalProperties"], false);
        for shape in shapes {
            assert_eq!(shape["additionalProperties"], false);
            assert_eq!(
                shape["required"].as_array().unwrap().len(),
                shape["properties"].as_object().unwrap().len()
            );
        }
        assert_eq!(
            shapes[1]["properties"]["edits"]["items"]["additionalProperties"],
            false
        );
        assert!(shapes[3]["properties"].get("edits").is_none());
        assert_eq!(shapes[4]["properties"]["op"]["enum"], json!(["replace"]));
        assert_eq!(shapes[4]["required"], json!(["content", "op", "path"]));
        for request in &chats[1..] {
            let tools = request["body"]["tools"].as_array().unwrap();
            let patches: Vec<_> = tools
                .iter()
                .filter(|t| t["function"]["name"] == "apply_patch")
                .collect();
            assert_eq!(patches.len(), 1);
            assert_eq!(patches[0]["function"]["parameters"], *schema);
            let system = &request["body"]["messages"][0];
            assert_eq!(system["role"], "system");
            for obsolete in ["read_patch_source", "sha256", "read_required"] {
                assert!(!request["body"]["tools"].to_string().contains(obsolete));
                assert!(!system.to_string().contains(obsolete));
            }
        }
    }

    #[test]
    fn nested_pair_needs_one_submitted_approval_and_no_command() {
        let server = serve(|messages| {
            if messages.len() == 2 {
                tool(
                    "apply_patch",
                    json!({"version":2,"changes":[
                        {"op":"add","path":"src/main.ts","content":"import './util';\n"},
                        {"op":"add","path":"src/util.ts","content":"export {};\n"}
                    ]}),
                )
            } else {
                final_answer()
            }
        });
        let interactive = tempfile::tempdir().unwrap();
        let out = run(
            &mut command(interactive.path(), &server.url),
            "Create src/main.ts and src/util.ts together\ny\n/exit\n",
        );
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.matches("Approve this action?").count(),
            1,
            "{stdout}"
        );
        assert!(!stdout.contains("Tool: run_command"));
        assert!(interactive.path().join("src/main.ts").is_file());
        assert!(interactive.path().join("src/util.ts").is_file());
        for input in ["y\n", "n\n", "\n", "y", ""] {
            let root = tempfile::tempdir().unwrap();
            let out = run(
                command(root.path(), &server.url)
                    .args(["--task", "Create src/main.ts and src/util.ts together"]),
                input,
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            let approved = input == "y\n";
            assert_eq!(out.status.success(), approved, "{stdout}");
            assert_eq!(stdout.matches("mkdir ").count(), 1, "{stdout}");
            assert_eq!(
                stdout.matches("Approve this action?").count(),
                1,
                "{stdout}"
            );
            assert!(!stdout.contains("Tool: run_command"));
            assert!(
                stdout.find("src/util.ts").unwrap() < stdout.find("Approve this action?").unwrap()
            );
            if approved {
                assert_eq!(
                    fs::read(root.path().join("src/main.ts")).unwrap(),
                    b"import './util';\n"
                );
                assert_eq!(
                    fs::read(root.path().join("src/util.ts")).unwrap(),
                    b"export {};\n"
                );
            } else {
                assert!(
                    stdout.contains("denied") && stdout.contains("All tests passed!"),
                    "{stdout}"
                );
                assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
            }
        }
    }
}
