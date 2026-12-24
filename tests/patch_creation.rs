use cognix::{
    Cancellation,
    runtime::{Runtime, hash},
    schema,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
};

fn setup() -> (tempfile::TempDir, Runtime) {
    let t = tempfile::tempdir().unwrap();
    let r = Runtime::new(t.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    (t, r)
}
fn create(r: &mut Runtime, path: &str, content: &str) -> Value {
    r.execute(
        "apply_patch",
        json!({"version":2,"changes":[{"op":"add","path":path,"content":content}]}),
    )
}
fn no_staging_files(path: &std::path::Path) {
    assert!(fs::read_dir(path).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".cognix-")
    }));
}

#[test]
fn creation_preview_content_and_evidence() {
    let (t, mut r) = setup();
    fs::create_dir(t.path().join("src")).unwrap();
    fs::write(t.path().join("user-edit"), "preserve").unwrap();
    let target = t.path().join("src/module.rs");
    r.approve = Box::new(move |kind, preview| {
        assert_eq!(kind, "patch");
        assert!(!target.exists());
        assert!(preview.contains("src/module.rs"));
        assert!(preview.contains("--- /dev/null"));
        assert!(preview.contains("+// 日本語 🦀\n"));
        assert!(preview.contains("0 -> 18 bytes"));
        true
    });
    let content = "// 日本語 🦀\n";
    let result = create(&mut r, "src/module.rs", content);
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["executed"], true);
    assert_eq!(result["changes"][0]["path"], "src/module.rs");
    assert_eq!(result["changes"][0]["after_bytes"], content.len());
    assert_eq!(
        result["changes"][0]["after_sha256"],
        hash(content.as_bytes())
    );
    assert_eq!(
        fs::read(t.path().join("src/module.rs")).unwrap(),
        content.as_bytes()
    );
    let info = fs::metadata(t.path().join("src/module.rs")).unwrap();
    assert!(info.is_file());
    assert_eq!(info.nlink(), 1);
    let ordinary = t.path().join("user-edit").metadata().unwrap().mode() & 0o777;
    assert_eq!(info.mode() & 0o777, ordinary);
    assert_eq!(result["changes"][0]["mode"], ordinary);
    assert!(r.modified.contains("src/module.rs"));
    assert_eq!(r.events.last().unwrap()["tool"], "apply_patch");
    assert_eq!(
        r.events.last().unwrap()["arguments"]["changes"][0]["content"],
        content
    );
    assert_eq!(r.events.last().unwrap()["result"], result);
    assert_eq!(
        fs::read_to_string(t.path().join("user-edit")).unwrap(),
        "preserve"
    );
    no_staging_files(&t.path().join("src"));
}

#[test]
fn patch_crosses_ten_thousand_parent_entries_during_publication() {
    let (t, mut r) = setup();
    // Eight additions fill the old listing limit. Staging the ninth exceeded it.
    for i in 0..9_992 {
        fs::File::create(t.path().join(i.to_string())).unwrap();
    }
    let changes: Vec<_> = (0..9)
        .map(|i| json!({"op":"add","path":format!("new{i}"),"content":"added"}))
        .collect();
    let result = r.execute("apply_patch", json!({"version":2,"changes":changes}));
    assert_eq!(result["status"], "ok", "{result}");
    for i in 0..9 {
        assert_eq!(
            fs::read(t.path().join(format!("new{i}"))).unwrap(),
            b"added"
        );
    }
    no_staging_files(t.path());

    let alias = create(&mut r, "NEW8", "collision");
    assert_eq!(alias["reason"], "invalid_arguments", "{alias}");
    assert_eq!(alias["executed"], false);
}

#[test]
fn empty_and_large_content_and_bounded_escaped_preview() {
    let (t, mut r) = setup();
    r.approve = Box::new(|_, preview| {
        assert!(preview.contains("add \"empty\" (0 -> 0 bytes)"));
        true
    });
    assert_eq!(create(&mut r, "empty", "")["status"], "ok");
    assert_eq!(fs::read(t.path().join("empty")).unwrap(), b"");
    r.approve = Box::new(|_, preview| {
        assert!(preview.len() < 10000, "{}", preview.len());
        assert!(preview.contains("preview truncated"));
        assert!(!preview.contains('\u{1b}'));
        assert!(preview.contains("+\\u{1b}"));
        true
    });
    let content = "\u{1b}".repeat(70_000);
    assert_eq!(create(&mut r, "large", &content)["status"], "ok");
    assert_eq!(fs::read_to_string(t.path().join("large")).unwrap(), content);
    no_staging_files(t.path());
}

