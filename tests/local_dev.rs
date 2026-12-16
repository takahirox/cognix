use cognix::commands::LocalDevPolicy;
use serde_json::{Value, json};

#[test]
fn strict_host_rules() {
    let serve = json!({"argv":["pwd"],"port":8000,"mode":"serve","path":"/ready","expect":"ok"});
    assert!(serve.to_string().parse::<LocalDevPolicy>().is_ok());
    for (name, values) in [
        ("argv", json!([[], [""], ["curl", "http://localhost/"]])),
        ("port", json!([0, -1, 65536, "80", null])),
        ("mode", json!(["both", "test", "listen"])),
        (
            "path",
            json!([
                "",
                "//remote",
                "http://localhost/",
                "/#x",
                "/a\r\nX: bad",
                "/a b"
            ]),
        ),
        ("expect", json!(["", null])),
        ("host", json!(["127.0.0.1"])),
    ] {
        for value in values.as_array().unwrap() {
            let mut invalid = serve.clone();
            invalid[name] = value.clone();
            assert!(
                invalid.to_string().parse::<LocalDevPolicy>().is_err(),
                "{invalid}"
            );
        }
    }
}

#[cfg(target_os = "macos")]
mod sandbox {
    use super::*;
    use cognix::{Cancellation, runtime::Runtime};
    use std::{fs, net::TcpListener, path::Path, time::Duration};

    const PYTHON: &str = "/opt/homebrew/bin/python3";
    const APP: &str = r#"
from http.server import HTTPServer, BaseHTTPRequestHandler
import sys
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200 if self.path == '/ready' else 404)
        self.end_headers()
        self.wfile.write(b'hello from the project')
if __name__ == '__main__':
    with HTTPServer(('127.0.0.1', int(sys.argv[1])), Handler) as server:
        print('ready', flush=True)
        server.serve_forever()
"#;
    const TEST: &str = r#"
from app import Handler, HTTPServer
from http.client import HTTPConnection
from socket import create_connection
from threading import Thread
import sys
port = int(sys.argv[1])
for host in ('127.0.0.1', '::1'):
    try:
        with create_connection((host, port), timeout=0.6):
            raise AssertionError(f'{host} already listening')
    except ConnectionRefusedError:
        pass
with HTTPServer(('127.0.0.1', port), Handler) as server:
    worker = Thread(target=server.handle_request)
    worker.start()
    client = HTTPConnection(*server.server_address, timeout=2)
    client.request('GET', '/ready')
    response = client.getresponse()
    assert response.status == 200 and response.read() == b'hello from the project'
    worker.join()
    print('HTTP 200 OK')
try:
    with create_connection(server.server_address, timeout=2):
        raise AssertionError('listener survived server_close')
except ConnectionRefusedError:
    pass
