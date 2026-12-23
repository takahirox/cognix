use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

#[test]
fn absolute_script_outside_system_directories_is_an_eligible_command() {
    let fixture = tempfile::tempdir().unwrap();
    let program = fixture.path().join("program");
    fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        parse_command(&json!([program]).to_string()).unwrap(),
        [program.to_str().unwrap()]
    );
}

#[test]
fn both_profiles_check_config_hard_links_on_each_launch() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let root = base.join("project");
    let scratch = base.join("scratch");
    let config = base.join("config.toml");
    let target = base.join("saved settings");
    let profile = |mode| sandbox_profile(&root, &scratch, mode, Some(&config), "");
    assert!(profile(SandboxMode::ReadOnly).is_ok());

    fs::write(&target, "max_steps = 4").unwrap();
    symlink(&target, &config).unwrap();
    for mode in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite] {
        let rules = profile(mode).unwrap();
        assert!(rules.contains("(allow file-read*)"));
        assert!(rules.contains(&format!("(deny file-read* (literal {}))", quote(&target))));
    }

    // Neither name is in the project, so the project walk cannot detect this.
    fs::hard_link(&target, base.join("other-name")).unwrap();
    for mode in [SandboxMode::ReadOnly, SandboxMode::WorkspaceWrite] {
        assert!(profile(mode).unwrap_err().contains("hard link"));
    }
}