#[test]
fn schema_and_content_reject_before_approval() {
    let (t, mut r) = setup();
    let tools = schema::tools();
    let def = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "apply_patch")
        .unwrap();
    assert_eq!(def["function"]["parameters"]["additionalProperties"], false);
    assert_eq!(
        def["function"]["parameters"]["required"],
        json!(["changes", "version"])
    );
    assert!(!def.to_string().contains("maxItems"));
    for shape in def["function"]["parameters"]["properties"]["changes"]["items"]["oneOf"]
        .as_array()
        .unwrap()
    {
        let fields = &shape["properties"];
        assert!(fields["content"].get("maxLength").is_none());
        assert!(!fields["edits"].to_string().contains("maxLength"));
    }
    r.approve = Box::new(|_, _| panic!("Invalid call must not ask for approval"));
    let valid = json!({"version":2,"changes":[{"op":"add","path":"new","content":"hello"}]});
    assert!(schema::validate("apply_patch", &valid).is_ok());
    assert!(schema::validate("read_patch_source", &json!({"path":"new"})).is_err());
    for args in [
        json!({"path":"new","content":"hello"}),
        json!({"version":2,"changes":[{"op":"add","path":"new","content":null}]}),
        json!({"version":2,"changes":[{"op":"add","path":"new","content":"x","extra":true}]}),
        json!({"version":2,"changes":[{"op":"add","path":"new","content":"x\0y"}]}),
    ] {
        assert!(schema::validate("apply_patch", &args).is_err());
        let result = r.execute("apply_patch", args);
        assert!(matches!(
            result["status"].as_str(),
            Some("failed" | "limit_reached")
        ));
        assert_eq!(result["executed"], false);
        assert!(result["error"].is_string());
        assert_eq!(r.events.last().unwrap()["result"], result);
    }
    let mut changes: Vec<_> = (0..9)
        .map(|i| json!({"op":"add","path":format!("file{i}"),"content":"new"}))
        .collect();
    changes[8]["content"] = json!("a".repeat(1024 * 1024));
    let result = r.execute("apply_patch", json!({"version":2,"changes":changes}));
    assert_eq!(result["status"], "limit_reached");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Arguments exceed 1 MiB")
    );
    assert_eq!(result["executed"], false);
    let reports = result["changes"].as_array().unwrap();
    assert_eq!(reports.len(), 9);
    assert!(reports.iter().all(|change| change["status"] == "not_run"));
    assert_eq!(fs::read_dir(t.path()).unwrap().count(), 0);
    assert!(r.modified.is_empty());
}

#[test]
fn denial_and_cancellation_leave_no_file() {
    for mode in ["denied", "cancel_before", "cancel_approval"] {
        let (t, mut r) = setup();
        let cancel = r.cancel.clone();
        r.approve = Box::new(move |_, _| {
            assert_ne!(mode, "cancel_before");
            if mode == "cancel_approval" {
                cancel.cancel();
            }
            mode != "denied"
        });
        if mode == "cancel_before" {
            r.cancel.cancel();
        }
        let result = create(&mut r, "new", "content");
        assert_eq!(
            result["status"],
            if mode == "denied" {
                "denied"
            } else {
                "canceled"
            }
        );
        assert_eq!(result["executed"], false);
        assert_eq!(fs::read_dir(t.path()).unwrap().count(), 0);
        assert!(r.modified.is_empty());
        assert_eq!(r.events.last().unwrap()["result"], result);
    }
}

