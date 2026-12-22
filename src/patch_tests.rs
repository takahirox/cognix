use super::*;
use crate::Cancellation;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

fn runtime(root: &Path) -> Runtime {
    Runtime::new(
        root,
        Box::new(|_, _| panic!("Preparation must never request approval")),
        Cancellation::default(),
    )
    .unwrap()
}
fn intent(changes: Value) -> PatchIntent {
    PatchIntent::parse(
        json!({"version":2,"changes":changes})
            .to_string()
            .as_bytes(),
    )
    .unwrap()
}
fn add(path: &str, content: &str) -> Value {
    json!({"op":"add","path":path,"content":content})
}
fn read(r: &mut Runtime, path: &str) -> String {
    r.observe_patch_source(path).unwrap()["sha256"]
        .as_str()
        .unwrap()
        .into()
}
fn update(path: &str, digest: &str, edits: Value) -> Value {
    json!({"op":"update","path":path,"sha256":digest,"edits":edits})
}
fn replace(path: &str, digest: &str, content: &str) -> Value {
    json!({"op":"replace","path":path,"sha256":digest,"content":content})
}
fn edit(old: &str, new: &str) -> Value {
    json!({"old_text":old,"new_text":new})
}
fn write(root: &Path, path: &str, text: &str) {
    fs::write(root.join(path), text).unwrap();
    fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o644)).unwrap();
}