"#;

    fn listener() -> TcpListener {
        TcpListener::bind(("127.0.0.1", 0)).unwrap()
    }

    fn port() -> u16 {
        use std::sync::atomic::{AtomicU32, Ordering};

        // These ports must stay available between launches. Port zero picks
        // from the same ephemeral range as parallel clients on macOS. Give
        // each test a distinct candidate below that range, offset per run.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let start = (std::process::id() % 1000) * 20;
        for _ in 0..100 {
            let offset = NEXT.fetch_add(1, Ordering::Relaxed);
            let port = 20_000 + ((start + offset) % 20_000) as u16;
            if TcpListener::bind(("127.0.0.1", port)).is_ok()
                && TcpListener::bind(("::1", port)).is_ok()
            {
                return port;
            }
        }
        panic!("no available loopback test port");
    }

    #[track_caller]
    fn assert_port_reusable(port: u16) {
        use std::net::{Ipv4Addr, TcpStream};

        let address = (Ipv4Addr::LOCALHOST, port).into();
        assert_eq!(
            TcpStream::connect_timeout(&address, Duration::from_millis(250))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::ConnectionRefused,
            "{address}"
        );
        TcpListener::bind(address).unwrap_or_else(|e| panic!("cannot reuse {address}: {e}"));
    }

    fn serve(argv: &Value, port: u16) -> Value {
        json!({"argv":argv,"port":port,"mode":"serve","path":"/ready","expect":"hello from the project"})
    }
    fn runtime(root: &Path, rule: &Value) -> Runtime {
        let mut rt = Runtime::new(
            root,
            Box::new(|_, preview| {
                for fragment in ["direct", "listener", "client", "timeout_ms", "Children"] {
                    assert!(preview.contains(fragment), "{preview}");
                }
                true
            }),
            Cancellation::default(),
        )
        .unwrap();
        rt.local_dev = Some(rule.to_string().parse().unwrap());
        rt.timeout = Duration::from_secs(6);
        rt
    }
    fn run(rt: &mut Runtime, argv: &Value) -> Value {
        rt.execute("run_command", json!({"argv":argv}))
    }
    #[test]
    fn unchanged_app_and_integration_test_reuse_one_port() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let port = port();
        let files = [
            ("app.py", APP),
            ("test.py", TEST),
            ("start.sh", "exec /opt/homebrew/bin/python3 app.py \"$1\"\n"),
            ("test.sh", "exec /opt/homebrew/bin/python3 test.py \"$1\"\n"),
        ];
        for (name, text) in files {
            fs::write(root.join(name), text).unwrap();
        }
        let argv = json!(["sh", "start.sh", port.to_string()]);
        let mut rt = runtime(root, &serve(&argv, port));
        for _ in 0..2 {
            let result = run(&mut rt, &argv);
            assert_eq!(result["status"], "passed", "{result}");
            assert_eq!(result["http_status"], 200);
            assert_eq!(result["body_matched"], true);
            assert_eq!(result["server_stopped"], true);
            assert!(result["output"].as_str().unwrap().contains("GET /ready"));
        }
        let argv = json!(["sh", "test.sh", port.to_string()]);
        let mut rt = runtime(root, &json!({"argv":argv,"port":port,"mode":"test"}));
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
        assert_eq!(result["exit_code"], 0);
        assert!(result["output"].as_str().unwrap().contains("HTTP 200 OK"));
        for (name, text) in files {
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), text);
        }
    }

    #[test]
    fn approved_http_test_stops_and_reaps_its_child_server() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let port = port();
        fs::write(root.join("app.py"), APP).unwrap();
        let test = r#"
