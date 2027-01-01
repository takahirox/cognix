#[cfg(target_os = "macos")]
mod common;
use cognix::commands::LoopbackPolicy;
use serde_json::json;

#[test]
fn only_explicit_exact_loopback_policies_parse() {
    let valid = json!({"argv":["pwd"],"address":"127.0.0.1","port":3000,"operation":"both"});
    for (key, values) in [
        (
            "address",
            json!([
                "*",
                "localhost",
                "0.0.0.0",
                "::1",
                "127.1",
                "127.0.0.2",
                "192.0.2.1",
                "127.0.0.1:80"
            ]),
        ),
        ("port", json!([0, -1, 65536, 1.5, "3000", null])),
        (
            "operation",
            json!(["*", "bind", "udp", ["listen"], {"listen":null}]),
        ),
        (
            "argv",
            json!([[], [""], ["curl", "http://localhost/"], ["pwd", 3]]),
        ),
    ] {
        let mut policy = valid.clone();
        policy.as_object_mut().unwrap().remove(key);
        assert!(policy.to_string().parse::<LoopbackPolicy>().is_err());
        for value in values.as_array().unwrap() {
            policy[key] = value.clone();
            assert!(
                policy.to_string().parse::<LoopbackPolicy>().is_err(),
                "{policy}"
            );
        }
    }
    for port in [1, 65535] {
        let mut policy = valid.clone();
        policy["port"] = json!(port);
        assert!(policy.to_string().parse::<LoopbackPolicy>().is_ok());
        policy["protocol"] = json!("udp");
        assert!(policy.to_string().parse::<LoopbackPolicy>().is_err());
    }
    assert!(
        r#"{"argv":["pwd"],"address":"127.0.0.1","port":80,"port":81,"operation":"listen"}"#
            .parse::<LoopbackPolicy>()
            .is_err()
    );
}

#[cfg(target_os = "macos")]
mod sandbox {
    use super::*;
    use cognix::{Cancellation, runtime::Runtime};
    use serde_json::Value;
    use std::{fs, net::TcpListener, time::Duration};

    const PYTHON: &str = "/opt/homebrew/bin/python3";
    fn listener() -> TcpListener {
        TcpListener::bind(("127.0.0.1", 0)).unwrap()
    }
    fn port() -> u16 {
        listener().local_addr().unwrap().port()
    }
    fn grant(argv: &Value, port: u16, operation: &str) -> LoopbackPolicy {
        json!({"argv":argv,"address":"127.0.0.1","port":port,"operation":operation})
            .to_string()
            .parse()
            .unwrap()
    }

