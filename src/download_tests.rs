use super::*;
use crate::runtime::tests::http_fixture::raw_get;
use std::{fs, net::TcpListener, os::unix::fs::symlink, sync::mpsc, thread};

fn request(path: &str, url: &str) -> Value {
    json!({"argv":["curl","-o",path,url]})
}

fn runtime() -> (tempfile::TempDir, Runtime) {
    let root = tempfile::tempdir().unwrap();
    let mut rt = Runtime::new(root.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    rt.download.min_free_disk_bytes = 0;
    (root, rt)
}

fn accept_get(listener: TcpListener) -> std::net::TcpStream {
    use std::io::{BufRead, BufReader};
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2))
            }
            Err(e) => panic!("Download did not connect: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut lines = BufReader::new(&stream).lines();
    assert!(lines.next().unwrap().unwrap().starts_with("GET "));
    assert!(lines.any(|line| line.unwrap().is_empty()));
    stream
}

#[test]
fn rejects_oversized_length_before_server_sends_a_body() {
    let (root, mut rt) = runtime();
    rt.download.max_size_bytes = Some(5);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let mut stream = accept_get(listener);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n")
            .unwrap();
        // Require the client to disconnect without a body or EOF.
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
    let outcome = rt.execute("run_command", request("asset", &url));
    worker.join().unwrap();
    assert_eq!(outcome["status"], "failed", "{outcome}");
    assert!(outcome["error"].as_str().unwrap().contains("max_size_gb"));
    assert_eq!(outcome["total_bytes"], 6);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn failed_write_tracks_only_committed_bytes() {
    let mut transfer = Transfer {
        cancel: &Cancellation::default(),
        deadline: Instant::now().checked_add(Duration::from_secs(3)),
        limits: DownloadLimits::default(),
        bytes: 0,
        total: None,
        progress: |_, _| {},
    };
    let mut short = [0; 2];
    let error = transfer
        .write_block(&mut short.as_mut_slice(), b"abc")
        .unwrap_err();
    assert!(error.contains("Download write failed"));
    assert_eq!(transfer.bytes, 2);
}

#[test]
fn streams_binary_above_four_mib_with_bounded_writes_and_no_body_in_evidence() {
    let (root, mut rt) = runtime();
    fs::create_dir(root.path().join("vendor")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/asset", listener.local_addr().unwrap());
    const SIZE: usize = 4 * 1024 * 1024 + 1;
    const RESERVE: u64 = 10 * GB;
    let args = request("vendor/artifact", &url);
    rt.download = DownloadLimits::default();
    let (PreparedAction::Download(command, destination), plan) =
        rt.prepare("run_command", &args).unwrap()
    else {
        panic!()
    };
    assert!(plan.preview.contains("unlimited") && plan.preview.contains("10000000000"));
    assert_eq!(plan.evidence["download"]["create"], "vendor/artifact");
    let (written, wait) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let mut stream = accept_get(listener);
        write!(
            stream,
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\n\r\n"
        )
        .unwrap();
        for byte in 0..=255u8 {
            stream.write_all(&[byte; 16384]).unwrap();
            if byte == 15 {
                // A whole-response capture would deadlock here.
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
            }
        }
        stream.write_all(b"!").unwrap();
    });
    let mut last = 0;
    let result = rt.commit_download(command, destination, |fd| {
        let metadata = fd.metadata().unwrap();
        if metadata.is_file() {
            let len = metadata.len();
            assert!(len - last <= BLOCK as u64);
            if len > 0 && last == 0 {
                written.send(()).unwrap();
            }
            last = len;
        } else {
            assert_eq!(
                metadata.ino(),
                root.path().join("vendor").metadata().unwrap().ino()
            );
        }
        Ok(RESERVE + SIZE as u64 - last)
    });
    assert_eq!(result["status"], "passed", "{result}");
    worker.join().unwrap();
    assert_eq!(last, SIZE as u64);
    assert_eq!(result["total_bytes"], SIZE);
    assert_eq!(result["bytes"], SIZE);
    assert_eq!(result["download_limits"]["min_free_disk_bytes"], RESERVE);
    assert!(result.to_string().len() < 1024);
    let mut file = File::open(root.path().join("vendor/artifact")).unwrap();
    for byte in 0..=255u8 {
        let mut chunk = [0; 16384];
        file.read_exact(&mut chunk).unwrap();
        assert!(chunk.iter().all(|&b| b == byte));
    }
    let mut end = Vec::new();
    file.read_to_end(&mut end).unwrap();
    assert_eq!(end, b"!");
}