#[test]
fn unsafe_paths_and_invalid_parents() {
    let (t, mut r) = setup();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(t.path().join("nested")).unwrap();
    fs::write(t.path().join("plain"), "original").unwrap();
    symlink(outside.path(), t.path().join("symlink")).unwrap();
    r.approve = Box::new(|_, _| panic!("Unsafe destination must not reach approval"));
    for path in [
        "",
        ".",
        "./",
        "nested/",
        "nested/.",
        "/absolute",
        "../escape",
        "nested/../../escape",
        ".git/config",
        "nested/.GiT/config",
        "bad\0name",
        "symlink/new",
        "plain/new",
    ] {
        let result = create(&mut r, path, "new");
        assert_eq!(result["status"], "failed", "{path}: {result}");
        assert_eq!(result["executed"], false);
    }
    assert_eq!(
        fs::read_to_string(t.path().join("plain")).unwrap(),
        "original"
    );
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(t.path().join("nested")).unwrap().count(), 0);
    assert!(r.modified.is_empty());
}

#[test]
fn all_existing_destination_types_and_duplicates_are_preserved() {
    let (t, mut r) = setup();
    let outside = tempfile::tempdir().unwrap();
    let source = outside.path().join("source");
    fs::write(&source, "outside").unwrap();
    fs::write(t.path().join("file"), "user edit").unwrap();
    fs::create_dir(t.path().join("dir")).unwrap();
    fs::hard_link(&source, t.path().join("hard")).unwrap();
    symlink(&source, t.path().join("link")).unwrap();
    symlink(outside.path().join("missing"), t.path().join("dangling")).unwrap();
    let fifo = std::ffi::CString::new(t.path().join("fifo").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert_eq!(create(&mut r, "created", "first")["status"], "ok");
    r.approve = Box::new(|_, _| panic!("Existing destination must not reach approval"));
    for path in ["file", "dir", "hard", "link", "dangling", "fifo", "created"] {
        let before = fs::symlink_metadata(t.path().join(path)).unwrap();
        let result = create(&mut r, path, "overwrite");
        assert_eq!(result["status"], "failed", "{path}");
        assert_eq!(
            result["policy_refusal"] == true,
            before.is_symlink(),
            "{path}"
        );
        let after = fs::symlink_metadata(t.path().join(path)).unwrap();
        assert_eq!(before.ino(), after.ino());
        assert_eq!(before.mode(), after.mode());
    }
    assert_eq!(
        fs::read_to_string(t.path().join("file")).unwrap(),
        "user edit"
    );
    assert_eq!(
        fs::read_to_string(t.path().join("created")).unwrap(),
        "first"
    );
    assert_eq!(fs::read_to_string(source).unwrap(), "outside");
    no_staging_files(t.path());
}

#[test]
fn destination_and_parent_races_during_approval() {
    for race in ["file", "symlink", "parent", "parent_symlink", "root"] {
        let container = tempfile::tempdir().unwrap();
        let root = container.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        let path = root.clone();
        let moved = container.path().join("original");
        let mut r = Runtime::new(
            &root,
            Box::new(move |_, _| {
                match race {
                    "file" => fs::write(path.join("dir/new"), "racing edit").unwrap(),
                    "symlink" => symlink("missing", path.join("dir/new")).unwrap(),
                    "parent" | "parent_symlink" => {
                        fs::rename(path.join("dir"), path.join("old")).unwrap();
                        if race == "parent" {
                            fs::create_dir(path.join("dir")).unwrap();
                        } else {
                            symlink("old", path.join("dir")).unwrap();
                        }
                    }
                    "root" => {
                        fs::rename(&path, &moved).unwrap();
                        fs::create_dir(&path).unwrap();
                    }
                    _ => unreachable!(),
                }
                true
            }),
            Cancellation::default(),
        )
        .unwrap();
        let result = create(&mut r, "dir/new", "agent");
        assert_eq!(result["status"], "failed", "{race}: {result}");
        assert_eq!(result["executed"], false);
        assert!(r.modified.is_empty());
        match race {
            "file" => assert_eq!(
                fs::read_to_string(root.join("dir/new")).unwrap(),
                "racing edit"
            ),
            "symlink" => assert!(
                root.join("dir/new")
                    .symlink_metadata()
                    .unwrap()
                    .is_symlink()
            ),
            "parent" | "parent_symlink" => {
                assert_eq!(fs::read_dir(root.join("old")).unwrap().count(), 0)
            }
            "root" => assert_eq!(
                fs::read_dir(container.path().join("original/dir"))
                    .unwrap()
                    .count(),
                0
            ),
            _ => unreachable!(),
        }
    }
}