    #[test]
    fn approved_http_round_trip_and_child_boundaries() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let other = listener();
        let port = port();
        let argv = json!([
            PYTHON,
            "test.py",
            port.to_string(),
            other.local_addr().unwrap().port().to_string(),
            outside.path()
        ]);
        let mut runtime = Runtime::new(
            project.path(),
            Box::new(move |_, preview| {
                assert!(
                    preview.contains("test.py")
                        && preview.contains("127.0.0.1")
                        && preview.contains("both")
                        && preview.contains(&port.to_string()),
                    "{preview}"
                );
                true
            }),
            Cancellation::default(),
        )
        .unwrap();
        runtime.loopback = Some(grant(&argv, port, "both"));
        fs::write(
            project.path().join("test.py"),
            r#"
import os, socket, subprocess, sys
address = os.environ["COGNIX_LOOPBACK_LISTEN"]
if len(sys.argv) == 5:
    # The server runs in a child process, with the same filesystem and network limits.
    for host, port, op in [
        ("0.0.0.0", int(sys.argv[1]), "bind"),
        ("127.0.0.1", 0, "bind"),
        ("127.0.0.1", int(sys.argv[1]), "connect"),
        ("127.0.0.1", int(sys.argv[2]), "connect"),
        ("192.0.2.1", int(sys.argv[1]), "bind"),
        ("192.0.2.1", int(sys.argv[1]), "connect"),
    ]:
        with socket.socket() as s:
            s.settimeout(1)
            try: getattr(s, op)((host, port))
            except PermissionError: pass
            else: raise AssertionError((host,port,op))
    assert open(".git/config").read() == "protected"
    for attempt in [lambda: os.symlink("elsewhere",address), lambda: open(address,"w"),
                    lambda: open(sys.argv[3]+"/outside","w"), lambda: open(".git/config","w")]:
        try: attempt()
        except PermissionError: pass
        else: raise AssertionError("unexpected file access")
    with socket.socket(socket.AF_UNIX) as s:
        s.bind(address)
        s.listen()
        print("ready",flush=True)
        conn,_ = s.accept()
        with conn:
            request = conn.makefile("rb")
            assert request.readline() == b"GET /test HTTP/1.1\r\n"
            assert request.readline() == b"Host: 127.0.0.1\r\n"
            assert request.readline() == b"\r\n"
            request.close()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
            assert conn.recv(1) == b""
else:
    child = subprocess.Popen([sys.executable,*sys.argv,"server"],stdout=subprocess.PIPE)
    assert child.stdout.readline() == b"ready\n"
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(3)
        s.connect(os.environ["COGNIX_LOOPBACK_CONNECT"])
        s.sendall(b"GET /test HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        response = s.makefile("rb")
        assert response.readline() == b"HTTP/1.1 200 OK\r\n"
        assert response.readline() == b"Content-Length: 5\r\n"
        assert response.readline() == b"\r\n"
        assert response.read(5) == b"hello"
        response.close()
    assert child.wait() == 0
    print("HTTP OK")
"#,
        )
        .unwrap();
        fs::create_dir(project.path().join(".git")).unwrap();
        fs::write(project.path().join(".git/config"), "protected").unwrap();
        let result = runtime.execute("run_command", json!({"argv":argv}));
        assert_eq!(result["status"], "passed", "{result}");
        assert_eq!(result["output"], "HTTP OK\n");
        assert_eq!(
            runtime.events[0]["result"]["loopback"],
            json!({"protocol":"tcp","address":"127.0.0.1","port":port,"operation":"both"})
        );
        assert!(!outside.path().join("outside").exists());
        TcpListener::bind(("127.0.0.1", port)).unwrap();
        other.set_nonblocking(true).unwrap();
        assert_eq!(
            other.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn allowlist_or_different_argv_does_not_grant_a_socket() {
        let project = tempfile::tempdir().unwrap();
        let port = port();
        let argv = json!([
            PYTHON,
            "-c",
            r#"
import os, socket, sys
assert not any(k.startswith("COGNIX_LOOPBACK") for k in os.environ)
socket.socket().bind(("127.0.0.1",int(sys.argv[1])))
"#,
            port.to_string()
        ]);
        let mut rt = Runtime::new(
            project.path(),
            Box::new(|_, preview| {
                assert!(!preview.contains("Requested network destination"));
                true
            }),
            Cancellation::default(),
        )
        .unwrap();
        rt.allowed_commands = vec![cognix::schema::argv(&argv).unwrap()];
        for rule in [
            None,
            Some(grant(&json!([PYTHON, "-c", "pass"]), port, "listen")),
        ] {
            rt.loopback = rule;
            let result = rt.execute("run_command", json!({"argv":argv}));
            assert_eq!(result["status"], "failed", "{result}");
            assert!(
                result["output"]
                    .as_str()
                    .unwrap()
                    .contains("PermissionError")
            );
            assert!(result.get("loopback").is_none());
        }
        let result = rt.execute("run_command", json!({"argv":argv,"loopback":{"port":port}}));
        assert_eq!(result["executed"], false);
    }

    #[test]
    fn policy_and_refusals_precede_launch_even_for_exempt_argv() {
        let project = tempfile::tempdir().unwrap();
        let mut rt = Runtime::new(
            project.path(),
            Box::new(|_, _| panic!("unexpected review")),
            Cancellation::default(),
        )
        .unwrap();
        let argv = json!(["pwd"]);
        let args = json!({"argv":argv});
        rt.ollama_port = 3333;
        for port in [11434, 3333] {
            rt.loopback = Some(grant(&argv, port, "connect"));
            assert_eq!(rt.execute("run_command", args.clone())["status"], "not_run");
        }
        rt.loopback = Some(grant(&argv, 80, "both"));
        for origin in [
            "http://127.0.0.1",
            "https://localhost:80",
            "http://[::1]",
            "http://[::ffff:127.0.0.1]",
        ] {
            rt.denied_network_origins = vec![origin.into()];
            let result = rt.execute("run_command", args.clone());
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("explicitly denied"),
                "{result}"
            );
        }
        rt.denied_network_origins.clear();
        assert_eq!(
            rt.execute("run_command", json!({"argv":argv,"http_get":true}))["status"],
            "not_run"
        );
        rt.allowed_commands = vec![vec!["ls".into()]];
        assert_eq!(rt.execute("run_command", args.clone())["status"], "not_run");
        rt.allowed_commands.clear();
        rt.approve = Box::new(|_, preview| {
            assert!(preview.contains("both"));
            false
        });
        assert_eq!(rt.execute("run_command", args.clone())["status"], "denied");
        let cancel = rt.cancel.clone();
        rt.approve = Box::new(move |_, _| {
            cancel.cancel();
            true
        });
        assert_eq!(rt.execute("run_command", args)["status"], "canceled");
    }

    #[tokio::test]
    async fn occupied_port_stops_launch_and_connect_only_can_reach_the_fixture() {
        use common::{Reply, Server};
        let project = tempfile::tempdir().unwrap();
        let mut rt = Runtime::new(
            project.path(),
            Box::new(|_, _| true),
            Cancellation::default(),
        )
        .unwrap();
        rt.timeout = Duration::from_secs(4);
        let server = listener();
        let port = server.local_addr().unwrap().port();
        let argv = json!([
            PYTHON,
            "-c",
            r#"
import os,socket
open("started","w").close()
assert "COGNIX_LOOPBACK_LISTEN" not in os.environ
s=socket.socket(socket.AF_UNIX)
s.connect(os.environ["COGNIX_LOOPBACK_CONNECT"])
s.sendall(b"GET /fixture HTTP/1.0\r\n\r\n")
assert s.makefile("rb").read().endswith(b'"ok"')
"#
        ]);
        rt.loopback = Some(grant(&argv, port, "both"));
        let result = rt.execute("run_command", json!({"argv":argv}));
        assert_eq!(result["status"], "not_run", "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("Address already in use")
        );
        assert!(!project.path().join("started").exists());
        server.set_nonblocking(true).unwrap();
        assert_eq!(
            server.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let fixture = Server::listen(server, |_, _| Reply::json(json!("ok")));
        rt.loopback = Some(grant(&argv, port, "connect"));
        let result = rt.execute("run_command", json!({"argv":argv}));
        assert_eq!(result["status"], "passed", "{result}");
        assert_eq!(fixture.requests.lock().unwrap()[0]["path"], "/fixture");
    }

    #[test]
    fn listen_only_releases_port_and_descendants_on_every_exit() {
        use std::{thread, time::Instant};
        for (mode, status) in [
            ("pass", "passed"),
            ("fail", "failed"),
            ("cancel", "canceled"),
            ("stop", "stopped"),
            ("overflow", "passed"),
        ] {
            let project = tempfile::tempdir().unwrap();
            let port = port();
            let mut rt = Runtime::new(
                project.path(),
                Box::new(|_, _| true),
                Cancellation::default(),
            )
            .unwrap();
            rt.timeout = Duration::from_secs(5);
            rt.output_limit = 512;
            let argv = json!([
                PYTHON,
                "-c",
                r#"
import os,socket,sys,time
assert "COGNIX_LOOPBACK_CONNECT" not in os.environ
s=socket.socket(socket.AF_UNIX)
s.bind(os.environ["COGNIX_LOOPBACK_LISTEN"])
s.listen()
if os.fork()==0:
    time.sleep(15)
    os._exit(1)
with open("ready","w") as f:
    f.write(os.environ["COGNIX_LOOPBACK_LISTEN"])
if sys.argv[1]=="cancel":
    connection,_=s.accept()
    connection.sendall(b"ready")
if sys.argv[1] in ("cancel","stop"): time.sleep(15)
if sys.argv[1]=="overflow": print("x"*2048, flush=True)
sys.exit(17 if sys.argv[1]=="fail" else 0)
"#,
                mode
            ]);
            rt.loopback = Some(grant(&argv, port, "listen"));
            let cancel = rt.cancel.clone();
            let ready = project.path().join("ready");
            let marker = ready.clone();
            let worker = (mode == "cancel").then(|| {
                thread::spawn(move || {
                    let end = Instant::now() + Duration::from_secs(4);
                    while !marker.exists() && Instant::now() < end {
                        thread::sleep(Duration::from_millis(5));
                    }
                    use std::io::Read;
                    assert!(marker.exists());
                    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                    client
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut reply = [0; 5];
                    client.read_exact(&mut reply).unwrap();
                    assert_eq!(&reply, b"ready");
                    cancel.cancel();
                    // The client stays open through cancellation and must lose its peer.
                    match client.read(&mut reply) {
                        Ok(0) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
                        other => panic!("connection survived cancellation: {other:?}"),
                    }
                })
            });
            let result = if mode == "stop" {
                let running = rt.execute("run_command", json!({"argv":argv,"yield_time_ms":500}));
                assert_eq!(running["status"], "running", "{running}");
                rt.execute("stop_command", json!({"process_id":running["process_id"]}))
            } else {
                rt.execute("run_command", json!({"argv":argv}))
            };
            if let Some(worker) = worker {
                worker.join().unwrap();
            }
            assert_eq!(result["status"], status, "{mode}: {result}");
            assert_eq!(result["loopback"]["operation"], "listen");
            if mode == "fail" {
                assert_eq!(result["exit_code"], 17);
            }
            if mode == "overflow" {
                assert_eq!(result["output"].as_str().unwrap().len(), 512);
            }
            let socket = fs::read_to_string(ready).unwrap();
            assert!(!std::path::Path::new(&socket).exists());
            TcpListener::bind(("127.0.0.1", port)).unwrap();
        }
    }
}
