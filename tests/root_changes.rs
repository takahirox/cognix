use cognix::{Cancellation, runtime::Runtime};
use serde_json::json;
use std::fs;

#[cfg(target_os = "macos")]
#[test]
fn command_refuses_scratch_inside_project() {
    let mut runtime = Runtime::new(
        &std::env::temp_dir(),
        Box::new(|_, _| true),
        Cancellation::default(),
    )
    .unwrap();
    let result = runtime.execute("run_command", json!({"argv":["true"]}));
    assert_eq!(result["status"], "not_run", "{result}");
    assert_eq!(result["executed"], false);
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("scratch directory")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn command_rejects_replaced_project_root() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("project");
    fs::create_dir(&path).unwrap();
    let moved = t.path().join("original");
    let root = path.clone();
    let mut r = Runtime::new(
        &path,
        Box::new(move |_, _| {
            fs::rename(&root, &moved).unwrap();
            fs::create_dir(&root).unwrap();
            true
        }),
        Cancellation::default(),
    )
    .unwrap();
    r.allowed_commands = vec![vec!["/usr/bin/true".into()]];
    let result = r.execute("run_command", json!({"argv":["/usr/bin/true"]}));
    assert_eq!(result["status"], "not_run");
    assert_eq!(result["executed"], false);
    assert!(result["error"].as_str().unwrap().contains("root changed"));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "creates and removes 100,001 project entries"]
fn command_runs_in_large_project() {
    let project = tempfile::tempdir().unwrap();
    let modules = project.path().join("node_modules");
    fs::create_dir(&modules).unwrap();
    for i in 0..100_000 {
        fs::File::create(modules.join(i.to_string())).unwrap();
    }
    let mut runtime = Runtime::new(
        project.path(),
        Box::new(|_, _| true),
        Cancellation::default(),
    )
    .unwrap();
    let result = runtime.execute("run_command", json!({"argv":["/usr/bin/true"]}));
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(result["executed"], true);
}
