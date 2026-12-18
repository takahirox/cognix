use super::*;
use std::os::unix::fs::symlink;

#[test]
fn only_workspace_reads_exact_installed_openssl_files() {
    let fixture = tempfile::tempdir().unwrap();
    let etc = fixture.path().canonicalize().unwrap();
    for dir in [
        "openssl",
        "openssl@1.1",
        "openssl@42",
        "openssl@3.bak",
        "other",
    ] {
        fs::create_dir(etc.join(dir)).unwrap();
        fs::write(etc.join(dir).join("openssl.cnf"), "fixture").unwrap();
    }
    let secret = etc.join("credentials");
    fs::write(&secret, "private").unwrap();
    fs::create_dir(etc.join("openssl@5")).unwrap();
    fs::create_dir(etc.join("openssl@6")).unwrap();
    symlink(&secret, etc.join("openssl@5/openssl.cnf")).unwrap();
    fs::hard_link(&secret, etc.join("openssl@6/openssl.cnf")).unwrap();
    symlink(etc.join("other"), etc.join("openssl@7")).unwrap();

    let workspace = RuntimeReads::new(SandboxMode::WorkspaceWrite, &etc);
    let read_only = RuntimeReads::new(SandboxMode::ReadOnly, &etc);
    for dir in ["openssl", "openssl@1.1", "openssl@42"] {
        let file = etc.join(dir).join("openssl.cnf");
        assert!(workspace.contains(&file));
        assert!(!read_only.contains(&file));
        assert!(!workspace.contains(&etc.join(dir).join("private.key")));
    }
    assert_eq!(
        workspace
            .files
            .iter()
            .filter(|p| p.starts_with(&etc))
            .count(),
        3
    );
    assert!(!workspace.contains(&secret));

    let ca = etc.join("ca-certificates/cert.pem");
    fs::create_dir(ca.parent().unwrap()).unwrap();
    fs::write(&ca, "public").unwrap();
    let permits = || RuntimeReads::new(SandboxMode::ReadOnly, &etc).contains(&ca);
    assert!(permits());
    fs::hard_link(&ca, etc.join("alias")).unwrap();
    assert!(!permits());
    fs::rename(&ca, etc.join("saved")).unwrap();
    symlink(&secret, &ca).unwrap();
    assert!(!permits());
}

#[cfg(target_os = "macos")]
#[test]
fn installed_homebrew_configs_open_for_reading() {
    let project = tempfile::tempdir().unwrap();
    let configs = openssl_configs(Path::new(HOMEBREW_ETC));
    assert!(
        !configs.is_empty(),
        "expected Homebrew OpenSSL configuration"
    );
    // Count lines to force a data read without printing any host configuration.
    let mut argv = vec!["/usr/bin/wc".to_owned(), "-l".to_owned()];
    for config in configs {
        assert!(runtime_can_read(&config));
        assert!(!trusted_executable_path(&config));
        argv.push(config.to_str().unwrap().to_owned());
    }
    let read_only = run(
        project.path(),
        &argv,
        &Cancellation::default(),
        Duration::from_secs(5),
        4096,
    )
    .unwrap();
    assert_eq!(read_only["status"], "failed", "{read_only}");
    let prepared = PreparedCommand::new(
        &project.path().canonicalize().unwrap(),
        argv,
        ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite),
    )
    .unwrap();
    let result = run_prepared(
        prepared,
        &Cancellation::default(),
        Duration::from_secs(5),
        4096,
    )
    .unwrap();
    assert_eq!(result["status"], "passed", "{result}");
}

#[cfg(target_os = "macos")]
#[test]
fn seatbelt_runtime_read_grants_neither_writes_nor_executable_trust() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let root = base.join("project");
    let scratch = base.join("scratch");
    let etc = base.join("etc");
    let openssl = etc.join("openssl@42");
    let config = openssl.join("openssl.cnf");
    for dir in [
        &root.join(".git"),
        &scratch,
        &openssl,
        &etc.join("openssl@43"),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(&config, "fixture").unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(parse_command(&json!([config]).to_string()).is_err());

    let secret = base.join("credentials");
    fs::write(&secret, "private").unwrap();
    fs::write(openssl.join("private.key"), "private").unwrap();
    fs::write(root.join(".git/config"), "metadata").unwrap();
    symlink(&secret, etc.join("openssl@43/openssl.cnf")).unwrap();
    symlink(&secret, root.join("external")).unwrap();
    symlink(&config, root.join("config-link")).unwrap();

    let profile = sandbox_profile(&root, &scratch, SandboxMode::WorkspaceWrite, &etc, "").unwrap();
    let probe = r#"
import sys
from pathlib import Path
etc = Path(sys.argv[1])
config = etc / 'openssl@42/openssl.cnf'
assert config.read_text() == 'fixture'
def denied(operation, *args):
    try:
        operation(*args)
    except PermissionError:
        return
    raise AssertionError((operation, args))
denied(config.with_name('new').write_text, 'bad')
denied(config.write_text, 'bad')
denied(Path('config-link').write_text, 'bad')
denied(config.unlink)
for path in [config.with_name('private.key'), etc / 'openssl@43/openssl.cnf',
             Path('external'), Path('.git/config')]:
    denied(path.read_text)
    denied(path.write_text, 'bad')
"#;
    let output = Command::new("/usr/bin/sandbox-exec")
        .env_clear()
        .current_dir(&root)
        .args([
            "-p",
            &profile,
            "/opt/homebrew/bin/python3",
            "-IB",
            "-c",
            probe,
        ])
        .arg(&etc)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read_to_string(config).unwrap(), "fixture");
    assert!(!openssl.join("new").exists());
    assert_eq!(fs::read_to_string(secret).unwrap(), "private");
    assert_eq!(
        fs::read_to_string(root.join(".git/config")).unwrap(),
        "metadata"
    );
}