#[test]
fn chunked_body_excludes_trailers_and_honors_exact_maximum() {
    let (root, mut rt) = runtime();
    rt.download.max_size_bytes = Some(5);
    rt.approve = Box::new(|_, preview| {
        assert!(preview.contains("Maximum size = 5 bytes"));
        true
    });
    let (addr, worker) = raw_get("/", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n3\r\ncde\r\n0\r\nX-Test: trailer\r\n\r\n".into());
    let outcome = rt.execute("run_command", request("asset", &format!("http://{addr}/")));
    worker.join().unwrap();
    assert_eq!(outcome["status"], "passed", "{outcome}");
    assert_eq!(outcome["bytes"], 5);
    assert_eq!(outcome["total_bytes"], Value::Null);
    assert_eq!(fs::read(root.path().join("asset")).unwrap(), b"abcde");
    assert!(rt.modified.contains("asset"));
    assert!(!rt.events[0].to_string().contains("abcde"));
    let rendered = crate::terminal::render(&json!({"checks":rt.events, "events":rt.events}));
    assert!(rendered.contains("Maximum size = 5 bytes. Keep 0 bytes free."));
    assert!(rendered.contains("Transferred 5 bytes"));
    rt.approve = Box::new(|_, _| true);
    let check = rt.execute("run_command", json!({"argv":["test","-s","asset"]}));
    assert_eq!(check["status"], "passed", "{check}");
}

#[test]
fn auto_rechecks_build_and_matching_file_only_after_publication() {
    let (root, mut rt) = runtime();
    rt.approval_mode = crate::runtime::ApprovalMode::Auto;
    fs::write(
        root.path().join("main.c"),
        "#include \"missing.h\"\nint x = VALUE;\n",
    )
    .unwrap();
    let build = json!({"argv":["clang","-fsyntax-only","main.c"]});
    let check = json!({"argv":["test","-s","missing.h"]});
    let unrelated = json!({"argv":["test","-s","other.h"]});
    for args in [&build, &check, &unrelated] {
        let result = rt.execute("run_command", args.clone());
        assert_eq!(result["status"], "failed", "{result}");
    }
    let header = "#define VALUE 1\n";
    for (body, status) in [("short", "failed"), (header, "passed")] {
        let (addr, worker) = raw_get(
            "/",
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                header.len()
            ),
        );
        let result = rt.execute(
            "run_command",
            request("missing.h", &format!("http://{addr}/")),
        );
        worker.join().unwrap();
        assert_eq!(result["status"], status, "{result}");
        if status == "failed" {
            for args in [&build, &check] {
                assert_eq!(
                    rt.execute("run_command", args.clone())["policy_refusal"],
                    true
                );
            }
        }
    }
    let mut elevated = build.clone();
    elevated["http_get"] = json!(true);
    for args in [elevated, unrelated] {
        assert_eq!(rt.execute("run_command", args)["policy_refusal"], true);
    }
    for args in [build, check] {
        let result = rt.execute("run_command", args);
        assert_eq!(result["status"], "passed", "{result}");
    }
}

fn transfer(
    rt: &mut Runtime,
    response: String,
    capacity: impl FnMut(&File) -> Result<u64, String>,
) -> Value {
    transfer_to(rt, "asset", response, capacity)
}

fn transfer_to(
    rt: &mut Runtime,
    path: &str,
    response: String,
    capacity: impl FnMut(&File) -> Result<u64, String>,
) -> Value {
    let (addr, worker) = raw_get("/", response);
    let args = request(path, &format!("http://{addr}/"));
    let (PreparedAction::Download(command, destination), _) =
        rt.prepare("run_command", &args).unwrap()
    else {
        panic!()
    };
    let result = rt.commit_download(command, destination, capacity);
    worker.join().unwrap();
    result
}

#[test]
fn truncated_download_reports_staging_cleanup_failure_and_recovery_path() {
    use std::os::unix::fs::PermissionsExt;

    let (root, mut rt) = runtime();
    let vendor = root.path().join("vendor");
    fs::create_dir(&vendor).unwrap();
    let original = vendor.metadata().unwrap().permissions();
    let response = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc".into();
    let result = transfer_to(&mut rt, "vendor/asset", response, |file| {
        if file.metadata().unwrap().is_file() {
            // Keep the staged descriptor writable but prevent unlinkat.
            fs::set_permissions(&vendor, fs::Permissions::from_mode(0o500)).unwrap();
        }
        Ok(100)
    });
    fs::set_permissions(&vendor, original).unwrap();
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["download_published"], false);
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("Content-Length mismatch: received 3 of 5 bytes"));
    assert!(error.contains("cleanup failed"), "{result}");
    let recovery = result["recovery_path"].as_str().unwrap();
    assert!(recovery.starts_with("vendor/.cognix-download-"));
    assert!(error.contains(recovery) && error.contains("Inspect"));
    let remaining = root.path().join(recovery);
    assert_eq!(fs::read(&remaining).unwrap(), b"abc");
    assert!(error.contains(&format!("inode {}", remaining.metadata().unwrap().ino())));
    assert!(rt.modified.contains(recovery));
    assert!(!vendor.join("asset").exists());
    assert!(!rt.modified.contains("vendor/asset"));
}