from http.client import HTTPConnection
import signal, subprocess, sys
child = subprocess.Popen([sys.executable, 'app.py', sys.argv[1]], stdout=subprocess.PIPE)
assert child.stdout.readline() == b'ready\n'
client = HTTPConnection('127.0.0.1', int(sys.argv[1]), timeout=2)
client.request('GET', '/ready')
response = client.getresponse()
assert response.status == 200 and response.read() == b'hello from the project'
child.terminate()
assert child.wait(timeout=2) == -signal.SIGTERM
print('HTTP 200 and child reaped')
"#;
        let argv = json!([PYTHON, "-c", test, port.to_string()]);
        let mut rt = runtime(root, &json!({"argv":argv,"port":port,"mode":"test"}));
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
        assert_eq!(result["exit_code"], 0);
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("HTTP 200 and child reaped")
        );
        assert_port_reusable(port);
    }

    #[test]
    fn unchanged_node_server_uses_the_bound_socket() {
        if !Path::new("/opt/homebrew/bin/npm").is_file() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let port = port();
        let package = r#"{"scripts":{"dev":"exec node server.cjs"}}"#;
        let server = format!(
            r#"
// Keep npm's child alive briefly while npm forwards the host's SIGTERM.
process.on('SIGTERM', () => {{
    console.log('server stopping');
    setTimeout(() => process.exit(0), 50);
}});
require('node:http').createServer((req, res) => {{
    res.end('hello from the project');
}}).listen({port}, '127.0.0.1');
"#
        );
        fs::write(root.join("package.json"), package).unwrap();
        fs::write(root.join("server.cjs"), &server).unwrap();
        let argv = json!(["npm", "run", "dev"]);
        let result = run(&mut runtime(root, &serve(&argv, port)), &argv);
        assert_eq!(result["status"], "passed", "{result}");
        assert_eq!(result["http_status"], 200);
        assert_eq!(result["body_matched"], true);
        assert_eq!(result["server_stopped"], true, "{result}");
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("server stopping"), "{result}");
        assert!(!output.contains("EPERM"), "{result}");
        assert_eq!(
            fs::read_to_string(root.join("package.json")).unwrap(),
            package
        );
        assert_eq!(fs::read_to_string(root.join("server.cjs")).unwrap(), server);
        assert_port_reusable(port);
    }

    #[test]
    fn direct_tcp_requires_host_rule_and_fresh_consent() {
        let project = tempfile::tempdir().unwrap();
        let argv = json!(["pwd"]);
        let mut rt = Runtime::new(
            project.path(),
            Box::new(|_, _| panic!("unexpected review")),
            Cancellation::default(),
        )
        .unwrap();
        rt.ollama_port = 3456;
        for port in [11434, 3456] {
            rt.local_dev = Some(serve(&argv, port).to_string().parse().unwrap());
            assert_eq!(run(&mut rt, &argv)["status"], "not_run");
        }
        rt.local_dev = Some(serve(&argv, 80).to_string().parse().unwrap());
        for origin in [
            "http://localhost",
            "https://[::1]:80",
            "http://service.invalid",
            "http://127.0.0.1",
        ] {
            rt.denied_network_origins = vec![origin.into()];
            assert_eq!(run(&mut rt, &argv)["status"], "not_run");
        }
        rt.denied_network_origins.clear();
        for args in [
            json!({"argv":argv,"http_get":true}),
            json!({"argv":argv,"local_dev":true}),
        ] {
            assert_eq!(rt.execute("run_command", args)["executed"], false);
        }
        rt.allowed_commands = vec![vec!["ls".into()]];
        assert_eq!(run(&mut rt, &argv)["status"], "not_run");
        rt.allowed_commands.clear();
        rt.approve = Box::new(|_, preview| {
            assert!(preview.contains("No outbound command connections") && preview.contains("pwd"));
            false
        });
        assert_eq!(run(&mut rt, &argv)["status"], "denied");
        let mismatched = json!([
            PYTHON,
            "-c",
            "import socket; socket.socket().bind(('127.0.0.1', 0))"
        ]);
        rt.approve = Box::new(|_, preview| {
            assert!(!preview.contains("direct local TCP"));
            true
        });
        for _ in 0..2 {
            let result = run(&mut rt, &mismatched);
            assert_eq!(result["status"], "failed", "{result}");
            assert!(
                result["output"]
                    .as_str()
                    .unwrap()
                    .contains("PermissionError")
            );
            assert!(result.get("local_dev").is_none());
        }
    }

    #[test]
    fn refused_get_blocks_broker_retry_and_conflicting_tcp_grants_before_review() {
        let project = tempfile::tempdir().unwrap();
        let port = port();
        let argv = json!(["touch", "launched"]);
        let test = json!({"argv":argv,"port":port,"mode":"test"});
        let mut rt = runtime(project.path(), &test);
        rt.approve = Box::new(|_, _| false);
        let get = json!(["curl", format!("http://127.0.0.1:{port}/ready")]);
        assert_eq!(run(&mut rt, &get)["status"], "denied");
        rt.approve = Box::new(|_, _| panic!("refused request reached review"));
        let assert_refused = |result: Value| {
            assert_eq!(result["executed"], false, "{result}");
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("previously refused")
            );
        };
        assert_refused(run(&mut rt, &get));
        assert_refused(run(&mut rt, &argv));
        rt.local_dev = Some(serve(&argv, port).to_string().parse().unwrap());
        assert_refused(run(&mut rt, &argv));
        // The refusal must not suppress review of a different port.
        rt.approve = Box::new(|_, _| false);
        let other = json!({"argv":argv,"port":8080,"mode":"test"});
        rt.local_dev = Some(other.to_string().parse().unwrap());
        assert_eq!(run(&mut rt, &argv)["status"], "denied");
        assert!(!project.path().join("launched").exists());
    }

    #[test]
    fn occupied_port_never_runs_or_probes() {
        let project = tempfile::tempdir().unwrap();
        let argv = json!(["touch", "launched"]);
        for addr in ["127.0.0.1", "0.0.0.0", "::1", "::"] {
            let service = TcpListener::bind((addr, 0)).unwrap();
            let port = service.local_addr().unwrap().port();
            let mut rt = runtime(project.path(), &serve(&argv, port));
            let result = run(&mut rt, &argv);
            assert_eq!(result["status"], "not_run", "{result}");
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("Address already in use"),
                "{result}"
            );
            assert_eq!(result["local_dev"]["rule"]["port"], port);
            assert!(!project.path().join("launched").exists());
            service.set_nonblocking(true).unwrap();
            assert_eq!(
                service.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn sandbox_guards_listener_client_and_child_file_access() {
        use std::net::{TcpStream, UdpSocket};
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let unrelated = listener();
        // Route selection only. No UDP packet is sent.
        let route = UdpSocket::bind("0.0.0.0:0").unwrap();
        route.connect("192.0.2.1:80").unwrap();
        let lan = route.local_addr().unwrap().ip();
        assert!(!lan.is_loopback() && !lan.is_unspecified());
        let port = port();
        let root = project.path();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/config"), "protected").unwrap();
        fs::write(root.join("app.py"), APP).unwrap();
        fs::write(
            root.join("probe.py"),
            r#"
import _socket, errno, os, socket, sys, subprocess
port, other, lan, outside, mode = sys.argv[1:]
port = int(port)
assert not any(k.startswith("COGNIX_") for k in os.environ)
for op in [lambda:open(outside+"/outside","w"),lambda:open(".git/config")]:
    try: op()
    except PermissionError: pass
    else: raise AssertionError("unexpected file access")
# Bypass the runtime hook. Even an unreserved address must fail at the kernel
# boundary, independently of what interfaces existed at command startup.
for host in ["127.0.0.1","::1","0.0.0.0","::","::ffff:0.0.0.0",lan,"::ffff:"+lan]:
    with socket.socket(socket.AF_INET6 if ":" in host else socket.AF_INET) as s:
        s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
        s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEPORT,1)
        try: _socket.socket.bind(s,(host,port))
        except PermissionError as e: assert e.errno == errno.EPERM,e
        else: raise AssertionError("unexpected bind")
for host,p,op in [("127.0.0.1",int(other),"connect"),("127.0.0.1",0,"bind"),
                  ("192.0.2.1",port,"connect"),("192.0.2.1",port,"bind")]:
    with socket.socket() as s:
        s.settimeout(1)
        try: getattr(s,op)((host,p))
        except PermissionError: pass
        else: raise AssertionError((op,p))
with socket.socket() as s:
    try: s.listen()
    except PermissionError: pass
    else: raise AssertionError("unexpected implicit bind")
with socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as s:
    try: s.bind(("127.0.0.1",port))
    except PermissionError: pass
    else: raise AssertionError("unexpected UDP")
if mode == "serve":
    with socket.socket() as s:
        try: s.connect(("127.0.0.1",port))
        except PermissionError: pass
        else: raise AssertionError("unexpected outbound TCP")
    sys.exit(subprocess.call([sys.executable,"app.py",str(port)]))
with socket.socket(socket.AF_INET6) as s:
    s.bind(("::1",port))
    assert s.getsockname()[:2] == ("::1",port)
    s.listen()
    with socket.create_connection(("::1",port),timeout=2) as c:
        conn,_ = s.accept()
        with conn: conn.sendall(b"v6")
        assert c.recv(2) == b"v6"
with socket.socket() as s:
    s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
    s.bind(("127.0.0.1",port))
    assert s.getsockname() == ("127.0.0.1",port)
    s.listen()
    open("listening","w").close()
    with socket.create_connection(("127.0.0.1",port),timeout=2) as c:
        conn,_ = s.accept()
        with conn: conn.sendall(b"local")
        assert c.recv(5) == b"local"
    import time
    while not os.path.exists("checked"): time.sleep(.01)
"#,
        )
        .unwrap();
        for mode in ["serve", "test"] {
            let argv = json!([
                "sh",
                "-c",
                "\"$@\"",
                "probe",
                PYTHON,
                "probe.py",
                port.to_string(),
                unrelated.local_addr().unwrap().port().to_string(),
                lan.to_string(),
                outside.path(),
                mode
            ]);
            let rule = if mode == "serve" {
                serve(&argv, port)
            } else {
                json!({"argv":argv,"port":port,"mode":"test"})
            };
            let mut rt = runtime(root, &rule);
            let worker = (mode == "test").then(|| {
                let root = root.to_owned();
                std::thread::spawn(move || {
                    let end = std::time::Instant::now() + Duration::from_secs(4);
                    while !root.join("listening").exists() && std::time::Instant::now() < end {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    assert!(root.join("listening").exists());
                    assert!(
                        TcpStream::connect_timeout(&(lan, port).into(), Duration::from_millis(500))
                            .is_err()
                    );
                    fs::write(root.join("checked"), "").unwrap();
                })
            });
            let result = run(&mut rt, &argv);
            assert_eq!(result["status"], "passed", "{result}");
            if let Some(worker) = worker {
                worker.join().unwrap();
            }
        }
        unrelated.set_nonblocking(true).unwrap();
        assert_eq!(
            unrelated.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(!outside.path().join("outside").exists());
    }

    #[test]
    fn startup_and_http_failures_never_pass() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join("app.py"), APP).unwrap();
        let port = port();
        for code in [0, 17] {
            let argv = json!(["sh", "-c", format!("echo startup; exit {code}")]);
            let result = run(&mut runtime(root, &serve(&argv, port)), &argv);
            assert_eq!(result["status"], "failed", "{result}");
            assert_eq!(result["exit_code"], code);
            assert!(result["error"].as_str().unwrap().contains("exited before"));
            assert_eq!(result["output"], "startup\n");
        }
        let argv = json!([PYTHON, "app.py", port.to_string()]);
        for (key, value, status, matched) in [
            ("expect", "wrong", 200, false),
            ("path", "/missing", 404, true),
        ] {
            let mut rule = serve(&argv, port);
            rule[key] = json!(value);
            let result = run(&mut runtime(root, &rule), &argv);
            assert_eq!(result["status"], "failed", "{result}");
            assert_eq!(result["http_status"], status);
            assert_eq!(result["body_matched"], matched);
            assert_eq!(result["server_stopped"], true);
            assert_port_reusable(port);
        }
    }

    #[test]
    fn one_shot_server_exit_preserves_only_complete_http_responses() {
        let project = tempfile::tempdir().unwrap();
        let port = port();
        // Put the match at the end so the probe still has work after the
        // final write. A missing byte must fail even when the text matches.
        for extra in [0, 1] {
            let argv = json!([
                PYTHON,
                "-c",
                r#"
from http.server import BaseHTTPRequestHandler, HTTPServer
import os, sys
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        body = b'x' * 4_000_000 + b'hello'
        self.send_response(200)
        self.send_header('Content-Length', str(len(body) + int(sys.argv[2])))
        self.end_headers()
        self.wfile.write(body)
HTTPServer(('127.0.0.1', int(sys.argv[1])), Handler).handle_request()
os._exit(0)
"#,
                port.to_string(),
                extra.to_string()
            ]);
            let mut rule = serve(&argv, port);
            rule["expect"] = json!("hello");
            let result = run(&mut runtime(project.path(), &rule), &argv);
            assert_eq!(result["exit_code"], 0, "{result}");
            assert_eq!(result["server_stopped"], true);
            if extra == 0 {
                assert_eq!(result["status"], "passed", "{result}");
                assert_eq!(result["http_status"], 200);
                assert_eq!(result["body_matched"], true);
            } else {
                assert_eq!(result["status"], "failed", "{result}");
                assert!(
                    result["error"]
                        .as_str()
                        .unwrap()
                        .contains("HTTP check failed"),
                    "{result}"
                );
            }
            assert_port_reusable(port);
        }
    }

    #[test]
    fn matching_http_does_not_hide_server_failures() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join("app.py"), APP).unwrap();
        let port = port();
        for mode in ["immediate", "shutdown", "self-signal"] {
            let argv = json!([
                PYTHON,
                "-c",
                r#"
from app import Handler, HTTPServer
import os, signal, sys
with HTTPServer(('127.0.0.1', int(sys.argv[1])), Handler) as server:
    if sys.argv[2] == "shutdown":
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(17))
        server.serve_forever()
    server.handle_request()
    if sys.argv[2] == "self-signal":
        os.kill(os.getpid(), signal.SIGTERM)
    sys.exit(17)
"#,
                port.to_string(),
                mode
            ]);
            let result = run(&mut runtime(root, &serve(&argv, port)), &argv);
            assert_eq!(result["status"], "failed", "{result}");
            assert_eq!(
                result["exit_code"],
                if mode == "self-signal" { -15 } else { 17 },
                "{result}"
            );
            assert_eq!(result["server_stopped"], true);
            if mode == "shutdown" {
                assert_eq!(result["http_status"], 200);
                assert_eq!(result["body_matched"], true);
            }
            assert_port_reusable(port);
        }
    }

    #[test]
    fn stalled_http_and_descendants_stop_on_cancel_timeout_and_overflow() {
        use std::{thread, time::Instant};
        let port = port();
        for (mode, status) in [
            ("cancel", "canceled"),
            ("timeout", "limit_reached"),
            ("overflow", "limit_reached"),
        ] {
            let project = tempfile::tempdir().unwrap();
            let root = project.path();
            let ready = root.join("ready");
            let argv = json!([
                PYTHON,
                "-c",
                r#"
import socket,sys,os,time
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
s.bind(("127.0.0.1",int(sys.argv[1])))
s.listen()
if os.fork() == 0:
    c,_ = s.accept()
    assert c.recv(256).startswith(b"GET /ready ")
    open("ready","w").close()
    if sys.argv[2]=="overflow": print("x"*2048,flush=True)
time.sleep(15)
"#,
                port.to_string(),
                mode
            ]);
            let mut rt = runtime(root, &serve(&argv, port));
            rt.output_limit = 512;
            if mode == "timeout" {
                rt.timeout = Duration::from_secs(1);
            }
            let cancel = rt.cancel.clone();
            let marker = ready.clone();
            let worker = (mode == "cancel").then(|| {
                thread::spawn(move || {
                    let end = Instant::now() + Duration::from_secs(4);
                    while !marker.exists() && Instant::now() < end {
                        thread::sleep(Duration::from_millis(10));
                    }
                    cancel.cancel();
                })
            });
            let result = run(&mut rt, &argv);
            if let Some(worker) = worker {
                worker.join().unwrap();
            }
            assert_eq!(result["status"], status, "{result}");
            assert!(ready.exists(), "{result}");
            assert_port_reusable(port);
        }
    }

    #[test]
    fn wildcard_claim_during_startup_blocks_socket_handoff() {
        use socket2::{Domain, Socket, Type};
        use std::{net::SocketAddr, thread, time::Instant};

        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let port = port();
        let argv = json!([
            PYTHON,
            "-c",
            r#"
import os, socket, sys, time
open('ready', 'w').close()
while not os.path.exists('claimed'): time.sleep(.01)
with socket.socket() as s:
    s.bind(('127.0.0.1', int(sys.argv[1])))
"#,
            port.to_string()
        ]);
        let rule = json!({"argv":argv,"port":port,"mode":"test"});
        let result = thread::scope(|scope| {
            let command = scope.spawn(|| run(&mut runtime(root, &rule), &argv));
            let end = Instant::now() + Duration::from_secs(4);
            while !root.join("ready").exists() {
                assert!(Instant::now() < end);
                thread::sleep(Duration::from_millis(10));
            }
            // Claim the wildcard without opening a listener on the network.
            let other = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            other.set_reuse_address(true).unwrap();
            let wildcard = SocketAddr::from(([0; 4], port));
            other.bind(&wildcard.into()).unwrap();
            fs::write(root.join("claimed"), "").unwrap();
            command.join().unwrap()
        });
        assert_eq!(result["status"], "failed", "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("Address already in use"),
            "{result}"
        );
        assert_port_reusable(port);
    }

    #[test]
    fn late_unrelated_listener_receives_no_http_or_signals() {
        use std::{io::Read, thread, time::Instant};
        let port = port();
        let project = tempfile::tempdir().unwrap();
        let ready = project.path().join("ready");
        let argv = json!(["sh", "-c", "touch ready; sleep 10"]);
        let worker = thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(4);
            while !ready.exists() && Instant::now() < end {
                thread::sleep(Duration::from_millis(5));
            }
            let other = TcpListener::bind(("127.0.0.1", port)).unwrap();
            other.set_nonblocking(true).unwrap();
            loop {
                if let Ok((mut client, _)) = other.accept() {
                    client.set_nonblocking(false).unwrap();
                    client
                        .set_read_timeout(Some(Duration::from_secs(4)))
                        .unwrap();
                    assert_eq!(client.read(&mut [0; 1]).unwrap(), 0);
                    break;
                }
                assert!(Instant::now() < end);
                thread::sleep(Duration::from_millis(10));
            }
        });
        let result = run(&mut runtime(project.path(), &serve(&argv, port)), &argv);
        worker.join().unwrap();
        assert_eq!(result["status"], "failed", "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("belongs to the launched job"),
            "{result}"
        );
    }
}