// Snapshot every entry, including hidden entries, directories, symlink targets,
// inode, permissions, uid/gid, links, length, mtime/ctime and file bytes. atime is
// deliberately excluded: ordinary kernel reads may update it on some mounts.
fn snapshot(root: &Path) -> Value {
    fn visit(root: &Path, at: &Path, entries: &mut BTreeMap<String, Value>) {
        let m = at.symlink_metadata().unwrap();
        let name = at.strip_prefix(root).unwrap().to_str().unwrap().to_owned();
        let data = if m.is_file() {
            json!(fs::read(at).unwrap())
        } else if m.file_type().is_symlink() {
            json!(fs::read_link(at).unwrap().to_str().unwrap())
        } else {
            Value::Null
        };
        let mut entry = json!({"metadata":Fingerprint::new(&m),"data":data});
        #[cfg(target_os = "macos")]
        if m.is_file() || m.is_dir() {
            use std::os::macos::fs::MetadataExt as _;
            let fd = File::open(at).unwrap();
            let size = unsafe { libc::flistxattr(fd.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
            assert!(size >= 0);
            let mut names = vec![0u8; size as usize];
            assert_eq!(
                unsafe {
                    libc::flistxattr(fd.as_raw_fd(), names.as_mut_ptr().cast(), names.len(), 0)
                },
                size
            );
            let mut values = BTreeMap::new();
            for name in names.split(|b| *b == 0).filter(|s| !s.is_empty()) {
                let c = CString::new(name).unwrap();
                let n = unsafe {
                    libc::fgetxattr(fd.as_raw_fd(), c.as_ptr(), std::ptr::null_mut(), 0, 0, 0)
                };
                assert!(n >= 0);
                let mut value = vec![0u8; n as usize];
                assert_eq!(
                    unsafe {
                        libc::fgetxattr(
                            fd.as_raw_fd(),
                            c.as_ptr(),
                            value.as_mut_ptr().cast(),
                            value.len(),
                            0,
                            0,
                        )
                    },
                    n
                );
                values.insert(format!("{name:?}"), value);
            }
            entry["xattr_values"] = json!(values);
            entry["flags"] = json!(m.st_flags());
            entry["xattr_names"] = json!(names);
            let mut attrs = libc::attrlist {
                bitmapcount: libc::ATTR_BIT_MAP_COUNT,
                reserved: 0,
                commonattr: libc::ATTR_CMN_EXTENDED_SECURITY,
                volattr: 0,
                dirattr: 0,
                fileattr: 0,
                forkattr: 0,
            };
            let mut acl = vec![0u8; 16384];
            assert_eq!(
                unsafe {
                    libc::fgetattrlist(
                        fd.as_raw_fd(),
                        (&mut attrs as *mut libc::attrlist).cast(),
                        acl.as_mut_ptr().cast(),
                        acl.len(),
                        0,
                    )
                },
                0
            );
            let bytes = u32::from_ne_bytes(acl[..4].try_into().unwrap()) as usize;
            assert!(bytes <= acl.len());
            acl.truncate(bytes);
            entry["acl"] = json!(acl);
        }
        entries.insert(name, entry);
        if m.is_dir() {
            for child in fs::read_dir(at).unwrap() {
                visit(root, &child.unwrap().path(), entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, root, &mut entries);
    json!(entries)
}

#[test]
fn strict_parser_rejects_malformed_closed_contracts() {
    let digest = "a".repeat(64);
    let valid = [
        add("a", ""),
        update("a", &digest, json!([edit("x", "y")])),
        replace("a", &digest, ""),
        json!({"op":"delete","path":"a","sha256":digest}),
        json!({"op":"move","path":"a","to":"b","sha256":digest}),
    ];
    for change in valid {
        assert!(
            PatchIntent::parse(
                json!({"version":2,"changes":[change.clone()]})
                    .to_string()
                    .as_bytes()
            )
            .is_ok()
        );
        for key in change.as_object().unwrap().keys() {
            let mut missing = change.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert_eq!(
                PatchIntent::parse(
                    json!({"version":2,"changes":[missing]})
                        .to_string()
                        .as_bytes()
                )
                .unwrap_err()
                .reason,
                Reason::Shape,
                "missing {key}"
            );
            let mut wrong = change.clone();
            wrong[key] = Value::Null;
            assert_eq!(
                PatchIntent::parse(
                    json!({"version":2,"changes":[wrong]})
                        .to_string()
                        .as_bytes()
                )
                .unwrap_err()
                .reason,
                Reason::Shape,
                "wrong {key}"
            );
        }
        let mut extra = change;
        extra["surprise"] = json!(1);
        assert_eq!(
            PatchIntent::parse(
                json!({"version":2,"changes":[extra]})
                    .to_string()
                    .as_bytes()
            )
            .unwrap_err()
            .reason,
            Reason::Shape
        );
    }
    for edits in [json!([]), json!([edit("x", "y")]), Value::Null] {
        let raw = json!({"version":2,"changes":[{"op":"move","path":"a","to":"b","sha256":digest,"edits":edits}]});
        assert_eq!(
            PatchIntent::parse(raw.to_string().as_bytes())
                .unwrap_err()
                .reason,
            Reason::Shape
        );
    }
    for (value, reason) in [
        (json!({}), Reason::Shape),
        (
            json!({"version":2,"changes":[],"extra":true}),
            Reason::Shape,
        ),
        (
            json!({"version":99,"changes":[add("a", "")]}),
            Reason::Version,
        ),
        (json!({"version":2,"changes":[]}), Reason::Limit),
        (
            json!({"version":2,"changes":[{"op":"copy","path":"a"}]}),
            Reason::Shape,
        ),
        (
            json!({"version":2,"changes":[update("a", &digest, json!([{"old_text":"x","new_text":"y","extra":0}]))]}),
            Reason::Shape,
        ),
        (
            json!({"version":2,"changes":[update("a", &digest, json!([{"old_text":"x"}]))]}),
            Reason::Shape,
        ),
        (
            json!({"version":2,"changes":[update("a", &digest, json!([{"old_text":3,"new_text":"y"}]))]}),
            Reason::Shape,
        ),
    ] {
        assert_eq!(
            PatchIntent::parse(value.to_string().as_bytes())
                .unwrap_err()
                .reason,
            reason,
            "{value}"
        );
    }
    for raw in [
        b"not json".as_slice(),
        br#"{"version":2,"version":2,"changes":[]}"#,
        br#"{"version":2,"changes":[{"op":"add","path":"a","path":"b","content":""}]}"#,
        br#"{"version":2,"changes":[{"op":"add","path":"a","content":"\ud800"}]}"#,
    ] {
        assert!(PatchIntent::parse(raw).is_err());
    }
    assert_eq!(
        PatchIntent::parse(&[0xff]).unwrap_err().reason,
        Reason::Text
    );
    for h in [
        "".into(),
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "g".repeat(64),
    ] {
        let raw = json!({"version":2,"changes":[update("a", &h, json!([edit("x", "y")]))]});
        assert_eq!(
            PatchIntent::parse(raw.to_string().as_bytes())
                .unwrap_err()
                .reason,
            Reason::Hash
        );
    }
}

#[test]
fn parser_limits_paths_text_and_edits() {
    let parse = |changes| {
        PatchIntent::parse(
            json!({"version":2,"changes":changes})
                .to_string()
                .as_bytes(),
        )
    };
    for path in [
        "", "/a", "a/", "a//b", ".", "a/./b", "../a", "a/../b", ".git/x", "a/.GiT/x", "a\0b",
    ] {
        assert_eq!(
            parse(json!([add(path, "")])).unwrap_err().reason,
            Reason::Path,
            "{path:?}"
        );
    }
    let exact_path = format!(
        "{}/{}",
        vec!["a".repeat(127); 31].join("/"),
        "b".repeat(128)
    );
    assert_eq!(exact_path.len(), 4096);
    assert!(parse(json!([add(&exact_path, "")])).is_ok());
    assert_eq!(
        parse(json!([add(&(exact_path + "x"), "")]))
            .unwrap_err()
            .reason,
        Reason::Limit
    );
    assert!(parse(json!([add(&vec!["a"; 32].join("/"), "")])).is_ok());
    assert_eq!(
        parse(json!([add(&vec!["a"; 33].join("/"), "")]))
            .unwrap_err()
            .reason,
        Reason::Limit
    );
    assert!(
        parse(json!(
            (0..8)
                .map(|i| add(&format!("f{i}"), ""))
                .collect::<Vec<_>>()
        ))
        .is_ok()
    );
    assert_eq!(
        parse(json!(
            (0..9)
                .map(|i| add(&format!("f{i}"), ""))
                .collect::<Vec<_>>()
        ))
        .unwrap_err()
        .reason,
        Reason::Limit
    );
    assert!(parse(json!([add("a", &"é".repeat(FILE_BYTES / 2))])).is_ok());
    assert_eq!(
        parse(json!([add("a", &"é".repeat(FILE_BYTES / 2 + 1))]))
            .unwrap_err()
            .reason,
        Reason::Limit
    );
    assert_eq!(
        parse(json!([add("a", "a\0b")])).unwrap_err().reason,
        Reason::Text
    );
    for edits in [
        json!([]),
        json!([edit("", "x")]),
        json!([edit("x", "x")]),
        json!([edit("x", "\0")]),
        json!([edit("\0", "x")]),
    ] {
        assert!(parse(json!([update("a", &"0".repeat(64), edits)])).is_err());
    }
    for n in [16, 17] {
        let edits: Vec<_> = (0..n).map(|i| edit(&format!("x{i}"), "y")).collect();
        assert_eq!(
            parse(json!([update("a", &"0".repeat(64), json!(edits))])).is_ok(),
            n == 16
        );
    }
    let mut raw = json!({"version":2,"changes":[add("a", "")]})
        .to_string()
        .into_bytes();
    raw.resize(ARG_BYTES, b' ');
    assert!(PatchIntent::parse(&raw).is_ok());
    raw.push(b' ');
    assert_eq!(PatchIntent::parse(&raw).unwrap_err().reason, Reason::Limit);
    for n in [4, 5] {
        let changes: Vec<_> = (0..n)
            .map(|i| {
                if i == 0 {
                    replace("existing", &"0".repeat(64), &"x".repeat(FILE_BYTES))
                } else {
                    add(&format!("a{i}"), &"x".repeat(FILE_BYTES))
                }
            })
            .collect();
        assert_eq!(parse(json!(changes)).is_ok(), n == 4);
    }
}

#[test]
fn exact_original_bytes_handle_overlaps_ambiguity_and_noops() {
    let apply = |before: &str, es: Value| {
        let edits: Vec<Edit> = serde_json::from_value(es).unwrap();
        edited(before, &edits, "test")
    };
    assert_eq!(
        apply(
            "a\r\nb c",
            json!([edit("c", "a"), edit("a", "c"), edit("b", "β")])
        )
        .unwrap(),
        "c\r\nβ a"
    );
    assert_eq!(
        apply("abc", json!([edit("a", "b"), edit("b", "c")])).unwrap(),
        "bcc"
    );
    for (before, es) in [
        ("aaa", json!([edit("aa", "b")])),
        ("ééé", json!([edit("éé", "b")])),
        ("abc", json!([edit("ab", "x"), edit("bc", "y")])),
        ("abc", json!([edit("a", "x"), edit("a", "y")])),
        ("abc", json!([edit("z", "x")])),
        ("ab", json!([edit("a", "ab"), edit("b", "")])),
        ("a\r\n", json!([edit("a\n", "b\n")])),
        ("", json!([edit("x", "y")])),
    ] {
        assert_eq!(apply(before, es).unwrap_err().reason, Reason::Edit);
    }
    assert_eq!(
        apply("a", json!([edit("a", &"x".repeat(FILE_BYTES))]))
            .unwrap()
            .len(),
        FILE_BYTES
    );
    // Individually legal replacements can exceed the resulting-file limit.
    assert_eq!(
        apply("ab", json!([edit("a", &"x".repeat(FILE_BYTES))]))
            .unwrap_err()
            .reason,
        Reason::Limit
    );
}

#[test]
fn long_paths_leave_room_for_marker_recovery_guidance() {
    let directory = format!("{}/", "あ".repeat(60));
    let path = format!("{}file.ts", directory.repeat(18));
    let args = json!({"version":2,"changes":[add(&path, "[... omitted ...]")]});
    let failure = PatchIntent::parse(args.to_string().as_bytes()).unwrap_err();
    assert_eq!(failure.location, path);
    let report = failure.report();
    let message = report["error"].as_str().unwrap();
    assert!(message.chars().count() <= 1000);
    assert!(message.starts_with("\"あ"));
    assert!(message.contains("Internal omission marker"));
    assert!(message.contains("read_patch_source"));
}

#[test]
fn marker_checks_resume_after_literals_and_comments() {
    let marker = "[... omitted ...]";
    let examples = format!(
        r##"label = "escaped \" {marker}" # {marker}
<!-- {marker} -->
/* {marker} */ log('{marker}', `{marker}`);
let raw = r#"{marker}"#;"##
    );
    validate_publication(&examples, "", &[], "file").unwrap();
    let before = format!("{examples} const count = [... gap ...];");
    let edits = serde_json::from_value::<Vec<Edit>>(json!([edit("gap", "omitted")])).unwrap();
    assert_eq!(
        edited(&before, &edits, "file").unwrap_err().reason,
        Reason::Text
    );
}

#[test]
fn marker_checks_use_the_target_path_for_adds_and_replacements() {
    let marker = "[... omitted ...]";
    let digest = "0".repeat(64);
    intent(json!([
        add("docs/HELP.MD", &format!("  ~~~text\n{marker}\n  ~~~~\n")),
        add(
            "src/help.rs",
            &format!("const HELP: &str = r#\"Example \"only\":\n{marker}\n\"#;")
        ),
        replace(
            "label.ts",
            &digest,
            r"const s = `\${escaped} ${{n: 1}.n} [... omitted ...]`;"
        ),
        replace(
            "count.py",
            &digest,
            &format!("count = total // 2  # never use {marker}")
        ),
        add(
            "example.py",
            "help = rf'''{{[... omitted ...]}}\n{value} example: [... omitted ...]'''",
        ),
        add("build.sh", &format!("ls src/*.rs # avoid {marker}\n")),
        add("count.c", "#define COUNT /* avoid [... omitted ...] */ 42"),
    ]));
    intent(json!([
        add(
            "example.js",
            r"const example = /[... omitted ...]/; /* [... omitted ...] */"
        ),
        add("block.js", "if (ok) {} /[... omitted ...]/.test(name);"),
        add(
            "ready.ts",
            "async function ready(): Promise<void> {}\n/[... omitted ...]/.test(name);"
        ),
        add(
            "class.js",
            "export default class Example extends mixin(Base) {}\n/[... omitted ...]/.test(name);"
        ),
        add("example.css", "/* Example: [... omitted ...] */"),
        add("example.sh", r#"echo "\$(([... omitted ...]))""#),
        add(
            "generic.tsx",
            "const id = <T,>(x: T) => x; // [... omitted ...]"
        ),
        add(
            "example.tsx",
            "const view = <><b>Test</b>{/[... omitted ...]/.source}<br /></>; // [... omitted ...]"
        ),
    ]));
    intent(json!([
        add("bullet.md", &format!("+ ~~~text\n  {marker}\n  ~~~\n")),
        add(
            "item.md",
            &format!("* Example:\n\n  ```\n  {marker}\n  ```\n")
        ),
        add(
            "callback.js",
            "const test = () => { function ready() {} /[... omitted ...]/.test(path); };",
        ),
        add(
            "match.ts",
            "const test = () => /[... omitted ...]/.test(path);"
        ),
        add(
            "nested.js",
            "const run = function named() { function ready() {} /[... omitted ...]/.test(name); };"
        ),
        add(
            "flow.yaml",
            r#"labels: ["[... omitted ...]", 'It''s [... omitted ...]']"#
        ),
        add(
            "queued.sh",
            "cat <<-ONE <<'TWO'\n\tIt's ready\n\tONE\n[... omitted ...]\nTWO\n"
        ),
    ]));
    intent(json!([
        add(
            "notes.txt",
            "url = https://example.com // avoid [... omitted ...]"
        ),
        add("span.md", "Example: ``a `[... omitted ...]` value``"),
        add(
            "spread.js",
            "const parts = [.../[... omitted ...]/.source];"
        ),
        add(
            "matches.js",
            "async function scan() { for await (const of of /[... omitted ...]/.source) log(of); }"
        ),
        add(
            "commands.sh",
            r#"echo 'Example:
$(expr [... omitted ...])' "\`expr [... omitted ...]\`" `echo '[... omitted ...]'`"#
        ),
        add(
            "quoted.bash",
            r#"echo "$(echo $'don\'t paste [... omitted ...]')""#
        ),
    ]));
    for change in [
        replace(
            "alias.ts",
            &digest,
            "const n = 1\nexport type Id = string\n/[/*]/.test(name)\nconst id = [... omitted ...];",
        ),
        add(
            "ratio.ts",
            "type Names = Array<string>\nconst ratio = total\n / [... omitted ...] / scale;",
        ),
        add("plain.yml", "- Don't put [... omitted ...] in 'plain text'"),
        add("escaped.sh", r"echo ok\;# [... omitted ...]"),
        add("shift.sh", "count=$((1 << 2+[... omitted ...]))"),
        add(
            "expand.sh",
            "cat <<EOF\nIt's $((1 + [... omitted ...]))\nEOF\n",
        ),
        add(
            "files.yml",
            &format!("include: src/*.ts\ncount: {marker}\nexclude: dist/*/index.ts"),
        ),
        replace(
            "build",
            &digest,
            &format!("ls src/*.ts\necho {marker}\nls dist/*/index.ts\n"),
        ),
        add(
            "callback.js",
            "test('path', () => { function ready() {} /[/*]/.test(path); const n = [... omitted ...]; });",
        ),
        replace(
            "callback.ts",
            &digest,
            "test('path', () => { function ready() {} /[/*]/.test(path); const n = [... omitted ...]; });",
        ),
        add("unclosed.md", &format!("- ~~~text\n  {marker}\n")),
        add("dedent.md", &format!("* ```text\n{marker}\n  ```\n")),
        add(
            "ratio.js",
            &format!("export default {{}} / {marker} / scale;"),
        ),
        add(
            "types.ts",
            &format!(
                "export {{}}\nexport type {{Item}} from './items'\n/[/*]/.test(name);\n{marker}"
            ),
        ),
        add("span.md", &format!("``example`` {marker}")),
        add("span.md", &format!("``example {marker}`")),
        add(
            "list.md",
            &format!("10. Example:\n\n    ~~~\n    text\n    ~~~\n{marker}"),
        ),
        add(
            "list.md",
            &format!("10. Example:\n\n    ~~~\n{marker}\n    ~~~\n"),
        ),
        add("src/count.py", &format!("count = total // {marker}")),
        add(
            "label.py",
            "label = Fr'''count:\n{value:#x} {f'{[... omitted ...]}'}'''",
        ),
        add("help.py", "'''example\ntext'''\ncount = [... omitted ...]"),
        add(
            "count.js",
            "const count = total.default / [... omitted ...] / scale;",
        ),
        add("ratio.js", "const ratio = {} / [... omitted ...] / scale;"),
        add("ratio.js", "const ratio = of / [... omitted ...] / scale;"),
        add(
            "ratio.js",
            "const ratio = total\n / [... omitted ...] / scale;",
        ),
        add("array.bash", r#"echo "${#items[1 + [... omitted ...]]}""#),
        add(
            "help.toml",
            "help = '''Example:\ntext\n'''\ncount = [... omitted ...]",
        ),
        add(
            "example.cpp",
            "auto s = u8R\"(example\ntext)\"; auto n = [... omitted ...];",
        ),
        add("quote.md", "> ~~~\n> example\n[... omitted ...]\n> ~~~\n"),
        add("command.sh", "echo `expr [... omitted ...] + 1`"),
        add("escaped.sh", r#"echo "$(echo \) [... omitted ...])""#),
        add(
            "ratio.js",
            "const ratio = function ready() {} / [... omitted ...] / scale;",
        ),
        add(
            "ratio.js",
            "const ratio = class Ready {} / [... omitted ...] / scale;",
        ),
        add(
            "ready.ts",
            "export default async function ready() {}\n/[/*]/.test(name);\nconst n = [... omitted ...];",
        ),
        add(
            "example.go",
            "const help = `example\n[... omitted ...]\\`\nvar n = [... omitted ...]\n",
        ),
        add(
            "label.tsx",
            "const view = <p>https://example.com <Label n={{value: [... omitted ...]}} /></p>;",
        ),
        add(
            "pattern.js",
            r"if (ready()) /a\/[//]/.test(input); const count = [... omitted ...];",
        ),
        replace(
            "build/Makefile",
            &digest,
            &format!("sources = $(wildcard src/*.rs)\n{marker}"),
        ),
        add("patterns", &format!("dist/*\n{marker}\n")),
        add("paths.gitignore", &format!("dist/*\n{marker}\n*/cache\n")),
        add(
            "labels.rs",
            &format!("/* outer /* nested */ {marker} */ let quote = '\"'; let n = {marker};"),
        ),
        add(
            "label.ts",
            "const s = `${render({n: 1}, `${[... omitted ...]}`)}`;",
        ),
        add(
            "help.rs",
            &format!("let help = \"Example:\n{marker}\"; let n = {marker};"),
        ),
        add("README.md", &format!("```\n{marker}\n```\n{marker}\n")),
        add("README.md", &format!("~~~~\n{marker}\n~~~\n")),
    ] {
        let args = json!({"version":2,"changes":[change]}).to_string();
        assert_eq!(
            PatchIntent::parse(args.as_bytes()).unwrap_err().reason,
            Reason::Text,
            "{args}"
        );
    }
}

#[test]
fn marker_lines_can_shift_but_removing_a_comment_prefix_exposes_a_new_one() {
    let original = "start\r\n  [... omitted ...] \r\n// [... omitted ...]\n";
    let apply = |edits: Value| {
        let edits: Vec<Edit> = serde_json::from_value(edits).unwrap();
        edited(original, &edits, "file")
    };
    assert_eq!(
        apply(json!([edit("start", "longer header")])).unwrap(),
        original.replace("start", "longer header")
    );
    let exposed = apply(json!([
        edit("  [... omitted ...] ", "fixed"),
        edit("// ", "")
    ]));
    assert_eq!(exposed.unwrap_err().reason, Reason::Text);
}

#[test]
fn mixed_plan_and_preview_are_golden_deterministic_and_read_only() {
    let t = tempfile::tempdir().unwrap();
    write(t.path(), "update", "mod old;\n");
    write(t.path(), "delete", "gone\n");
    write(t.path(), "old", "before\n");
    fs::create_dir(t.path().join(".hidden")).unwrap();
    write(t.path(), ".hidden/keep", "unchanged");
    let mut r = runtime(t.path());
    let u = read(&mut r, "update");
    let d = read(&mut r, "delete");
    let m = read(&mut r, "old");
    let request = intent(json!([
        add("new/shared/add", "new\n"), update("update", &u, json!([edit("old", "moved")])),
        {"op":"delete","path":"delete","sha256":d},
        {"op":"move","path":"old","to":"new/shared/moved","sha256":m}
    ]));
    let before = snapshot(t.path());
    let events = r.events.clone();
    let reads = r.patch_reads.clone();
    let plan = r.prepare_patch(&request).unwrap();
    let second = r.prepare_patch(&request).unwrap();
    assert_eq!(plan.inspect(), second.inspect());
    assert_eq!(plan.digest(), second.digest());
    assert_eq!(plan.preview(), second.preview());
    assert_eq!(snapshot(t.path()), before);
    assert_eq!(r.events, events);
    assert_eq!(r.patch_reads, reads);
    assert!(r.modified.is_empty());
    let mut projected = plan.inspect();
    assert_eq!(
        projected["root"]["identity"],
        json!(Identity::new(&t.path().metadata().unwrap()))
    );
    for op in projected["operations"].as_array_mut().unwrap() {
        if let Some(before) = op["before"].as_object_mut() {
            before.remove("state");
            let observed = before.remove("metadata").unwrap();
            assert_eq!(observed["xattrs"]["status"], "observed");
            assert_eq!(observed["acl"]["status"], "observed");
            assert_eq!(observed["flags"]["status"], "observed");
        }
    }
    projected.as_object_mut().unwrap().remove("root");
    assert_eq!(
        projected,
        json!({
        "version":2,"parents":{}, "new_directories":[{"path":"new","first_change":0,"mode":448},{"path":"new/shared","first_change":0,"mode":448}],
            "operations":[
                {"op":"add","path":"new/shared/add","to":null,"before":null,"after":"new\n","after_sha256":hash(b"new\n"),"before_bytes":0,"after_bytes":4,"destination_absent":true,"mode":384,"edits":[],"constraints":["establish destination metadata/inheritance support before writes; create 0600 subject to umask"]},
                {"op":"update","path":"update","to":null,"before":{"content":"mod old;\n","sha256":u},"after":"mod moved;\n","after_sha256":hash(b"mod moved;\n"),"before_bytes":9,"after_bytes":11,"destination_absent":false,"mode":420,"edits":[edit("old","moved")],"constraints":["establish metadata support before writes; safely preserve source mode, flags, ACLs and xattrs or refuse execution"]},
                {"op":"delete","path":"delete","to":null,"before":{"content":"gone\n","sha256":d},"after":null,"after_sha256":null,"before_bytes":5,"after_bytes":0,"destination_absent":false,"mode":null,"edits":[],"constraints":["establish metadata support before unlink; revalidate source mode, flags, ACLs and xattrs or refuse execution"]},
                {"op":"move","path":"old","to":"new/shared/moved","before":{"content":"before\n","sha256":m},"after":"before\n","after_sha256":m,"before_bytes":7,"after_bytes":7,"destination_absent":true,"mode":420,"edits":[],"constraints":["establish metadata support before destination writes; safely preserve source mode, flags, ACLs and xattrs or refuse execution; revalidate before source unlink"]}
            ],"total_result_bytes":22,"constraints":[
                "not authorization; explicit consent to exact digest required", "revalidate whole plan after consent and each operation before mutation",
                "recheck anchored root, parent/source identities, metadata and hashes, and every absence", "exclusive parent creation (0700) and destination publication; no clobber",
                "sequential commits; record plan-owned directories and each committed substep; no rollback", "metadata support required before any write; safely preserve source attributes or refuse execution; add mode 0600 subject to umask"]
        })
    );
    let mut preview = plan
        .preview()
        .replace(&plan.digest(), "DIGEST")
        .replace(&m, "MOVE_HASH");
    for op in &plan.operations {
        if let Some(source) = &op.before {
            preview = preview.replace(&source.metadata.summary(), "METADATA");
        }
    }
    assert_eq!(
        preview,
        concat!(
            "Patch plan DIGEST (not authorization)\n",
            "mkdir \"new\" (0700 subject to umask; change 0)\n",
            "mkdir \"new/shared\" (0700 subject to umask; change 0)\n",
            "0: add \"new/shared/add\" (0 -> 4 bytes)\n",
            "  constraint: establish destination metadata/inheritance support before writes; create 0600 subject to umask\n",
            "1: update \"update\" (9 -> 11 bytes)\n",
            "  metadata: METADATA\n",
            "  constraint: establish metadata support before writes; safely preserve source mode, flags, ACLs and xattrs or refuse execution\n",
            "2: delete \"delete\" (5 -> 0 bytes)\n",
            "  metadata: METADATA\n",
            "  constraint: establish metadata support before unlink; revalidate source mode, flags, ACLs and xattrs or refuse execution\n",
            "3: move \"old\" -> \"new/shared/moved\" (7 -> 7 bytes)\n",
            "  unchanged content: sha256 MOVE_HASH (7 bytes)\n",
            "  metadata: METADATA\n",
            "  constraint: establish metadata support before destination writes; safely preserve source mode, flags, ACLs and xattrs or refuse execution; revalidate before source unlink\n",
            "Content diffs (8192 escaped-character budget):\n",
            "--- /dev/null\n+++ new/shared/add\n@@ -0,0 +1 @@\n+new\n",
            "--- update\n+++ update\n@@ -1 +1 @@\n-mod old;\n+mod moved;\n",
            "--- delete\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n",
        )
    );
    let mut copy = plan.inspect();
    copy["operations"][0]["after"] = json!("tampered");
    assert_eq!(plan.digest(), second.digest());
}

#[test]
fn preview_has_all_paths_and_directories_when_content_is_truncated() {
    let t = tempfile::tempdir().unwrap();
    write(t.path(), "old", "unchanged\n");
    let mut r = runtime(t.path());
    let h = read(&mut r, "old");
    let before = snapshot(t.path());
    let weird = "esc\x1b[31m\n\u{202e}file";
    let p = r
        .prepare_patch(&intent(json!([
            add("nested/big", &"x\n".repeat(FILE_BYTES / 2)),
            add(weird, "\x1b\r\t\u{202e}"),
            {"op":"move","path":"old","to":"nested/moved","sha256":h}
        ])))
        .unwrap();
    let preview = p.preview();
    assert_eq!(snapshot(t.path()), before);
    assert!(preview.contains("truncated"));
    assert!(preview.contains("move \"old\" -> \"nested/moved\""));
    assert!(preview.contains(&format!("unchanged content: sha256 {h} (10 bytes)")));
    assert!(preview.contains("metadata:"));
    assert!(
        preview.contains("safely preserve source mode, flags, ACLs and xattrs or refuse execution")
    );
    assert!(preview.contains(&quoted(weird)));
    assert!(preview.contains("mkdir \"nested\""));
    assert!(!preview.contains('\x1b'));
    assert!(!preview.contains('\r'));
    assert!(!preview.contains('\u{202e}'));
    assert!(preview.chars().count() < PREVIEW_CHARS + 2500);
    let complete = p.complete_escaped();
    assert!(!complete.contains('\x1b'));
    assert!(!complete.contains('\n'));
    assert!(!complete.contains('\u{202e}'));
    assert_eq!(p.inspect()["operations"][1]["after"], "\x1b\r\t\u{202e}");
}

#[test]
fn successful_native_add_plan_keeps_full_tree_and_metadata_unchanged() {
    let t = tempfile::tempdir().unwrap();
    fs::create_dir(t.path().join("existing")).unwrap();
    fs::create_dir(t.path().join(".hidden")).unwrap();
    write(t.path(), ".hidden/keep", "unchanged");
    let r = runtime(t.path());
    let request = intent(json!([
        add("existing/shared/a", "a\n"),
        add("existing/shared/b", ""),
        add(".new/empty", "")
    ]));
    let before = snapshot(t.path());
    let plan = r.prepare_patch(&request).unwrap();
    let repeat = r.prepare_patch(&request).unwrap();
    assert_eq!(plan.inspect(), repeat.inspect());
    assert_eq!(plan.preview(), repeat.preview());
    assert_eq!(
        plan.inspect()["new_directories"],
        json!([
            {"path":"existing/shared","first_change":0,"mode":448},
            {"path":".new","first_change":2,"mode":448}
        ])
    );
    assert_eq!(
        plan.inspect()["parents"]["existing"],
        json!(Fingerprint::new(
            &t.path().join("existing").metadata().unwrap()
        ))
    );
    assert_eq!(snapshot(t.path()), before);
    assert!(r.events.is_empty());
    assert!(r.modified.is_empty());
}

#[test]
fn source_substitution_and_special_parent_modes_are_refused_without_effects() {
    let t = tempfile::tempdir().unwrap();
    write(t.path(), "source", "old");
    let mut r = runtime(t.path());
    let h = read(&mut r, "source");
    fs::rename(t.path().join("source"), t.path().join("held-source")).unwrap();
    symlink("held-source", t.path().join("source")).unwrap();
    let before = snapshot(t.path());
    assert!(
        r.prepare_patch(&intent(json!([update(
            "source",
            &h,
            json!([edit("old", "new")])
        )])))
        .is_err()
    );
    assert_eq!(snapshot(t.path()), before);
    fs::create_dir(t.path().join("special")).unwrap();
    fs::set_permissions(t.path().join("special"), fs::Permissions::from_mode(0o2700)).unwrap();
    let before = snapshot(t.path());
    assert_eq!(
        r.prepare_patch(&intent(json!([add("special/new", "")])))
            .unwrap_err()
            .reason,
        Reason::UnsupportedMetadata
    );
    assert_eq!(snapshot(t.path()), before);
}

#[test]
fn conflicts_dependencies_cycles_prefixes_and_aliases_are_rejected() {
    let h = "a".repeat(64);
    for changes in [
        json!([add("a", ""), add("a", "")]),
        json!([add("a", ""), add("A", "")]),
        json!([add("a", ""), add("a/b", "")]),
        json!([add("a/b", ""), add("A", "")]),
        json!([add("é", ""), add("e\u{301}", "")]),
        json!([{"op":"move","path":"a","to":"b","sha256":h},{"op":"move","path":"b","to":"a","sha256":h}]),
        json!([{"op":"move","path":"a","to":"A","sha256":h}]),
        json!([{"op":"move","path":"a","to":"b","sha256":h}, update("a", &h, json!([edit("x", "y")]))]),
        json!([{"op":"move","path":"a","to":"b","sha256":h}, update("b", &h, json!([edit("x", "y")]))]),
        json!([add("a", ""), update("a", &h, json!([edit("x", "y")]))]),
        json!([{"op":"delete","path":"a","sha256":h},add("a", "")]),
    ] {
        assert_eq!(
            PatchIntent::parse(
                json!({"version":2,"changes":changes})
                    .to_string()
                    .as_bytes()
            )
            .unwrap_err()
            .reason,
            Reason::Conflict
        );
    }
    let t = tempfile::tempdir().unwrap();
    let r = runtime(t.path());
    // Missing shared parents cannot use ambiguous spellings either.
    for changes in [
        json!([add("New/a", ""), add("new/b", "")]),
        json!([add("é/a", ""), add("e\u{301}/b", "")]),
    ] {
        let before = snapshot(t.path());
        assert_eq!(
            r.prepare_patch(&intent(changes)).unwrap_err().reason,
            Reason::Conflict
        );
        assert_eq!(snapshot(t.path()), before);
    }
    // Establish real volume behavior rather than assuming string equality.
    write(t.path(), "Case", "x");
    write(t.path(), "é", "x");
    let case_aliases = fs::metadata(t.path().join("case")).is_ok();
    let unicode_aliases = fs::metadata(t.path().join("e\u{301}")).is_ok();
    eprintln!(
        "Actual test volume aliases: case={case_aliases}, canonical_unicode={unicode_aliases}"
    );
    for dest in ["case", "e\u{301}"] {
        assert_eq!(
            r.prepare_patch(&intent(json!([add(dest, "")])))
                .unwrap_err()
                .reason,
            Reason::Conflict
        );
    }
    if case_aliases {
        assert_eq!(
            Identity::new(&t.path().join("case").metadata().unwrap()),
            Identity::new(&t.path().join("Case").metadata().unwrap())
        );
    }
    if unicode_aliases {
        assert_eq!(
            Identity::new(&t.path().join("é").metadata().unwrap()),
            Identity::new(&t.path().join("e\u{301}").metadata().unwrap())
        );
    }
}

#[test]
fn real_filesystem_refusals_have_no_effects() {
    let t = tempfile::tempdir().unwrap();
    let mut r = runtime(t.path());
    write(t.path(), "source", "x");
    fs::create_dir(t.path().join("dir")).unwrap();
    symlink("absent", t.path().join("dangling")).unwrap();
    symlink("dir", t.path().join("linked")).unwrap();
    fs::hard_link(t.path().join("source"), t.path().join("hard")).unwrap();
    let c = CString::new(t.path().join("fifo").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let digest = hash(b"x");
    for path in ["source", "hard", "fifo", "dir", "dangling"] {
        assert!(r.observe_patch_source(path).is_err());
    }
    for path in [
        "source",
        "dir",
        "dangling",
        "linked/file",
        "fifo",
        "source/file",
    ] {
        let before = snapshot(t.path());
        assert!(
            r.prepare_patch(&intent(json!([add(path, "x")]))).is_err(),
            "{path}"
        );
        assert_eq!(snapshot(t.path()), before, "{path}");
    }
    assert_eq!(
        r.prepare_patch(&intent(json!([update(
            "source",
            &digest,
            json!([edit("x", "y")])
        )])))
        .unwrap_err()
        .reason,
        Reason::ReadRequired
    );
    write(t.path(), "ordinary", "x");
    let h = read(&mut r, "ordinary");
    fs::hard_link(t.path().join("ordinary"), t.path().join("new-hard")).unwrap();
    let before = snapshot(t.path());
    assert!(
        r.prepare_patch(&intent(json!([update(
            "ordinary",
            &h,
            json!([edit("x", "y")])
        )])))
        .is_err()
    );
    assert_eq!(snapshot(t.path()), before);
}

#[test]
fn stale_hash_identity_read_evidence_and_root_are_rejected() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("root");
    fs::create_dir(&root).unwrap();
    write(&root, "a", "old");
    let mut r = runtime(&root);
    let digest = read(&mut r, "a");
    let request = intent(json!([update("a", &digest, json!([edit("old", "new")]))]));
    write(&root, "a", "changed");
    let before = snapshot(&root);
    assert_eq!(
        r.prepare_patch(&request).unwrap_err().reason,
        Reason::StaleState
    );
    assert_eq!(snapshot(&root), before);
    write(&root, "a", "old");
    read(&mut r, "a");
    fs::rename(root.join("a"), root.join("held-inode")).unwrap();
    write(&root, "a", "old");
    assert_eq!(
        r.prepare_patch(&request).unwrap_err().reason,
        Reason::StaleState
    );
    read(&mut r, "a");
    r.patch_reads.remove("a");
    assert_eq!(
        r.prepare_patch(&request).unwrap_err().reason,
        Reason::ReadRequired
    );
    write(&root, "never-read", "old");
    assert_eq!(
        r.prepare_patch(&intent(json!([update(
            "never-read",
            &hash(b"old"),
            json!([edit("old", "new")])
        )])))
        .unwrap_err()
        .reason,
        Reason::ReadRequired
    );
    fs::rename(&root, t.path().join("moved-root")).unwrap();
    fs::create_dir(&root).unwrap();
    assert_eq!(
        r.prepare_patch(&intent(json!([add("new", "")])))
            .unwrap_err()
            .reason,
        Reason::StaleState
    );
}

#[test]
fn changed_state_between_inspections_never_becomes_a_plan() {
    for race in [
        "source-bytes",
        "source-inode",
        "parent",
        "root",
        "new-parent",
        "destination",
        "metadata",
    ] {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        write(&root, "dir/source", "old");
        let mut r = runtime(&root);
        let h = read(&mut r, "dir/source");
        let mut changes = vec![add("new/child", "new"), add("dir/add", "")];
        if race.starts_with("source-") || race == "metadata" {
            changes.push(update("dir/source", &h, json!([edit("old", "new")])));
            let before = snapshot(&root);
            r.prepare_patch(&intent(json!(changes.clone()))).unwrap();
            assert_eq!(snapshot(&root), before);
        }
        let request = intent(json!(changes));
        let mut called = false;
        let mut after_race = None;
        let result = r.prepare_patch_checked(&request, || {
            called = true;
            match race {
                "source-bytes" => write(&root, "dir/source", "modified"),
                "source-inode" => {
                    fs::rename(root.join("dir/source"), root.join("dir/held")).unwrap();
                    write(&root, "dir/source", "old");
                }
                "parent" => {
                    fs::rename(root.join("dir"), root.join("old-dir")).unwrap();
                    fs::create_dir(root.join("dir")).unwrap();
                    write(&root, "dir/source", "old");
                }
                "root" => {
                    fs::rename(&root, t.path().join("held-root")).unwrap();
                    fs::create_dir(&root).unwrap();
                }
                "new-parent" => fs::create_dir(root.join("new")).unwrap(),
                "destination" => write(&root, "dir/add", "user"),
                "metadata" => {
                    fs::set_permissions(root.join("dir/source"), fs::Permissions::from_mode(0o600))
                        .unwrap()
                }
                _ => unreachable!(),
            }
            after_race = Some(snapshot(&root));
        });
        assert!(called, "race hook must be reached: {race}");
        assert!(result.is_err(), "{race}");
        assert_eq!(snapshot(&root), after_race.unwrap(), "{race}");
        if race.starts_with("source-") || race == "metadata" {
            assert_eq!(result.unwrap_err().reason, Reason::StaleState, "{race}");
        }
        eprintln!("PASS native between-inspection race: {race}");
        assert!(r.modified.is_empty());
        assert!(!root.join("new/child").exists());
    }
}

#[test]
fn all_planning_limits_and_shared_parent_order_are_enforced() {
    let t = tempfile::tempdir().unwrap();
    let r = runtime(t.path());
    let long = vec!["d"; 31].join("/") + "/f";
    let plan = r
        .prepare_patch(&intent(json!([add(&long, ""), add("z/f", "")])))
        .unwrap();
    assert_eq!(
        plan.inspect()["new_directories"].as_array().unwrap().len(),
        32
    );
    assert_eq!(plan.inspect()["new_directories"][31]["first_change"], 1);
    assert_eq!(
        r.prepare_patch(&intent(json!([
            add(&long, ""),
            add("z/f", ""),
            add("w/f", "")
        ])))
        .unwrap_err()
        .reason,
        Reason::Limit
    );
    assert!(
        r.prepare_patch(&intent(json!([add(
            &format!("missing/{}", "x".repeat(256)),
            ""
        )])))
        .is_err()
    );
    assert!(
        r.prepare_patch(&intent(json!([add(
            &format!("{}/child", "x".repeat(256)),
            ""
        )])))
        .is_err()
    );
    let mut r = runtime(t.path());
    let mut changes = Vec::new();
    for i in 0..5 {
        let path = format!("f{i}");
        write(t.path(), &path, &"x".repeat(FILE_BYTES));
        let h = read(&mut r, &path);
        changes.push(json!({"op":"move","path":path,"to":format!("dest{i}"),"sha256":h}));
    }
    let before = snapshot(t.path());
    let plan = r.prepare_patch(&intent(json!(changes[..4]))).unwrap();
    assert_eq!(plan.total_result_bytes, TOTAL_BYTES);
    assert!(
        plan.operations
            .iter()
            .all(|op| op.after_sha256.as_ref() == op.before.as_ref().map(|b| &b.sha256))
    );
    assert_eq!(
        r.prepare_patch(&intent(json!(changes))).unwrap_err().reason,
        Reason::Limit
    );
    eprintln!("PASS native unchanged-move aggregate boundary: 256 KiB accepted; 320 KiB refused");
    assert_eq!(snapshot(t.path()), before);
}

#[test]
fn source_special_mode_is_observed_and_invalid_text_fails_closed() {
    let t = tempfile::tempdir().unwrap();
    let mut r = runtime(t.path());
    write(t.path(), "mode", "x");
    fs::set_permissions(t.path().join("mode"), fs::Permissions::from_mode(0o4644)).unwrap();
    let h = read(&mut r, "mode");
    let before = snapshot(t.path());
    let plan = r
        .prepare_patch(&intent(json!([update(
            "mode",
            &h,
            json!([edit("x", "y")])
        )])))
        .unwrap();
    assert_eq!(
        plan.inspect()["operations"][0]["before"]["metadata"]["special_mode_bits"],
        0o4000
    );
    assert!(plan.preview().contains("safely preserve source mode"));
    assert_eq!(snapshot(t.path()), before);
    for (path, bytes) in [
        ("binary", vec![0xff]),
        ("nul", vec![0]),
        ("oversize", vec![b'x'; FILE_BYTES + 1]),
    ] {
        fs::write(t.path().join(path), &bytes).unwrap();
        assert!(r.observe_patch_source(path).is_err());
        assert!(
            r.prepare_patch(&intent(
                json!([{"op":"delete","path":path,"sha256":hash(&bytes)}])
            ))
            .is_err()
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn native_multibyte_source_destination_and_parent_names_are_feasible() {
    for name in [
        "日".repeat(100),
        "é".repeat(200),
        "日".repeat(255),
        "é".repeat(255),
        "😀".repeat(127),
    ] {
        let t = tempfile::tempdir().unwrap();
        // Actual creation establishes this volume's behavior before preparation.
        fs::create_dir(t.path().join(&name)).unwrap();
        fs::create_dir(t.path().join("existing")).unwrap();
        let source = format!("existing/{name}");
        write(t.path(), &source, "source\n");
        let mut r = runtime(t.path());
        let digest = read(&mut r, &source);
        let events_before = r.events.len();
        let parent = File::open(t.path().join("existing")).unwrap();
        let reported = unsafe { libc::fpathconf(parent.as_raw_fd(), libc::_PC_NAME_MAX) };
        assert!(reported > 0 && name.len() > reported as usize);
        let before = snapshot(t.path());
        // Establish descriptor lookup feasibility as well as real source planning.
        name_feasible(&parent, &name, &source).unwrap();
        assert_eq!(
            component_identity(&parent, &name, &source).unwrap(),
            Some(Identity::new(&t.path().join(&source).metadata().unwrap()))
        );
        let paths = [
            format!("dest/{name}/{name}"), // missing multibyte parent and leaf
            format!("{name}/added"),       // existing multibyte parent
            format!("{name}/new/{name}"),  // leaf below another missing parent
        ];
        let mut changes = paths.iter().map(|p| add(p, "")).collect::<Vec<_>>();
        changes.push(json!({"op":"move","path":source,"to":"existing/moved","sha256":digest}));
        let plan = r.prepare_patch(&intent(json!(changes))).unwrap();
        assert_eq!(
            plan.inspect()["operations"]
                .as_array()
                .unwrap()
                .iter()
                .take(3)
                .map(|op| op["path"].as_str().unwrap())
                .collect::<Vec<_>>(),
            paths.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(
            plan.inspect()["new_directories"],
            json!([
                {"path":"dest","first_change":0,"mode":448},
                {"path":format!("dest/{name}"),"first_change":0,"mode":448},
                {"path":format!("{name}/new"),"first_change":2,"mode":448},
            ])
        );
        assert_eq!(snapshot(t.path()), before);
        assert_eq!(r.events.len(), events_before);
        assert!(r.modified.is_empty());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn native_overlong_components_are_refused_even_below_planned_parents() {
    let t = tempfile::tempdir().unwrap();
    let r = runtime(t.path());
    let before = snapshot(t.path());
    for name in [
        "a".repeat(256),
        "日".repeat(256),
        "é".repeat(256),
        "😀".repeat(128),
    ] {
        // Native creation must agree with the read-only feasibility result.
        let failure = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(t.path().join(&name))
            .unwrap_err();
        assert_eq!(failure.raw_os_error(), Some(libc::ENAMETOOLONG));
        for path in [
            name.clone(),
            format!("{name}/child"),
            format!("missing/{name}"),
            format!("missing/{name}/child"),
        ] {
            let failure = r
                .prepare_patch(&intent(json!([add(&path, "")])))
                .unwrap_err();
            assert_eq!(failure.reason, Reason::Filesystem);
            assert_eq!(failure.location, path);
            assert_eq!(snapshot(t.path()), before);
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn actual_macos_xattrs_acls_flags_and_parent_feasibility() {
    use std::process::Command;
    let t = tempfile::tempdir().unwrap();
    let mut r = runtime(t.path());
    for path in ["xattr", "acl", "flags"] {
        write(t.path(), path, "x");
    }
    let file = File::open(t.path().join("xattr")).unwrap();
    assert_eq!(
        unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                c"user.cognix-test".as_ptr(),
                b"v".as_ptr().cast(),
                1,
                0,
                0,
            )
        },
        0
    );
    let status = Command::new("/bin/chmod")
        .arg("+a")
        .arg("everyone allow read")
        .arg(t.path().join("acl"))
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        unsafe {
            libc::fchflags(
                File::open(t.path().join("flags")).unwrap().as_raw_fd(),
                libc::UF_NODUMP,
            )
        },
        0
    );
    for path in ["xattr", "acl", "flags"] {
        let h = read(&mut r, path);
        let before = snapshot(t.path());
        let plan = r
            .prepare_patch(&intent(json!([{"op":"delete","path":path,"sha256":h}])))
            .unwrap();
        let observed = &plan.operations[0].before.as_ref().unwrap().metadata;
        match path {
            "xattr" => assert!(
                matches!(&observed.xattrs, Observation::Observed(v) if v.iter().any(|x| x.name == b"user.cognix-test" && x.value == BlobState::new(b"v")))
            ),
            "acl" => assert!(matches!(&observed.acl, Observation::Observed(v) if v.bytes > 0)),
            "flags" => assert_eq!(observed.flags, Observation::Observed(libc::UF_NODUMP)),
            _ => unreachable!(),
        }
        assert!(
            plan.preview()
                .contains("establish metadata support before unlink")
        );
        assert_eq!(snapshot(t.path()), before);
    }
    fs::create_dir(t.path().join("restricted")).unwrap();
    fs::set_permissions(
        t.path().join("restricted"),
        fs::Permissions::from_mode(0o500),
    )
    .unwrap();
    assert!(
        r.prepare_patch(&intent(json!([add("restricted/a", "")])))
            .is_err()
    );
    fs::set_permissions(
        t.path().join("restricted"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let status = Command::new("/bin/chmod")
        .arg("+a")
        .arg("everyone allow read,write,add_file,add_subdirectory,directory_inherit,file_inherit")
        .arg(t.path().join("restricted"))
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        r.prepare_patch(&intent(json!([add("restricted/a", "")])))
            .unwrap_err()
            .reason,
        Reason::UnsupportedMetadata
    );
}

#[cfg(target_os = "macos")]
#[test]
fn native_xattr_value_and_acl_changes_invalidate_observed_sources() {
    use std::process::Command;
    for race in ["xattr", "acl"] {
        let t = tempfile::tempdir().unwrap();
        write(t.path(), "source", "old");
        let file = File::open(t.path().join("source")).unwrap();
        let set_xattr = |value: &[u8]| {
            assert_eq!(
                unsafe {
                    libc::fsetxattr(
                        file.as_raw_fd(),
                        c"user.cognix-test".as_ptr(),
                        value.as_ptr().cast(),
                        value.len(),
                        0,
                        0,
                    )
                },
                0
            );
        };
        let set_acl = |rule: &str| {
            assert!(
                Command::new("/bin/chmod")
                    .arg("+a")
                    .arg(rule)
                    .arg(t.path().join("source"))
                    .status()
                    .unwrap()
                    .success()
            );
        };
        if race == "xattr" {
            set_xattr(b"a");
        } else {
            set_acl("everyone allow read");
        }
        let mut r = runtime(t.path());
        let h = read(&mut r, "source");
        let request = intent(json!([update("source", &h, json!([edit("old", "new")]))]));
        let before = snapshot(t.path());
        let plan = r.prepare_patch(&request).unwrap();
        assert_eq!(snapshot(t.path()), before);
        let prior = &plan.operations[0].before.as_ref().unwrap().metadata;
        let mut after_race = None;
        let mut called = false;
        let result = r.prepare_patch_checked(&request, || {
            called = true;
            if race == "xattr" {
                set_xattr(b"b");
            } else {
                set_acl("everyone allow write");
            }
            after_race = Some(snapshot(t.path()));
        });
        assert!(called);
        assert_eq!(result.unwrap_err().reason, Reason::StaleState);
        assert_eq!(snapshot(t.path()), after_race.unwrap());
        let fresh = inspect_metadata(&file, &file.metadata().unwrap());
        if race == "xattr" {
            assert_ne!(fresh.xattrs, prior.xattrs);
        } else {
            assert_ne!(fresh.acl, prior.acl);
        }
        // A later preparation must not silently refresh prior read evidence.
        let before = snapshot(t.path());
        assert_eq!(
            r.prepare_patch(&request).unwrap_err().reason,
            Reason::StaleState
        );
        assert_eq!(snapshot(t.path()), before);
        read(&mut r, "source");
        let refreshed = r.prepare_patch(&request).unwrap();
        assert_ne!(refreshed.digest(), plan.digest());
        assert_eq!(snapshot(t.path()), before);
        eprintln!("PASS native metadata observation/change: {race}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn unavailable_metadata_is_distinct_from_presence_and_blocks_execution() {
    assert!(matches!(inspect_xattrs(-1), Observation::Unavailable(_)));
    assert!(matches!(inspect_acl(-1), Observation::Unavailable(_)));
    let t = tempfile::tempdir().unwrap();
    write(t.path(), "source", "old");
    let mut r = runtime(t.path());
    let digest = read(&mut r, "source");
    let request = intent(json!([update(
        "source",
        &digest,
        json!([edit("old", "new")])
    )]));
    let mut plan = r.prepare_patch(&request).unwrap();
    let mut source = plan.operations.pop().unwrap().before.unwrap();
    // Exercise the pure operation/preview builder's explicit failure handoff.
    source.metadata.xattrs = inspect_xattrs(-1);
    let operation = plan_operation(&request.changes[0], Some(source)).unwrap();
    assert!(operation.constraints.contains(
        &"metadata inspection incomplete; execution blocked until safety is established"
    ));
    plan.operations.push(operation);
    assert!(plan.preview().contains("xattrs inspection unavailable"));
    assert!(plan.complete_escaped().contains("unavailable"));
}

#[cfg(target_os = "macos")]
mod execution {
    use super::*;

    fn session(root: &Path) -> Runtime {
        let mut r = runtime(root);
        r.approve = Box::new(|_, _| true);
        r
    }

    fn observe(r: &mut Runtime, path: &str) -> Value {
        let result = r.execute("read_patch_source", json!({"path":path}));
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(
            result["sha256"],
            hash(result["content"].as_str().unwrap().as_bytes())
        );
        result["sha256"].clone()
    }

    #[test]
    fn marker_lines_fail_before_any_batch_effect_but_literals_and_repairs_work() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("file");
        let original = "prefix\n[... gap ...]\n[... omitted ...]";
        fs::write(&path, original).unwrap();
        let mut r = runtime(t.path()); // Panics if a rejected batch reaches approval.
        let digest = read(&mut r, "file");
        for op in [
            add("new", "head\r\n  [... omitted ...] \r\ntail"),
            replace("file", &digest, "[long argument omitted from history]\n"),
            update(
                "file",
                &digest,
                json!([edit("prefix", "[patch text omitted from history]")]),
            ),
            update("file", &digest, json!([edit("gap", "omitted")])),
            update(
                "file",
                &digest,
                json!([edit("prefix\n[... gap ...]\n", "")]),
            ),
            add("preview", PREVIEW_GAP),
        ] {
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[add("first","ok"),op]}),
            );
            assert_eq!(result["executed"], false);
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("read_patch_source")
            );
            assert_eq!(result["changes"][0]["status"], "not_run");
            assert!(r.modified.is_empty());
            assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
            assert_eq!(fs::read_dir(t.path()).unwrap().count(), 1);
        }

        let marker = "[patch text omitted from history]";
        fs::write(&path, marker).unwrap();
        let digest = read(&mut r, "file");
        let code = format!("const example = \"{marker}\";\n// Never paste [... omitted ...]\n");
        r.approve = Box::new(|_, _| true);
        let result = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[
                update("file", &digest, json!([edit(marker, &code)]))
            ]}),
        );
        assert_eq!(result["status"], "ok");
        assert_eq!(fs::read(path).unwrap(), code.as_bytes());
    }

    #[test]
    fn marker_fragments_in_literals_and_comments_use_the_final_line_context() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("file");
        let marker = "[patch text omitted from history]";
        for original in ["const example = \"old\";\n", "// old\n"] {
            fs::write(&path, original).unwrap();
            let mut r = session(t.path());
            let digest = read(&mut r, "file");
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[
                    update("file", &digest, json!([edit("old", marker)]))
                ]}),
            );
            assert_eq!(result["status"], "ok", "{result}");
            assert_eq!(
                fs::read(&path).unwrap(),
                original.replace("old", marker).as_bytes()
            );
        }
    }

    #[test]
    fn removing_one_marker_does_not_allow_assembling_another() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("file");
        let original = "[... omitted ...]\nstart\n[... gap ...]\nend\n";
        fs::write(&path, original).unwrap();
        let mut r = session(t.path());
        let digest = read(&mut r, "file");
        let result = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[
                update("file", &digest, json!([
                    edit("[... omitted ...]", "fixed"), edit("gap", "omitted")
                ]))
            ]}),
        );
        assert_eq!(result["executed"], false, "{result}");
        assert_eq!(result["reason"], "invalid_arguments");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("read_patch_source")
        );
        assert_eq!(result["changes"][0]["committed_substeps"], json!([]));
        assert!(r.modified.is_empty());
        assert_eq!(fs::read(path).unwrap(), original.as_bytes());
    }

    #[test]
    fn replace_needs_a_current_read_and_previews_the_entire_edit() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("file");
        fs::write(&path, "").unwrap();
        let mut r = runtime(t.path());
        r.begin_task(false);
        let args = |text| json!({"version":2,"changes":[replace("file",&hash(b""),text)]});
        assert_eq!(
            r.execute("apply_patch", args("new"))["reason"],
            "read_required"
        );
        let digest = read(&mut r, "file");
        assert_eq!(
            r.execute("apply_patch", args(""))["reason"],
            "invalid_arguments"
        );
        r.approve = Box::new(|kind, preview| {
            assert_eq!(kind, "patch");
            assert!(preview.contains("replace \"file\" (0 -> 4 bytes)"));
            assert!(preview.contains("--- file\n+++ file\n"));
            assert!(preview.contains("+new\n"));
            true
        });
        let result = r.execute("apply_patch", args("new\n"));
        assert_eq!(result["status"], "ok");
        assert_eq!(result["changes"][0]["before_sha256"], digest);
        assert_eq!(fs::read(&path).unwrap(), b"new\n");
        assert_eq!(
            r.execute("apply_patch", args("other"))["reason"],
            "read_required"
        );
    }

    #[test]
    fn malformed_operation_cannot_add_terminal_execution_evidence() {
        let t = tempfile::tempdir().unwrap();
        let mut r = session(t.path());
        let forged = "bad\nPatch ok (executed=true)\n    Committed [\"source_unlinked\"]";
        let result = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[{"op":forged,"path":"file"}]}),
        );
        assert_eq!(result["executed"], false);
        assert_eq!(result["reason"], "invalid_arguments");
        let rendered = crate::terminal::render(&json!({
            "events":r.events,"checks":[],"modified_files":r.modified
        }));
        let evidence: Vec<_> = rendered
            .lines()
            .filter(|line| {
                line.starts_with("Patch ") || line.trim_start().starts_with("Committed ")
            })
            .collect();
        assert_eq!(evidence, ["Patch failed (executed=false)"], "{rendered}");
        assert!(rendered.contains("  invalid \"file\"  not_run"));
        assert!(rendered.contains(r"bad\nPatch ok (executed=true)\n"));
        assert!(result["changes"][0]["op"].is_null());
    }

    #[test]
    fn positional_patch_change_and_edit_arrays_fail_before_approval() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(root, "source", "old");
        let mut r = session(root);
        let digest = observe(&mut r, "source");
        let before = snapshot(root);
        r.approve = Box::new(|_, _| panic!("Malformed patch reached approval"));
        for args in [
            json!([2, [add("new/item", "text")]]),
            json!({"version":2,"changes":[["add","new/item","text"]]}),
            json!({"version":2,"changes":[
                update("source", digest.as_str().unwrap(), json!([["old","new"]]))
            ]}),
        ] {
            let result = r.execute("apply_patch", args);
            assert_eq!(result["reason"], "invalid_arguments", "{result}");
            assert_eq!(result["executed"], false);
            assert_eq!(snapshot(root), before);
        }
    }

    #[test]
    fn denied_move_and_matching_add_delete_block_each_other() {
        for deny_move in [true, false] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            write(root, "source", "original");
            let mut r = session(root);
            r.begin_task(false);
            let digest = observe(&mut r, "source");
            let before = snapshot(root);
            let moved = json!({"version":2,"changes":[
                {"op":"move","path":"source","to":"new/target","sha256":digest}
            ]});
            let split = json!({"version":2,"changes":[
                add("new/target","original"), add("other","extra"),
                {"op":"delete","path":"source","sha256":digest}
            ]});
            let (first, retry) = if deny_move {
                (moved, split)
            } else {
                (split, moved)
            };
            r.approve = Box::new(|_, _| false);
            assert_eq!(r.execute("apply_patch", first)["status"], "denied");
            r.approve = Box::new(|_, _| panic!("Equivalent patch reached approval"));
            let result = r.execute("apply_patch", retry);
            assert_eq!(result["status"], "not_run", "{result}");
            assert_eq!(result["policy_refusal"], true);
            assert_eq!(snapshot(root), before);
        }
    }

    #[test]
    fn denied_move_blocks_each_substep_in_separate_calls() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(root, "source", "original");
        let mut r = session(root);
        r.begin_task(false);
        let digest = observe(&mut r, "source");
        r.approve = Box::new(|_, _| false);
        let denied = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[
                {"op":"move","path":"source","to":"dir/target","sha256":digest}
            ]}),
        );
        assert_eq!(denied["status"], "denied");
        r.approve = Box::new(|_, _| true);
        for change in [
            add("dir/target", "original"),
            json!({"op":"delete","path":"source","sha256":digest}),
        ] {
            let result = r.execute("apply_patch", json!({"version":2,"changes":[change]}));
            assert_eq!(result["status"], "not_run", "{result}");
            assert_eq!(result["policy_refusal"], true);
        }
        assert!(!root.join("dir").exists());
        assert_eq!(fs::read(root.join("source")).unwrap(), b"original");
        let different = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[add("dir/target","different")]}),
        );
        assert_eq!(different["status"], "ok", "{different}");
    }

    #[test]
    fn patch_reads_refuse_active_and_overridden_search_keys_without_evidence() {
        let t = tempfile::tempdir().unwrap();
        let mut r = session(t.path());
        let keys = ["active-brave", "saved-brave", "active-exa", "saved-exa"];
        r.set_brave_api_keys(Some(keys[0].into()), Some(keys[1].into()));
        r.set_exa_api_keys(Some(keys[2].into()), Some(keys[3].into()));
        for key in keys {
            write(t.path(), "file", "clean\r\n");
            assert_eq!(observe(&mut r, "file"), hash(b"clean\r\n"));
            write(t.path(), "file", &format!("prefix {key} suffix"));
            let result = r.execute("read_patch_source", json!({"path":"file"}));
            assert_eq!(result["policy_refusal"], true);
            assert_eq!(result["executed"], false);
            assert!(result.get("content").is_none() && result.get("sha256").is_none());
            assert!(!result.to_string().contains(key));
            assert!(!json!(r.events).to_string().contains(key));
            assert!(!r.patch_reads.contains_key("file"));
        }
    }

    #[test]
    fn partial_batch_blocks_reread_update_but_allows_the_remaining_add() {
        check_partial_batch_replay(|digest| update("file", digest, json!([edit("a", "ab")])));
        check_partial_batch_replay(|digest| replace("file", digest, "x ab c"));
    }

    fn check_partial_batch_replay(first: impl FnOnce(&str) -> Value) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(root, "file", "x a c");
        let mut r = session(root);
        r.begin_task(false);
        let addition = add("dir/item", "text");
        let batch = |op| json!({"version":2,"changes":[op, addition]});
        let original = read(&mut r, "file");
        r.fail_patch_step = Some("before_mkdir");
        let partial = r.execute("apply_patch", batch(first(&original)));
        assert_eq!(partial["status"], "partial", "{partial}");
        assert_eq!(
            partial["changes"][0]["committed_substeps"],
            json!(["replaced"])
        );
        r.fail_patch_step = None;

        // Both spans still match after the replacement and would produce "x abb c".
        let fresh = read(&mut r, "file");
        assert_eq!(fresh, hash(b"x ab c"));
        let approvals = r.human_decisions.len();
        for change in [edit("a", "ab"), edit("x a", "x ab")] {
            let retry = r.execute(
                "apply_patch",
                batch(update("file", &fresh, json!([change]))),
            );
            assert_eq!(retry["status"], "not_run", "{retry}");
            assert_eq!(retry["executed"], false);
        }
        assert_eq!(r.human_decisions.len(), approvals);
        assert!(!root.join("dir").exists());

        let remaining = r.execute("apply_patch", json!({"version":2,"changes":[addition]}));
        assert_eq!(remaining["status"], "ok", "{remaining}");
        assert_eq!(r.human_decisions.len(), approvals + 1);
        assert_eq!(fs::read(root.join("dir/item")).unwrap(), b"text");
        assert_eq!(fs::read(root.join("file")).unwrap(), b"x ab c");
    }

    #[test]
    fn sibling_adds_cannot_replay_mkdir_but_can_finish_with_fresh_approval() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let mut r = session(root);
        r.begin_task(false);
        let mut previews = [true, false].into_iter();
        r.approve = Box::new(move |_, preview| {
            assert_eq!(preview.contains("mkdir "), previews.next().unwrap());
            true
        });
        let first = add("dir/file", "text");
        let sibling = add("dir/other", "other");
        let args = json!({"version":2,"changes":[first, sibling]});
        let dir = root.to_owned();
        r.hook = Some(Box::new(move |step| {
            if step == "after_mkdir" {
                fs::rename(dir.join("dir"), dir.join("saved")).unwrap();
            }
        }));
        let partial = r.execute("apply_patch", args.clone());
        r.hook = None;
        assert_eq!(partial["status"], "partial");
        assert_eq!(
            partial["changes"][0]["committed_substeps"],
            json!(["mkdir"])
        );
        let parent = root.join("saved").metadata().unwrap().ino();
        assert_eq!(partial["changes"][1]["status"], "not_run");
        // Neither file can recreate the shared parent after someone moves it.
        for change in [&first, &sibling] {
            let retry = r.execute("apply_patch", json!({"version":2,"changes":[change]}));
            assert_eq!(retry["status"], "not_run", "{retry}");
            assert_eq!(retry["executed"], false);
            assert!(!root.join("dir").exists());
        }
        assert_eq!(r.human_decisions.len(), 1);
        fs::rename(root.join("saved"), root.join("dir")).unwrap();
        let retry = r.execute("apply_patch", args);
        assert_eq!(retry["status"], "ok", "{retry}");
        assert_eq!(r.human_decisions.len(), 2);
        assert_ne!(retry["plan_sha256"], partial["plan_sha256"]);
        assert_eq!(
            retry["changes"][0]["committed_substeps"],
            json!(["destination_published"])
        );
        assert_eq!(root.join("dir").metadata().unwrap().ino(), parent);
        assert_eq!(fs::read(root.join("dir/file")).unwrap(), b"text");
        assert_eq!(fs::read(root.join("dir/other")).unwrap(), b"other");
        fs::remove_file(root.join("dir/file")).unwrap();
        assert_eq!(
            r.execute("apply_patch", json!({"version":2,"changes":[first]}))["status"],
            "not_run"
        );
    }

    #[test]
    fn mkdir_publication_preserves_racing_entries_and_reports_retained_staging() {
        for populated in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            let mut r = session(root);
            let dir = root.to_owned();
            r.hook = Some(Box::new(move |step| {
                if step == "before_mkdir_publish" {
                    let staging = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
                    if populated {
                        write(&staging, "note", "user");
                    }
                    fs::create_dir(dir.join("new")).unwrap();
                }
            }));
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[add("new/file","text")]}),
            );
            assert_eq!(result["reason"], "stale_state", "{result}");
            assert_eq!(result["executed"], populated);
            assert_eq!(fs::read_dir(root.join("new")).unwrap().count(), 0);
            assert_eq!(
                fs::read_dir(root).unwrap().count(),
                1 + usize::from(populated)
            );
            if populated {
                let change = &result["changes"][0];
                assert_eq!(change["committed_substeps"], json!(["staging_retained"]));
                let retained = root.join(change["recovery_path"].as_str().unwrap());
                assert_eq!(fs::read(retained.join("note")).unwrap(), b"user");
            }
        }
    }

    #[test]
    fn published_parent_substitution_stops_before_writing_children() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let mut r = session(root);
        let dir = root.to_owned();
        r.hook = Some(Box::new(move |step| {
            if step == "after_mkdir" {
                fs::rename(dir.join("new"), dir.join("original")).unwrap();
                fs::create_dir(dir.join("new")).unwrap();
                fs::set_permissions(dir.join("new"), fs::Permissions::from_mode(0o700)).unwrap();
            }
        }));
        let result = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[add("new/file","text")]}),
        );
        assert_eq!(result["reason"], "stale_state", "{result}");
        assert_eq!(result["status"], "partial");
        assert_eq!(result["changes"][0]["committed_substeps"], json!(["mkdir"]));
        assert_eq!(result["changes"][0]["created_directories"], json!(["new"]));
        for path in ["original", "new"] {
            assert_eq!(fs::read_dir(root.join(path)).unwrap().count(), 0);
        }
    }

    #[test]
    fn move_protects_only_committed_file_effects_across_calls() {
        for step in [Some("before_publish"), Some("before_unlink"), None] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            write(root, "source", "original");
            let mut r = session(root);
            r.begin_task(false);
            let digest = observe(&mut r, "source");
            r.fail_patch_step = step;
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[
                    {"op":"move","path":"source","to":"dir/target","sha256":digest}
                ]}),
            );
            let completed = step.is_none();
            assert_eq!(
                result["status"],
                if completed { "ok" } else { "partial" },
                "{result}"
            );
            r.fail_patch_step = None;
            let published = step != Some("before_publish");
            if published {
                fs::remove_file(root.join("dir/target")).unwrap();
            }
            if completed {
                write(root, "source", "original");
            }
            let retry = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[add("dir/target","original")]}),
            );
            assert_eq!(
                retry["status"],
                if published { "not_run" } else { "ok" },
                "{retry}"
            );
            assert_eq!(root.join("dir/target").exists(), !published);
            let digest = observe(&mut r, "source");
            let delete = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[
                    {"op":"delete","path":"source","sha256":digest}
                ]}),
            );
            assert_eq!(
                delete["status"],
                if completed { "not_run" } else { "ok" },
                "{delete}"
            );
            assert_eq!(root.join("source").exists(), completed);
        }
    }

    #[test]
    fn denied_batch_protects_all_paths_from_commands_and_downloads() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let mut r = session(root);
        r.approval_mode = crate::runtime::ApprovalMode::Auto;
        r.approve = Box::new(|kind, _| {
            assert_eq!(kind, "patch");
            false
        });
        write(root, "source", "original");
        let digest = observe(&mut r, "source");
        let result = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[
                add("asset","new"), {"op":"move","path":"source","to":"target","sha256":digest}
            ]}),
        );
        assert_eq!(result["status"], "denied", "{result}");
        let result = r.execute(
            "run_command",
            json!({"argv":["/bin/sh","-c",
            "echo test > independent; echo test > asset; echo test > source; echo test > target"]}),
        );
        assert_eq!(result["status"], "failed", "{result}");
        assert!(root.join("independent").exists());
        assert_eq!(fs::read(root.join("source")).unwrap(), b"original");
        fs::remove_file(root.join("source")).unwrap();
        for path in ["source", "target", "asset"] {
            assert!(!root.join(path).exists());
            let result = r.execute(
                "run_command",
                json!({"argv":["curl","-o",path,"http://127.0.0.1:1/"]}),
            );
            assert_eq!(result["policy_refusal"], true, "{result}");
            assert_eq!(
                result["error"],
                "Download destination was denied for writes"
            );
        }
    }

    #[test]
    fn denied_batch_blocks_equivalent_edits_and_filesystem_aliases() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let mut r = session(root);
        r.begin_task(false);
        write(root, "file", "one two");
        let digest = observe(&mut r, "file");
        let change = |edits| update("file", digest.as_str().unwrap(), edits);
        let a = edit("one", "1");
        let b = edit("two", "2");
        r.approve = Box::new(|_, _| false);
        let result = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[
                change(json!([a,b])), add("Example","text"), add("New/Dir/item","text")
            ]}),
        );
        assert_eq!(result["status"], "denied", "{result}");
        r.approve = Box::new(|_, _| true);
        let attempt = |r: &mut Runtime, op: Value| {
            r.execute("apply_patch", json!({"version":2,"changes":[op]}))
        };
        for edits in [json!([b, a]), json!([edit("one two", "1 2")])] {
            assert_eq!(attempt(&mut r, change(edits))["status"], "not_run");
        }
        assert_eq!(
            attempt(&mut r, replace("file", digest.as_str().unwrap(), "1 2"))["status"],
            "not_run"
        );
        let alias = root.join("FILE").exists();
        for path in ["example", "new/dir/Item"] {
            assert_eq!(
                attempt(&mut r, add(path, "text"))["status"],
                if alias { "not_run" } else { "ok" }
            );
            assert_eq!(root.join(path).exists(), !alias);
        }
        assert_eq!(attempt(&mut r, change(json!([a])))["status"], "ok");
        assert_eq!(fs::read(root.join("file")).unwrap(), b"1 two");
    }

    #[test]
    fn mixed_batch_preserves_move_and_update_metadata_and_owns_every_effect() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        for (path, contents) in [
            ("old", "line\r\n"),
            ("index", "import old"),
            ("obsolete", "remove"),
        ] {
            write(root, path, contents);
        }
        fs::set_permissions(root.join("old"), fs::Permissions::from_mode(0o751)).unwrap();
        let metadata = |name: &str| {
            let file = File::open(root.join(name)).unwrap();
            let info = file.metadata().unwrap();
            (info.mode(), inspect_metadata(&file, &info))
        };
        let moved = metadata("old");
        let updated = metadata("index");
        let mut r = session(root);
        let m = observe(&mut r, "old");
        let u = observe(&mut r, "index");
        let d = observe(&mut r, "obsolete");
        let args = json!({"version":2,"changes":[
            {"op":"move","path":"old","to":"new/pkg/item","sha256":m},
            update("index",u.as_str().unwrap(),json!([edit("old","new/pkg/item")])),
            {"op":"delete","path":"obsolete","sha256":d},
            add("new/pkg/test","test"),add("new/pkg/doc","doc")
        ]});
        let before = snapshot(root);
        let approved = r.plan_batch(&args).unwrap().0.digest();
        let dir = root.to_owned();
        let digest = approved.clone();
        r.approve = Box::new(move |kind, preview| {
            assert_eq!(kind, "patch");
            assert_eq!(snapshot(&dir), before);
            assert!(preview.contains(&digest));
            assert_eq!(preview.matches("mkdir ").count(), 2);
            assert!(preview.contains("old") && preview.contains("new/pkg/item"));
            true
        });
        let result = r.execute("apply_patch", args);
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(result["plan_sha256"], approved);
        assert_eq!(
            result["changes"][0]["created_directories"],
            json!(["new", "new/pkg"])
        );
        assert_eq!(
            result["changes"][0]["committed_substeps"],
            json!(["mkdir", "mkdir", "destination_published", "source_unlinked"])
        );
        assert_eq!(result["changes"][0]["after_sha256"], m);
        assert!(result["changes"][2]["after_sha256"].is_null());
        assert_eq!(fs::read(root.join("new/pkg/item")).unwrap(), b"line\r\n");
        assert_eq!(
            fs::read(root.join("index")).unwrap(),
            b"import new/pkg/item"
        );
        assert_eq!(metadata("new/pkg/item"), moved);
        assert_eq!(metadata("index"), updated);
        assert!(!root.join("obsolete").exists() && !root.join("old").exists());
        assert_eq!(r.modified.len(), 6);
        assert!(r.patch_reads.is_empty());
        assert_eq!(r.events.last().unwrap()["result"], result);
    }

    #[test]
    fn whole_plan_metadata_gate_and_post_consent_races_precede_any_mkdir() {
        for race in ["xattr", "mode", "destination", "parent", "source", "deny"] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path().to_owned();
            write(&root, "src", "source");
            let mut r = session(&root);
            if race == "xattr" {
                let f = File::open(root.join("src")).unwrap();
                assert_eq!(
                    unsafe {
                        libc::fsetxattr(
                            f.as_raw_fd(),
                            c"user.cognix-test".as_ptr(),
                            b"v".as_ptr().cast(),
                            1,
                            0,
                            0,
                        )
                    },
                    0
                );
            }
            let digest = observe(&mut r, "src");
            let before = snapshot(&root);
            let dir = root.clone();
            r.approve = Box::new(move |_, _| {
                match race {
                    "xattr" => panic!("unsupported metadata reached approval"),
                    "mode" => {
                        fs::set_permissions(dir.join("src"), fs::Permissions::from_mode(0o600))
                            .unwrap()
                    }
                    "destination" => write(&dir, "out", "user"),
                    "parent" => fs::create_dir(dir.join("new")).unwrap(),
                    "source" => write(&dir, "src", "user"),
                    "deny" => return false,
                    _ => unreachable!(),
                }
                true
            });
            let result=r.execute("apply_patch",json!({"version":2,"changes":[add("new/sub/a","a"),{"op":"move","path":"src","to":"out","sha256":digest}]}));
            assert_eq!(result["executed"], false, "{race} {result}");
            assert_eq!(
                result["reason"],
                match race {
                    "xattr" => "unsupported_metadata",
                    "deny" => "denied",
                    _ => "stale_state",
                },
                "{race} {result}"
            );
            assert!(!root.join("new/sub").exists());
            if matches!(race, "deny" | "xattr") {
                assert_eq!(snapshot(&root), before);
            }
            if race == "destination" {
                assert_eq!(fs::read(root.join("out")).unwrap(), b"user");
            }
            if race == "source" {
                assert_eq!(fs::read(root.join("src")).unwrap(), b"user");
            }
        }
    }

    #[test]
    fn cancellation_and_races_report_exact_prefix_and_never_replay() {
        for (step, count, race, expected) in [
            ("before_mkdir", 1, "cancel", 0),
            ("before_mkdir_publish", 1, "cancel", 0),
            ("before_mkdir", 2, "cancel", 1),
            ("before_stage", 1, "parent", 2),
            ("before_publish", 1, "cancel", 2),
            ("before_publish", 1, "destination", 2),
            ("before_unlink", 1, "source", 3),
            ("before_unlink", 1, "destination", 3),
            ("before_unlink", 1, "cancel", 3),
            ("after_displace", 1, "destination", 3),
            ("after_displace", 1, "removed", 3),
            ("before_stage", 2, "cancel", 4),
        ] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path().to_owned();
            write(&root, "a", "original");
            let mut r = session(&root);
            r.begin_task(false);
            let digest = observe(&mut r, "a");
            let args = json!({"version":2,"changes":[{"op":"move","path":"a","to":"new/dir/b","sha256":digest},add("later","later")]});
            let cancel = r.cancel.clone();
            let dir = root.clone();
            let mut calls = 0;
            r.hook = Some(Box::new(move |phase| {
                if phase != step {
                    return;
                }
                calls += 1;
                if calls != count {
                    return;
                }
                match race {
                    "cancel" => cancel.cancel(),
                    "parent" => {
                        fs::rename(dir.join("new/dir"), dir.join("original")).unwrap();
                        fs::create_dir(dir.join("new/dir")).unwrap();
                    }
                    "source" => write(&dir, "a", "user"),
                    "destination" => write(&dir, "new/dir/b", "user"),
                    "removed" => fs::remove_file(dir.join("new/dir/b")).unwrap(),
                    _ => unreachable!(),
                }
            }));
            let result = r.execute("apply_patch", args.clone());
            assert_eq!(
                result["changes"][0]["committed_substeps"]
                    .as_array()
                    .unwrap()
                    .len(),
                expected,
                "{step} {race} {result}"
            );
            assert_eq!(result["executed"], expected != 0);
            assert_eq!(
                result["reason"],
                if race == "cancel" {
                    "canceled"
                } else {
                    "stale_state"
                },
                "{result}"
            );
            assert_eq!(
                result["status"],
                if expected == 0 { "canceled" } else { "partial" }
            );
            assert_eq!(r.modified.contains("new/dir/b"), expected >= 3);
            assert_eq!(r.modified.contains("a"), expected == 4);
            assert!(!root.join("later").exists());
            if expected < 4 {
                assert_eq!(
                    fs::read_to_string(root.join("a")).unwrap(),
                    if race == "source" { "user" } else { "original" }
                );
            }
            if race == "destination" {
                assert_eq!(fs::read(root.join("new/dir/b")).unwrap(), b"user");
            }
            if race == "removed" {
                assert!(!root.join("new/dir/b").exists());
            }
            if step == "after_displace" {
                assert_eq!(result["changes"][0]["move_incomplete"], true);
                assert!(result["changes"][0]["recovery_path"].is_null());
            }
            assert!(!snapshot(&root).to_string().contains(".cognix-patch-"));
            assert!(!snapshot(&root).to_string().contains(".cognix-dir-"));
            if race != "cancel" {
                assert_eq!(r.execute("apply_patch", args)["status"], "not_run");
            }
        }
    }

    #[test]
    fn io_failure_stops_before_each_visible_substep() {
        for (step, prefix) in [
            ("before_mkdir", 0),
            ("before_stage", 1),
            ("before_publish", 1),
            ("before_unlink", 2),
        ] {
            let t = tempfile::tempdir().unwrap();
            let mut r = session(t.path());
            write(t.path(), "source", "bytes");
            let digest = observe(&mut r, "source");
            r.fail_patch_step = Some(step);
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[
                    {"op":"move","path":"source","to":"dir/dest","sha256":digest},
                    add("untouched","never")
                ]}),
            );
            assert_eq!(result["reason"], "io_error", "{result}");
            assert_eq!(result["executed"], prefix > 0);
            assert_eq!(
                result["changes"][0]["committed_substeps"]
                    .as_array()
                    .unwrap()
                    .len(),
                prefix
            );
            assert_eq!(result["changes"][1]["status"], "not_run");
            assert_eq!(t.path().join("dir").exists(), prefix > 0);
            assert_eq!(t.path().join("dir/dest").exists(), prefix == 2);
            if prefix == 2 {
                assert_eq!(result["changes"][0]["move_incomplete"], true);
                assert!(!r.patch_reads.contains_key("source"));
            }
            assert_eq!(fs::read(t.path().join("source")).unwrap(), b"bytes");
            assert!(!snapshot(t.path()).to_string().contains(".cognix-patch-"));
        }
    }

    #[test]
    fn replaced_move_destination_retains_original_when_source_is_reoccupied() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let mut r = session(root);
        write(root, "source", "original");
        let digest = observe(&mut r, "source");
        let dir = root.to_owned();
        r.hook = Some(Box::new(move |step| {
            if step == "after_displace" {
                // Even a byte-identical replacement is not the published inode.
                write(&dir, "replacement", "original");
                fs::rename(dir.join("replacement"), dir.join("dest")).unwrap();
                write(&dir, "source", "newer");
            }
        }));
        let result = r.execute(
            "apply_patch",
            json!({"version":2,"changes":[
                {"op":"move","path":"source","to":"dest","sha256":digest}
            ]}),
        );
        assert_eq!(result["status"], "partial", "{result}");
        assert_eq!(result["reason"], "stale_state");
        let change = &result["changes"][0];
        assert_eq!(change["move_incomplete"], true);
        assert_eq!(
            change["committed_substeps"],
            json!(["destination_published", "source_displaced"])
        );
        let recovery = change["recovery_path"].as_str().unwrap();
        assert!(r.modified.contains(recovery));
        assert_eq!(fs::read(root.join(recovery)).unwrap(), b"original");
        assert_eq!(fs::read(root.join("source")).unwrap(), b"newer");
        assert_eq!(fs::read(root.join("dest")).unwrap(), b"original");
    }

    #[test]
    fn replace_restores_a_single_editor_save_at_exchange() {
        for (rename, saved) in [
            (false, "editor save\r\n".to_owned()),
            (true, "editor save\r\n".to_owned()),
            (true, "x".repeat(FILE_BYTES + 1)),
        ] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            let source = root.join("source");
            write(root, "source", "original");
            let mut r = session(root);
            let digest = observe(&mut r, "source");
            let editor = root.join("save");
            let inode = if rename {
                fs::write(&editor, &saved).unwrap();
                editor.metadata().unwrap().ino()
            } else {
                source.metadata().unwrap().ino()
            };
            let target = source.clone();
            let contents = saved.clone();
            r.hook = Some(Box::new(move |step| {
                if step == "at_exchange" {
                    if rename {
                        fs::rename(&editor, &target).unwrap();
                    } else {
                        fs::write(&target, &contents).unwrap();
                    }
                }
            }));
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[
                    replace("source", digest.as_str().unwrap(), "stale replacement"),
                    add("later", "never")
                ]}),
            );
            let restored = fs::read(&source).unwrap();
            assert_eq!(restored.len(), saved.len(), "{result}");
            assert_eq!(restored, saved.as_bytes(), "{result}");
            assert_eq!(source.metadata().unwrap().ino(), inode);
            assert_eq!(fs::read_dir(root).unwrap().count(), 1);
            assert_eq!(result["status"], "failed");
            assert_eq!(result["reason"], "stale_state");
            assert_eq!(result["executed"], false);
            let change = &result["changes"][0];
            assert_eq!(change["committed_substeps"], json!([]));
            assert!(change["after_sha256"].is_null());
            assert!(change["recovery_path"].is_null());
            assert_eq!(result["changes"][1]["status"], "not_run");
            assert!(r.modified.is_empty());
            assert_eq!(r.events.last().unwrap()["result"], result);
        }
    }

    #[test]
    fn final_source_check_preserves_editor_saves_and_reports_later_races() {
        for (operation, save_at) in [
            ("update", "before_exchange"),
            ("replace", "before_exchange"),
            ("replace", "after_exchange_check"),
            ("delete", "before_displace"),
            ("move", "before_displace"),
            ("move", "after_displace_check"),
        ] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            let mut r = session(root);
            write(root, "source", "original");
            let digest = observe(&mut r, "source");
            let op = match operation {
                "replace" => replace("source", digest.as_str().unwrap(), "new"),
                "move" => json!({"op":"move","path":"source","to":"dest","sha256":digest}),
                "delete" => json!({"op":"delete","path":"source","sha256":digest}),
                _ => update(
                    "source",
                    digest.as_str().unwrap(),
                    json!([edit("original", "new")]),
                ),
            };
            let late_save = save_at == "after_displace_check";
            // A byte-identical replacement must also keep its own inode.
            let saved = if operation == "update" {
                "original"
            } else {
                "user"
            };
            write(root, "save", saved);
            let inode = root.join("save").metadata().unwrap().ino();
            let dir = root.to_owned();
            r.hook = Some(Box::new(move |step| match step {
                phase if phase == save_at => {
                    fs::rename(dir.join("save"), dir.join("source")).unwrap()
                }
                "after_displace" if late_save => write(&dir, "source", "newer"),
                "after_displace" | "after_exchange" => panic!("Renamed an observed replacement"),
                _ => {}
            }));
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[op, add("later","no")]}),
            );
            assert_eq!(result["reason"], "stale_state", "{result}");
            assert!(!root.join("later").exists());
            let change = &result["changes"][0];
            if operation == "move" {
                assert_eq!(result["status"], "partial");
                assert_eq!(change["move_incomplete"], true);
                assert_eq!(fs::read(root.join("dest")).unwrap(), b"original");
            }
            if late_save {
                assert_eq!(
                    change["committed_substeps"],
                    json!(["destination_published", "source_displaced"])
                );
                let recovery = change["recovery_path"].as_str().unwrap();
                assert!(r.modified.contains(recovery));
                assert_eq!(fs::read(root.join(recovery)).unwrap(), b"user");
                assert_eq!(fs::read(root.join("source")).unwrap(), b"newer");
            } else {
                let moving = operation == "move";
                assert_eq!(result["executed"], moving);
                if !moving {
                    assert_eq!(result["status"], "failed");
                    assert_eq!(change["executed"], false);
                    assert!(change["after_sha256"].is_null());
                    assert_eq!(r.events.last().unwrap()["result"], result);
                }
                assert_eq!(
                    change["committed_substeps"],
                    if moving {
                        json!(["destination_published"])
                    } else {
                        json!([])
                    }
                );
                assert!(change["recovery_path"].is_null());
                assert!(!r.modified.contains("source"));
                assert_eq!(fs::read(root.join("source")).unwrap(), saved.as_bytes());
                assert_eq!(root.join("source").metadata().unwrap().ino(), inode);
                assert_eq!(
                    fs::read_dir(root).unwrap().count(),
                    if moving { 2 } else { 1 }
                );
            }
        }
    }

    #[test]
    fn failed_and_canceled_publication_report_retained_staging_files() {
        for canceled in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            let mut r = session(root);
            let dir = root.join("pkg");
            fs::create_dir(&dir).unwrap();
            let original = dir.metadata().unwrap().permissions();
            let parent = dir.clone();
            let cancel = r.cancel.clone();
            r.hook = Some(Box::new(move |step| {
                if step == "before_publish" {
                    fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
                    if canceled {
                        cancel.cancel();
                    }
                }
            }));
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[
                    add("pkg/file","bytes"), add("later","no")
                ]}),
            );
            fs::set_permissions(&dir, original).unwrap();
            assert_eq!(
                result["reason"],
                if canceled { "canceled" } else { "stale_state" },
                "{result}"
            );
            assert_eq!(result["status"], "partial");
            assert!(result["error"].as_str().unwrap().contains("cleanup failed"));
            let change = &result["changes"][0];
            assert_eq!(change["committed_substeps"], json!(["staging_retained"]));
            assert!(change["after_sha256"].is_null());
            let recovery = change["recovery_path"].as_str().unwrap();
            assert!(recovery.starts_with("pkg/.cognix-patch-"));
            assert_eq!(fs::read(root.join(recovery)).unwrap(), b"bytes");
            assert!(r.modified.contains(recovery));
            assert!(!dir.join("file").exists() && !root.join("later").exists());
        }
    }

    #[test]
    fn replaced_parent_never_loses_displaced_originals() {
        for (operation, step, replace_root) in [
            ("delete", "before_displace", false),
            ("delete", "after_displace", false),
            ("move", "before_displace", false),
            ("move", "after_displace", false),
            ("update", "after_exchange", false),
            ("delete", "after_displace", true),
            ("update", "after_exchange", true),
        ] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path().join("project");
            fs::create_dir_all(root.join("src")).unwrap();
            let path = "src/file";
            write(&root, path, "original");
            let mut r = session(&root);
            let digest = observe(&mut r, path);
            let op = match operation {
                "move" => json!({"op":"move","path":path,"to":"dest","sha256":digest}),
                "delete" => json!({"op":"delete","path":path,"sha256":digest}),
                _ => update(
                    path,
                    digest.as_str().unwrap(),
                    json!([edit("original", "new")]),
                ),
            };
            let project = root.clone();
            let outside = t.path().join("outside");
            let moved = if replace_root {
                outside.join("src")
            } else {
                outside.clone()
            };
            r.hook = Some(Box::new(move |phase| {
                if phase == step {
                    let dir = if replace_root {
                        project.clone()
                    } else {
                        project.join("src")
                    };
                    fs::rename(dir, &outside).unwrap();
                    fs::create_dir_all(project.join("src")).unwrap();
                    write(&project, path, "replacement");
                }
            }));
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[op,add("later","never")]}),
            );
            assert_eq!(
                result["reason"], "stale_state",
                "{operation} {step} {result}"
            );
            assert_eq!(fs::read(root.join(path)).unwrap(), b"replacement");
            assert!(!root.join("later").exists());
            let change = &result["changes"][0];
            let mut steps = vec![];
            if operation == "move" {
                assert_eq!(fs::read(root.join("dest")).unwrap(), b"original");
                assert_eq!(change["move_incomplete"], true);
                steps.push("destination_published");
            }
            if step == "before_displace" {
                assert_eq!(fs::read(moved.join("file")).unwrap(), b"original");
                assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
            } else {
                let recovery = staging_path(&moved);
                assert_eq!(fs::read(&recovery).unwrap(), b"original");
                assert_eq!(
                    change["recovery_name"],
                    recovery.file_name().unwrap().to_str().unwrap()
                );
                assert!(change["recovery_path"].is_null());
                if operation == "update" {
                    assert_eq!(fs::read(moved.join("file")).unwrap(), b"new");
                    steps.push("exchange_requires_recovery");
                } else {
                    assert!(!moved.join("file").exists());
                    steps.push("source_displaced");
                }
            }
            assert_eq!(change["committed_substeps"], json!(steps));
            assert_eq!(result["executed"], !steps.is_empty());
            assert_eq!(
                result["status"],
                if steps.is_empty() {
                    "failed"
                } else {
                    "partial"
                }
            );
        }
    }

    #[test]
    fn replaced_staging_entry_is_never_restored_to_source() {
        for step in ["after_displace", "after_exchange"] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            write(root, "source", "old");
            let mut r = session(root);
            let digest = observe(&mut r, "source");
            let op = if step == "after_displace" {
                json!({"op":"delete","path":"source","sha256":digest})
            } else {
                update(
                    "source",
                    digest.as_str().unwrap(),
                    json!([edit("old", "new")]),
                )
            };
            let dir = root.to_owned();
            r.hook = Some(Box::new(move |phase| {
                if phase == step {
                    let tmp = staging_path(&dir);
                    fs::rename(&tmp, dir.join("saved")).unwrap();
                    fs::write(tmp, "unrelated").unwrap();
                }
            }));
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[op,add("later","no")]}),
            );
            assert_eq!(result["status"], "partial", "{step} {result}");
            assert_eq!(result["reason"], "stale_state");
            let change = &result["changes"][0];
            assert_eq!(change["executed"], true);
            let recovery = change["recovery_path"].as_str().unwrap();
            assert_eq!(fs::read(root.join(recovery)).unwrap(), b"unrelated");
            assert_eq!(fs::read(root.join("saved")).unwrap(), b"old");
            assert!(r.modified.contains("source"));
            assert!(!root.join("later").exists());
            if step == "after_displace" {
                assert_eq!(change["committed_substeps"], json!(["source_displaced"]));
                assert!(!root.join("source").exists());
            } else {
                assert_eq!(
                    change["committed_substeps"],
                    json!(["exchange_requires_recovery"])
                );
                assert_eq!(fs::read(root.join("source")).unwrap(), b"new");
            }
        }
    }

    fn staging_path(dir: &Path) -> std::path::PathBuf {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_str().unwrap().starts_with(".cognix-"))
            .unwrap()
            .path()
    }

    #[test]
    fn canceling_before_exchange_leaves_the_edit_uncommitted() {
        for (operation, boundary) in [
            ("update", "before_exchange"),
            ("update", "after_exchange_check"),
            ("replace", "after_exchange_check"),
        ] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            write(root, "file", "old");
            let inode = root.join("file").metadata().unwrap().ino();
            let mut r = session(root);
            let digest = observe(&mut r, "file");
            let cancel = r.cancel.clone();
            r.hook = Some(Box::new(move |step| {
                if step == boundary {
                    cancel.cancel();
                }
            }));
            let op = if operation == "replace" {
                replace("file", digest.as_str().unwrap(), "new")
            } else {
                update(
                    "file",
                    digest.as_str().unwrap(),
                    json!([edit("old", "new")]),
                )
            };
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[op,add("later","never")]}),
            );
            assert_eq!(result["status"], "canceled", "{boundary} {result}");
            assert_eq!(result["executed"], false, "{boundary} {result}");
            let change = &result["changes"][0];
            assert_eq!(change["status"], "canceled");
            assert_eq!(change["reason"], "canceled");
            assert_eq!(change["executed"], false);
            assert_eq!(change["committed_substeps"], json!([]));
            assert!(change["after_sha256"].is_null());
            assert_eq!(result["changes"][1]["status"], "not_run");
            assert!(r.modified.is_empty());
            assert_eq!(fs::read(root.join("file")).unwrap(), b"old");
            assert_eq!(root.join("file").metadata().unwrap().ino(), inode);
            assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        }
    }

    #[test]
    fn changed_staging_and_concurrent_update_are_never_published_or_cleaned_as_ours() {
        for (boundary, race) in [
            ("before_publish", "staging"),
            ("before_publish", "in_place"),
            ("before_exchange", "staging"),
            ("before_exchange", "in_place"),
            ("before_publish", "update"),
            ("after_exchange", "update"),
        ] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path().to_owned();
            write(&root, "file", "old");
            let inode = root.join("file").metadata().unwrap().ino();
            let mut r = session(&root);
            let digest = observe(&mut r, "file");
            let dir = root.clone();
            r.hook = Some(Box::new(move |step| {
                if step != boundary {
                    return;
                }
                if race == "update" {
                    write(&dir, "file", "user");
                } else {
                    let tmp = staging_path(&dir);
                    if race == "staging" {
                        fs::rename(&tmp, dir.join("original")).unwrap();
                    }
                    fs::write(tmp, "alt").unwrap();
                }
            }));
            let result = r.execute(
                "apply_patch",
                json!({"version":2,"changes":[
                    update("file",digest.as_str().unwrap(),json!([edit("old","new")]))
                ]}),
            );
            assert_eq!(result["reason"], "stale_state", "{result}");
            if matches!(race, "staging" | "in_place") {
                assert_eq!(
                    fs::read(root.join("file")).unwrap(),
                    b"old",
                    "{boundary} {race} {result}"
                );
                assert_eq!(root.join("file").metadata().unwrap().ino(), inode);
                assert!(!r.modified.contains("file"));
                let change = &result["changes"][0];
                assert!(change["after_sha256"].is_null());
                let path = change["recovery_path"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{result}"));
                assert_eq!(fs::read(root.join(path)).unwrap(), b"alt");
                assert_eq!(r.modified.contains(path), race == "in_place");
                if race == "in_place" {
                    assert_eq!(result["status"], "partial");
                    assert_eq!(change["committed_substeps"], json!(["staging_retained"]));
                } else {
                    assert_eq!(result["executed"], false);
                    assert_eq!(change["committed_substeps"], json!([]));
                }
            } else {
                assert_eq!(fs::read(root.join("file")).unwrap(), b"user");
            }
            if boundary == "after_exchange" {
                assert_eq!(result["status"], "partial");
                let path = result["changes"][0]["recovery_path"].as_str().unwrap();
                assert_eq!(fs::read(root.join(path)).unwrap(), b"old");
            }
        }
    }
}