#[test]
fn cleanup_leaves_a_replacement_at_the_staging_name_alone() {
    let (root, mut rt) = runtime();
    let response = "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc".into();
    let result = transfer(&mut rt, response, |file| {
        let info = file.metadata().unwrap();
        if info.is_file() && info.len() == 3 {
            let staging = fs::read_dir(root.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            fs::remove_file(&staging).unwrap();
            fs::write(staging, "user").unwrap();
        }
        Ok(100)
    });
    assert_eq!(result["status"], "failed", "{result}");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Staging name was replaced")
    );
    let recovery = result["recovery_path"].as_str().unwrap();
    assert_eq!(fs::read(root.path().join(recovery)).unwrap(), b"user");
    assert!(rt.modified.is_empty());
}

#[test]
fn connection_failure_and_empty_reply_have_distinct_causes() {
    let (root, mut rt) = runtime();
    // A closed loopback port can be claimed by another test. Check curl's
    // connection failure code directly and exercise header EOF with a real GET.
    assert!(curl_failure(7).contains("Could not connect"));
    let empty = transfer(&mut rt, String::new(), |_| Ok(100));
    assert_eq!(empty["status"], "failed", "{empty}");
    assert_eq!(empty["exit_code"], 52, "{empty}");
    assert!(
        empty["error"].as_str().unwrap().contains("Empty reply"),
        "{empty}"
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn limits_unknown_capacity_and_incomplete_responses_leave_no_files() {
    let (root, mut rt) = runtime();
    rt.download = DownloadLimits {
        max_size_bytes: Some(5),
        min_free_disk_bytes: 10,
    };
    for (response, free, reason) in [
        (
            "200 OK\r\nContent-Length: 5\r\n\r\n",
            14,
            "min_free_disk_gb",
        ),
        (
            "200 OK\r\nConnection: close\r\n\r\nabcdef",
            100,
            "max_size_gb",
        ),
        (
            "200 OK\r\nContent-Length: 5\r\n\r\nabc",
            100,
            "Content-Length mismatch: received 3 of 5 bytes",
        ),
        (
            "200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
            100,
            "Incomplete download",
        ),
        (
            "206 Partial Content\r\nContent-Length: 2\r\n\r\nab",
            100,
            "HTTP 206",
        ),
        (
            "502 Bad Gateway\r\nContent-Length: 6\r\n\r\nsecret",
            100,
            "Upstream HTTP 502",
        ),
    ] {
        let result = transfer(&mut rt, format!("HTTP/1.1 {response}"), |_| Ok(free));
        assert_eq!(result["status"], "failed", "{result}");
        assert!(
            result["error"].as_str().unwrap().contains(reason),
            "{result}"
        );
        if reason.ends_with("_gb") && response.contains("Content-Length") {
            assert_eq!(result["bytes"], 0);
        }
        assert!(!result.to_string().contains("secret"));
        assert!(!result.to_string().contains("abc"));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }
    let result = transfer(&mut rt, "HTTP/1.1 200 OK\r\n\r\nabc".into(), |fd| {
        if fd.metadata().unwrap().is_dir() {
            Ok(100)
        } else {
            Err("capacity unavailable".into())
        }
    });
    assert_eq!(result["error"], "capacity unavailable");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn falling_space_or_cancellation_after_first_write_discards_staging() {
    for cancel in [false, true] {
        let (root, mut rt) = runtime();
        let signal = rt.cancel.clone();
        rt.download.min_free_disk_bytes = 10;
        let response = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
            "x".repeat(BLOCK + 1)
        );
        let result = transfer(&mut rt, response, |file| {
            let info = file.metadata().unwrap();
            if info.is_file() && info.len() > 0 {
                if cancel {
                    signal.cancel();
                } else {
                    return Ok(10);
                }
            }
            Ok(1_000_000)
        });
        assert!(
            (1..=BLOCK as u64).contains(&result["bytes"].as_u64().unwrap()),
            "{result}"
        );
        if cancel {
            assert_eq!(result["status"], "canceled");
        } else {
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("min_free_disk_gb")
            );
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        assert!(rt.modified.is_empty());
    }
}

#[test]
fn stalled_download_obeys_deadline() {
    let (root, mut rt) = runtime();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    rt.timeout = Duration::from_millis(100);
    let result = rt.execute(
        "run_command",
        request(
            "asset",
            &format!("http://{}/", listener.local_addr().unwrap()),
        ),
    );
    assert_eq!(result["status"], "limit_reached", "{result}");
    assert!(result["error"].as_str().unwrap().contains("deadline"));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn redirect_does_not_contact_target_and_denials_span_get_forms() {
    let (root, mut rt) = runtime();
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", target.local_addr().unwrap());
    let url = format!("{origin}/redirected");
    let result = transfer(
        &mut rt,
        format!("HTTP/1.1 302 Found\r\nLocation: {url}\r\n\r\n"),
        |_| Ok(100),
    );
    assert_eq!(result["status"], "failed");
    assert_eq!(result["redirect_location"], url);
    rt.denied_network_origins.push(origin);
    rt.approve = Box::new(|_, _| panic!("denied before approval"));
    assert_eq!(
        rt.execute("run_command", request("asset", &url))["policy_refusal"],
        true
    );
    rt.denied_network_origins.clear();
    rt.approve = Box::new(|_, _| false);
    assert_eq!(
        rt.execute("run_command", request("asset", &url))["status"],
        "denied"
    );
    rt.approve = Box::new(|_, _| panic!("already denied"));
    assert_eq!(
        rt.execute("run_command", json!({"argv":["curl",url]}))["policy_refusal"],
        true
    );
    assert_eq!(
        target.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn refuses_aliases_read_only_and_destination_changes() {
    let (root, mut rt) = runtime();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), root.path().join("link")).unwrap();
    symlink(outside.path().join("target"), root.path().join("leaf")).unwrap();
    fs::write(root.path().join("existing"), "keep").unwrap();
    fs::create_dir(root.path().join("vendor")).unwrap();
    let url = "http://127.0.0.1:1/";
    rt.approve = Box::new(|_, _| panic!("invalid destination"));
    for path in [
        "/tmp/out",
        "../out",
        ".Git/data",
        "link/out",
        "leaf",
        "existing",
        "vendor//file",
        "Vendor/file",
    ] {
        assert_eq!(
            rt.execute("run_command", request(path, url))["executed"],
            false
        );
    }
    rt.allowed_commands = vec![vec!["curl".into(), url.into()]];
    assert_eq!(
        rt.execute("run_command", request("asset", url))["policy_refusal"],
        true
    );
    rt.allowed_commands.clear();
    let mut combined = request("asset", url);
    combined["http_get"] = json!(true);
    assert_eq!(rt.execute("run_command", combined)["policy_refusal"], true);
    rt.sandbox_mode = SandboxMode::ReadOnly;
    assert_eq!(
        rt.execute("run_command", request("asset", url))["policy_refusal"],
        true
    );
    rt.sandbox_mode = SandboxMode::WorkspaceWrite;
    let vendor = root.path().join("vendor");
    let external = outside.path().to_owned();
    rt.approve = Box::new(move |_, _| {
        fs::rename(&vendor, vendor.with_file_name("old")).unwrap();
        symlink(&external, &vendor).unwrap();
        true
    });
    let result = rt.execute("run_command", request("vendor/file", url));
    assert_eq!(result["executed"], false);
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    assert_eq!(fs::read(root.path().join("existing")).unwrap(), b"keep");
}

#[test]
fn refused_patch_cannot_be_replaced_with_a_download() {
    let (root, mut rt) = runtime();
    rt.approval_mode = crate::runtime::ApprovalMode::Auto;
    rt.approve = Box::new(|_, _| false);
    let refused = rt.execute(
        "apply_patch",
        json!({"path":"asset","old_text":null,"new_text":"x"}),
    );
    assert_eq!(refused["status"], "denied");
    rt.approve = Box::new(|_, _| panic!("refused before approval"));
    let result = rt.execute("run_command", request("asset", "http://127.0.0.1:1/"));
    assert_eq!(result["policy_refusal"], true);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn concurrent_creation_is_preserved() {
    let (root, mut rt) = runtime();
    let path = root.path().join("asset");
    let result = transfer(
        &mut rt,
        "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nnew".into(),
        |fd| {
            let info = fd.metadata().unwrap();
            if info.is_file() && info.len() == 3 {
                fs::write(&path, "user").unwrap();
            }
            Ok(100)
        },
    );
    assert_eq!(result["status"], "failed");
    assert_eq!(fs::read(path).unwrap(), b"user");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}
