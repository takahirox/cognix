use super::{
    http_fixture::{Reply, Server},
    *,
};
use crate::commands::proxy::Destination;
use std::{
    io::Write,
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

fn route(rt: &mut Runtime, target: &str, addr: &str) {
    let addr: std::net::SocketAddr = addr.parse().unwrap();
    assert!(addr.ip().is_loopback());
    rt.outbound
        .fixtures
        .insert(Destination::parse(target, None).unwrap(), addr);
}

fn assert_proxy_closed(rt: &Runtime) {
    // Another parallel command can already be listening on the released port.
    // Check the socket shared by this session and its worker instead.
    let listener = rt.outbound.listener.as_ref().expect("proxy started");
    assert!(listener.upgrade().is_none(), "proxy listener still alive");
}

#[tokio::test]
async fn proxy_setup_failure_inside_async_runtime_leaves_command_unexecuted() {
    // Descriptor limits are process-wide. Run this case alone in a child.
    const CHILD: &str = "COGNIX_TEST_PROXY_FD_LIMIT";
    if std::env::var_os(CHILD).is_none() {
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap()])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let mut rt = Runtime::new(dir.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    let limit = libc::rlimit {
        rlim_cur: 64,
        rlim_max: 64,
    };
    // SAFETY: the limit is initialized and only affects this test subprocess.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let mut files = Vec::new();
    while let Ok(file) = std::fs::File::open("/dev/null") {
        files.push(file);
    }
    // Enough for the reactor, too few to reserve both endpoints.
    files.truncate(files.len() - 6);
    let result = rt.execute(
        "run_command",
        json!({"argv":["touch","side-effect"],"tcp_relay":"echo.test:10001"}),
    );
    drop(files);
    assert_eq!(result["status"], "not_run", "{result}");
    assert_eq!(result["executed"], false);
    let error = result["error"].as_str().unwrap();
    assert!(
        error.contains("Cannot set up sandboxed command proxy"),
        "{result}"
    );
    assert!(
        error.contains(&std::io::Error::from_raw_os_error(libc::EMFILE).to_string()),
        "{result}"
    );
    assert!(!dir.path().join("side-effect").exists());
}

#[test]
fn proxy_forwards_concurrent_http_bodies_and_isolates_the_job() {
    let fixture = Server::new(|_, body| Reply::json(body.clone()));
    let dir = tempfile::tempdir().unwrap();
    let approvals = Arc::new(Mutex::new(Vec::new()));
    let approvals_copy = approvals.clone();
    let mut rt = Runtime::new(
        dir.path(),
        Box::new(move |kind, preview| {
            if kind == "network" {
                approvals_copy.lock().unwrap().push(preview.to_string());
            }
            true
        }),
        Cancellation::default(),
    )
    .unwrap();
    route(
        &mut rt,
        "packages.test:80",
        fixture.url.trim_start_matches("http://"),
    );
    let script = r#"
import os, concurrent.futures, http.client, urllib.parse
proxy = urllib.parse.urlsplit(os.environ['http_proxy'])
def post(i):
    c = http.client.HTTPConnection(proxy.hostname, proxy.port, timeout=5)
    c.request('POST', 'http://packages.test/submit?private=abc', str(i), {'Authorization':'Bearer do-not-log'})
    r = c.getresponse()
    assert r.status == 200 and r.read() == str(i).encode(), r.status
with concurrent.futures.ThreadPoolExecutor(4) as pool:
    list(pool.map(post,range(18)))
"#;
    std::fs::write(dir.path().join("post.py"), script).unwrap();
    let result = rt.execute(
        "run_command",
        json!({"argv":["sh","-ec","/opt/homebrew/bin/python3 post.py; echo done > child"]}),
    );
    assert_eq!(result["status"], "passed", "{result}");
    assert!(dir.path().join("child").exists());
    assert_proxy_closed(&rt);
    assert_eq!(fixture.requests.lock().unwrap().len(), 18);
    let prompts = approvals.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("packages.test:80")
            && prompts[0].contains("uploads")
            && prompts[0].contains("post.py")
    );
    for secret in ["private=abc", "do-not-log"] {
        assert!(!prompts[0].contains(secret) && !result.to_string().contains(secret));
    }
}

#[test]
fn truncated_diagnostics_preserve_session_approvals_and_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let mut rt = Runtime::new(dir.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    let mut targets = BTreeSet::new();
    let mut argv = vec!["curl".to_string(), "-sS".to_string()];
    for i in 0..=outbound::MAX_REPORT {
        let target = format!("pkg{i}.test:80");
        // The final approval overflows the report. Leave that host out of
        // fixture DNS so its failure also displaces an earlier approval.
        if i < outbound::MAX_REPORT {
            route(&mut rt, &target, fixture.url.trim_start_matches("http://"));
        }
        argv.push(format!("http://{target}/"));
        targets.insert(target);
    }
    for (status, args) in [
        ("approved", json!({"argv":argv,"network_scope":"session"})),
        ("reused", json!({"argv":argv})),
    ] {
        let result = rt.execute("run_command", args);
        assert_eq!(result["status"], "passed", "{result}");
        assert_eq!(result["network_requests_truncated"], true);
        let events = result["network_requests"].as_array().unwrap();
        assert_eq!(events.len(), outbound::MAX_REPORT);
        assert_eq!(events.last().unwrap()["error"], "DNS resolution failed");
        assert_eq!(result["session_tcp_grants"][status], json!(targets));
        let rendered = crate::terminal::render(&json!({"checks":[rt.events.last()],"events":[]}));
        assert!(rendered.contains("Network diagnostics truncated"));
        assert!(rendered.contains(&format!(
            "Session TCP grants {status} during this command\n    {}",
            json!(targets)
        )));
        rt.approve = Box::new(|kind, _| {
            assert_ne!(kind, "network", "session reuse should not prompt");
            true
        });
    }
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        2 * outbound::MAX_REPORT
    );
}

#[test]
fn proxy_known_decisions_do_not_wait_for_an_unrelated_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let mut rt = Runtime::new(
        dir.path(),
        Box::new(move |kind, preview| {
            if kind != "network" {
                return true;
            }
            if preview.starts_with("Public TCP to pending.test:80") {
                std::fs::write(root.join("pending"), "").unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !root.join("done").exists() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                return false;
            }
            assert!(
                preview.starts_with("Public TCP to granted.test:80")
                    || preview.starts_with("Public TCP to session.test:80"),
                "{preview}"
            );
            true
        }),
        Cancellation::default(),
    )
    .unwrap();
    rt.denied_network_origins.push("http://blocked.test".into());
    for target in ["granted.test:80", "session.test:80"] {
        route(&mut rt, target, fixture.url.trim_start_matches("http://"));
    }
    let first = rt.execute(
        "run_command",
        json!({
            "argv":["curl","-fsS","http://session.test/"],"network_scope":"session"
        }),
    );
    assert_eq!(first["status"], "passed", "{first}");
    let script = r#"
import http.client, os, time, urllib.parse
proxy = urllib.parse.urlsplit(os.environ['http_proxy'])
def request(host):
    c = http.client.HTTPConnection(proxy.hostname, proxy.port, timeout=3)
    c.request('GET', 'http://' + host + '/')
    return c
assert request('granted.test').getresponse().status == 200
pending = request('pending.test')
deadline = time.monotonic() + 3
while not os.path.exists('pending'):
    assert time.monotonic() < deadline
    time.sleep(.01)
assert request('blocked.test').getresponse().status == 403
assert request('granted.test').getresponse().status == 200
assert request('session.test').getresponse().status == 200
open('done', 'w').close()
assert pending.getresponse().status == 403
"#;
    let result = rt.execute(
        "run_command",
        json!({"argv":["/opt/homebrew/bin/python3","-c",script]}),
    );
    assert_eq!(result["status"], "passed", "{result}");
    let events = result["network_requests"].as_array().unwrap();
    assert_eq!(events.len(), 4, "{result}");
    assert_eq!(events[0]["status"], "approved");
    assert_eq!(events[1]["scope"]["host"], "blocked.test");
    assert_eq!(events[1]["policy_refusal"], true);
    assert_eq!(events[2]["status"], "reused");
    assert_eq!(events[3]["status"], "denied");
    assert_eq!(fixture.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn proxy_auto_replay_distinguishes_relays_but_preserves_command_denials() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let reviewer = Server::new(|_, body| {
        let evidence: Value =
            serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
        let scope =
            &evidence["prepared_action"]["effective_policy"]["additional_network_permission"];
        let decision = if scope["host"] == "other.test" {
            "allow"
        } else {
            "deny"
        };
        Reply::json(json!({"done":true,"message":{"role":"assistant",
            "content":json!({"decision":decision,"reason":"fixture"}).to_string()}}))
    });
    let mut rt = Runtime::new(
        dir.path(),
        Box::new(|_, _| panic!("unexpected fallback")),
        Cancellation::default(),
    )
    .unwrap();
    rt.approval_mode = ApprovalMode::Auto;
    rt.reviewer = Some(Reviewer::new(
        crate::provider::Ollama::new(
            "reviewer:local",
            &reviewer.url,
            Duration::from_secs(5),
            16384,
        )
        .unwrap(),
    ));
    rt.begin_task();
    route(
        &mut rt,
        "other.test:80",
        fixture.url.trim_start_matches("http://"),
    );
    let relay = |target| json!({"argv":["sh","-c",r#"curl -fsS "http://127.0.0.1:$COGNIX_TCP_PORT/" --noproxy '*'"#],"tcp_relay":target});
    let first = rt
        .execute_with_history("run_command", relay("refused.test:80"), &[])
        .await;
    assert_eq!(first["network_requests"][0]["status"], "denied", "{first}");
    assert_eq!(
        first["network_requests"][0]["scope"]["transport"],
        "tcp_relay"
    );
    let retry = rt
        .execute_with_history("run_command", relay("REFUSED.test:80"), &[])
        .await;
    assert_eq!(retry["executed"], false, "{retry}");
    assert_eq!(retry["policy_refusal"], true);
    let other = rt
        .execute_with_history("run_command", relay("other.test:80"), &[])
        .await;
    assert_eq!(other["status"], "passed", "{other}");
    assert_eq!(other["network_requests"][0]["status"], "approved");
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);

    let proxy = |target| {
        json!({
            "argv":["sh","-c","echo ran >> runs; curl -fsS http://proxy.test/"],
            "tcp_relay":target
        })
    };
    let denied = rt
        .execute_with_history("run_command", proxy("proxy.test:80"), &[])
        .await;
    assert_eq!(
        denied["network_requests"][0]["status"], "denied",
        "{denied}"
    );
    assert_eq!(denied["network_requests"][0]["scope"]["transport"], "proxy");
    let changed = rt
        .execute_with_history("run_command", proxy("other.test:80"), &[])
        .await;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("runs")).unwrap(),
        "ran\n"
    );
    assert_eq!(changed["policy_refusal"], true, "{changed}");
    assert_eq!(changed["executed"], false);

    let command = |target| json!({"argv":["rm","-f","unused"],"tcp_relay":target});
    let denied = rt
        .execute_with_history("run_command", command("refused.test:80"), &[])
        .await;
    assert_eq!(denied["status"], "denied", "{denied}");
    let changed = rt
        .execute_with_history("run_command", command("other.test:80"), &[])
        .await;
    assert_eq!(changed["policy_refusal"], true, "{changed}");
    assert_eq!(changed["executed"], false);
    assert_eq!(reviewer.requests.lock().unwrap().len(), 4);
}

#[test]
fn proxy_raw_relay_handles_write_shutdown_in_read_only_and_rejects_other_programs() {
    let fixture = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = fixture.local_addr().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut rt = Runtime::new(dir.path(), Box::new(|_, _| true), Cancellation::default()).unwrap();
    rt.sandbox_mode = SandboxMode::ReadOnly;
    route(&mut rt, "echo.test:10001", &addr.to_string());
    let echo = thread::spawn(move || {
        let (mut stream, _) = fixture.accept().unwrap();
        let mut buf = [0; 4];
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        let mut other = TcpStream::connect((
            "127.0.0.1",
            u16::from_be_bytes({
                let mut p = [0; 2];
                stream.read_exact(&mut p).unwrap();
                p
            }),
        ))
        .unwrap();
        // The upstream service waits for request EOF before responding.
        assert_eq!(stream.read(&mut buf).unwrap(), 0);
        other
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let _ = other.write_all(b"oops");
        let _ = other.shutdown(std::net::Shutdown::Write);
        match other.read(&mut buf) {
            Ok(0) => (),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
            result => panic!("unrelated connection was not closed: {result:?}"),
        }
        stream.write_all(b"pong").unwrap();
        fixture.set_nonblocking(true).unwrap();
        assert!(fixture.accept().is_err());
    });
    let script = r#"
import os,socket
port = int(os.environ['COGNIX_TCP_PORT'])
os.environ.clear()
s = socket.create_connection(('127.0.0.1',port),timeout=5)
s.sendall(b'ping'+port.to_bytes(2,'big'))
s.shutdown(socket.SHUT_WR)
assert s.makefile('rb').read(4)==b'pong'
try: open('forbidden','w')
except PermissionError: pass
else: raise Exception('project writable')
"#;
    let command =
        json!({"argv":["/opt/homebrew/bin/python3","-c",script],"tcp_relay":"echo.test:10001"});
    let result = rt.execute("run_command", command.clone());
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(result["network_requests"][0]["status"], "approved");
    echo.join().unwrap();

    rt.denied_network_origins
        .push("http://echo.test:10001".into());
    let denied = rt.execute("run_command", command);
    let event = &denied["network_requests"][0];
    assert_eq!(event["policy_refusal"], true, "{denied}");
    assert_eq!(event["error"], crate::commands::proxy::BLOCKED);
    assert_eq!(event["scope"]["transport"], "tcp_relay");
    assert_eq!(event["scope"]["host"], "echo.test");
    assert_eq!(rt.outbound.lookups.lock().unwrap().len(), 1);
}

// A temporary self-signed fixture CA is trusted by the test project only.
// Both names route to this process without any public DNS or network access.
struct Registry(std::process::Child);
impl Drop for Registry {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn tls_registry(root: &std::path::Path) -> (Registry, String) {
    use std::io::BufRead;
    let private = tempfile::tempdir().unwrap();
    let cert = root.join("ca.pem");
    for args in [
        "req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -keyout ca.key -subj /CN=Fixture -addext basicConstraints=critical,CA:TRUE -out ca.pem",
        "req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -keyout key.pem -subj /CN=registry.test -CA ca.pem -CAkey ca.key -addext basicConstraints=critical,CA:FALSE -addext extendedKeyUsage=serverAuth -addext subjectAltName=DNS:registry.test,DNS:cdn.test -out leaf.pem",
    ] {
        let output = Command::new("/opt/homebrew/bin/openssl")
            .current_dir(private.path())
            .args(args.split_ascii_whitespace())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::copy(private.path().join("ca.pem"), &cert).unwrap();
    let script = r#"
import http.server, json, ssl, io, tarfile, zipfile
buf = io.BytesIO()
with tarfile.open(fileobj=buf,mode='w:gz') as tar:
    for name,content in [('package.json',b'{"name":"widget","version":"1.0.0"}'),('index.js',b'module.exports=42')]:
        entry=tarfile.TarInfo('package/'+name)
        entry.size=len(content)
        tar.addfile(entry,io.BytesIO(content))
wheel = io.BytesIO()
with zipfile.ZipFile(wheel,'w') as z:
    z.writestr('widget-1.0.dist-info/METADATA','Metadata-Version: 2.1\nName: widget\nVersion: 1.0\n')
    z.writestr('widget-1.0.dist-info/WHEEL','Wheel-Version: 1.0\nTag: py3-none-any\n')
    z.writestr('widget-1.0.dist-info/RECORD','')
class Registry(http.server.BaseHTTPRequestHandler):
    def log_message(self,*args): pass
    def do_GET(self):
        if self.path.startswith('/-/ping'): body=b'{}'
        elif self.path == '/widget':
            v={'name':'widget','version':'1.0.0','dist':{'tarball':'https://registry.test/archive.tgz'}}
            body=json.dumps({'name':'widget','versions':{'1.0.0':v},'dist-tags':{'latest':'1.0.0'}}).encode()
        elif self.path == '/archive.tgz':
            self.send_response(302)
            self.send_header('Location','https://cdn.test/widget.tgz')
            self.end_headers()
            return
        elif self.path == '/widget.tgz': body=buf.getvalue()
        elif self.path == '/widget-1.0-py3-none-any.whl': body=wheel.getvalue()
        elif self.path == '/repo/info/refs?service=git-upload-pack':
            body=b'1'*40+b'\trefs/heads/main\n'
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header('Content-Length',str(len(body)))
        self.end_headers()
        self.wfile.write(body)
ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain('leaf.pem','key.pem')
server=http.server.ThreadingHTTPServer(('127.0.0.1',0),Registry)
server.socket=ctx.wrap_socket(server.socket,server_side=True)
print(server.server_port,flush=True)
server.serve_forever()
"#;
    let mut server = Registry(
        Command::new("/opt/homebrew/bin/python3")
            .current_dir(private.path())
            .args(["-c", script])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let port = std::io::BufReader::new(server.0.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
    (server, format!("127.0.0.1:{port}"))
}

fn verdict(decision: &str) -> Reply {
    Reply::json(json!({"done":true,"message":{"role":"assistant",
        "content":json!({"decision":decision,"reason":"fixture"}).to_string()}}))
}

fn auto_approving_runtime(root: &std::path::Path) -> (Runtime, Server) {
    auto_runtime(root, Server::new(|_, _| verdict("allow")))
}

fn auto_runtime(root: &std::path::Path, reviewer: Server) -> (Runtime, Server) {
    (
        review_runtime(root, &reviewer, Duration::from_secs(5)),
        reviewer,
    )
}

fn review_runtime(root: &Path, reviewer: &Server, timeout: Duration) -> Runtime {
    use crate::provider::Ollama;
    let mut rt = Runtime::new(
        root,
        Box::new(|_, _| panic!("unexpected fallback")),
        Cancellation::default(),
    )
    .unwrap();
    rt.approval_mode = ApprovalMode::Auto;
    rt.reviewer = Some(Reviewer::new(
        Ollama::new("reviewer:local", &reviewer.url, timeout, 16384).unwrap(),
    ));
    rt
}

#[tokio::test]
async fn proxy_auto_reviews_npm_install_redirect_pip_and_git_https() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cert = root.join("ca.pem");
    let (_server, addr) = tls_registry(root);
    let npmrc = "registry=https://registry.test/\ncafile=ca.pem\naudit=false\nfetch-retries=0\nupdate-notifier=true\n";
    std::fs::write(root.join(".npmrc"), npmrc).unwrap();
    std::fs::write(root.join("package.json"),r#"{"name":"fixture","version":"1.0.0","dependencies":{"widget":"1.0.0"},"scripts":{"build":"node build.js"}}"#).unwrap();
    std::fs::write(
        root.join("build.js"),
        "require('fs').writeFileSync('answer',String(require('widget')))",
    )
    .unwrap();
    let (mut rt, reviewer) = auto_approving_runtime(root);
    rt.begin_task();
    for target in ["registry.test:443", "cdn.test:443"] {
        route(&mut rt, target, &addr);
    }
    for args in [
        json!({"argv":["npm","ping"]}),
        json!({"argv":["npm","install"],"network_scope":"session"}),
        json!({"argv":["npm","run","build"]}),
        json!({"argv":["/opt/homebrew/bin/python3","-m","pip","download","--retries","0","--disable-pip-version-check","--no-deps","--cert",cert,"https://registry.test/widget-1.0-py3-none-any.whl"]}),
        json!({"argv":["git","-c",format!("http.sslCAInfo={}",cert.display()),"ls-remote","https://registry.test/repo"]}),
    ] {
        let result = rt
            .execute_with_history("run_command", args.clone(), &[])
            .await;
        assert_eq!(result["status"], "passed", "{args} {result}");
        if args["argv"][1] == "ping" {
            assert!(
                result["output"].as_str().unwrap().contains("PONG"),
                "{result}"
            );
        } else if args["argv"][1] == "run" {
            assert!(result.get("network_requests").is_none(), "{result}");
            assert_eq!(std::fs::read_to_string(root.join(".npmrc")).unwrap(), npmrc);
        } else if args["argv"][0] == "git" {
            assert!(
                result["output"]
                    .as_str()
                    .unwrap()
                    .contains("refs/heads/main"),
                "{result}"
            );
            assert_eq!(result["network_requests"][0]["status"], "reused");
        }
    }
    assert_eq!(std::fs::read_to_string(root.join("answer")).unwrap(), "42");
    assert!(root.join("widget-1.0-py3-none-any.whl").is_file());
    let untrusted = rt
        .execute_with_history(
            "run_command",
            json!({"argv":["git","ls-remote","https://registry.test/repo"]}),
            &[],
        )
        .await;
    assert_eq!(untrusted["status"], "failed", "{untrusted}");
    assert!(
        untrusted["output"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("ssl certificate problem"),
        "{untrusted}"
    );
    let calls = reviewer.requests.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for (i, request) in calls.iter().enumerate() {
        let evidence: Value =
            serde_json::from_str(request["body"]["messages"][1]["content"].as_str().unwrap())
                .unwrap();
        let action = &evidence["prepared_action"];
        let scope = &action["effective_policy"]["additional_network_permission"];
        assert_eq!(
            scope["host"],
            if i == 2 { "cdn.test" } else { "registry.test" }
        );
        assert_eq!(
            scope["duration"].as_str().unwrap().contains("session"),
            i != 0
        );
        assert_eq!(
            action["validated_arguments"]["argv"][1],
            if i == 0 { "ping" } else { "install" }
        );
    }
}

#[test]
fn proxy_denials_precede_session_grants_and_leave_other_work_available() {
    let dir = tempfile::tempdir().unwrap();
    let denied = TcpListener::bind("127.0.0.1:0").unwrap();
    denied.set_nonblocking(true).unwrap();
    let ok = Server::new(|_, _| Reply::json(json!("ok")));
    let mut rt = Runtime::new(
        dir.path(),
        Box::new(|kind, preview| {
            if kind == "network" {
                if preview.contains("Public TCP to rejected.test:443") {
                    return false;
                }
                assert!(
                    preview.starts_with("Public TCP to allowed.test:80")
                        || preview.starts_with("Public TCP to alias.test:443")
                        || preview.starts_with("Public TCP to refused.test:443"),
                    "{preview}"
                );
            }
            !preview.contains("Requested network destination")
        }),
        Cancellation::default(),
    )
    .unwrap();
    for host in ["rejected.test:443", "blocked.test:443", "alias.test:443"] {
        route(&mut rt, host, &denied.local_addr().unwrap().to_string());
    }
    route(
        &mut rt,
        "allowed.test:80",
        ok.url.trim_start_matches("http://"),
    );
    rt.denied_network_origins
        .push("http://blocked.test:443".into());
    // Learn the address from a previously approved connection. Refusing a
    // subsequent GET must protect it without repeating the lookup.
    let prior = Server::new(|_, _| Reply::json(json!("ok")));
    route(
        &mut rt,
        "refused.test:443",
        prior.url.trim_start_matches("http://"),
    );
    let approved = rt.execute(
        "run_command",
        json!({"argv":["curl","-fsS","http://refused.test:443/"]}),
    );
    assert_eq!(approved["status"], "passed", "{approved}");
    let get = rt.execute(
        "run_command",
        json!({"argv":["curl","https://refused.test/path"]}),
    );
    assert_eq!(get["status"], "denied");
    let script = r#"
set -e
for host in blocked.test refused.test rejected.test rejected.test alias.test 127.0.0.1 '[::1]' ; do
  if curl -fsS "https://$host/other" ; then exit 1; fi
done
curl -fsS http://allowed.test/
"#;
    let result = rt.execute(
        "run_command",
        json!({"argv":["sh","-c",script],"network_scope":"session"}),
    );
    assert_eq!(result["status"], "passed", "{result}");
    let events = result["network_requests"].as_array().unwrap();
    assert_eq!(
        events.iter().filter(|e| e["status"] == "denied").count(),
        1,
        "{result}"
    );
    assert_eq!(
        events.iter().filter(|e| e["status"] == "approved").count(),
        2,
        "{result}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["scope"]["host"] == "refused.test" && e["policy_refusal"] == true)
    );
    assert!(
        events
            .iter()
            .any(|e| e["scope"]["host"] == "alias.test" && e["policy_refusal"] == true)
    );
    assert!(denied.accept().is_err());
    assert_eq!(prior.requests.lock().unwrap().len(), 1);
    let lookups = rt.outbound.lookups.lock().unwrap().clone();
    assert_eq!(
        lookups,
        ["refused.test:443", "alias.test:443", "allowed.test:80"]
            .map(|s| Destination::parse(s, None).unwrap())
    );
    let refused = rt.execute(
        "run_command",
        json!({"argv":["curl","http://allowed.test/sensitive"]}),
    );
    assert_eq!(refused["status"], "denied");
    let retry = rt.execute(
        "run_command",
        json!({"argv":["curl","-fsS","http://allowed.test/different"]}),
    );
    assert_eq!(
        retry["network_requests"][0]["policy_refusal"], true,
        "{retry}"
    );
    assert_eq!(ok.requests.lock().unwrap().len(), 1);
    let fixed = rt.execute(
        "run_command",
        json!({"argv":["curl","https://rejected.test/a"]}),
    );
    assert_eq!(fixed["policy_refusal"], true);
}

#[test]
fn proxy_distinguishes_command_teardown_from_upstream_failure() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#"
import http.client,os,sys,urllib.parse
url=urllib.parse.urlsplit(os.environ['https_proxy'])
conn=http.client.HTTPConnection(url.hostname,url.port,timeout=4)
conn.set_tunnel('fixture.test',443)
conn.connect()
conn.sock.sendall(b'ok')
assert conn.sock.recv(1) == (b'!' if sys.argv[1]=='exit' else b'')
"#;
    for (case, status, network) in [
        ("exit", "passed", "stopped"),
        ("cancel", "canceled", "stopped"),
        ("reset", "passed", "failed"),
    ] {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let cancel = Cancellation::default();
        let mut rt = Runtime::new(dir.path(), Box::new(|_, _| true), cancel.clone()).unwrap();
        route(
            &mut rt,
            "fixture.test:443",
            &server.local_addr().unwrap().to_string(),
        );
        let peer = thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut buf = [0; 2];
            stream.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"ok");
            match case {
                "reset" => {
                    socket2::SockRef::from(&stream)
                        .set_linger(Some(Duration::ZERO))
                        .unwrap();
                    return None;
                }
                "cancel" => cancel.cancel(),
                _ => stream.write_all(b"!").unwrap(),
            }
            assert_eq!(stream.read(&mut buf).unwrap(), 0);
            // Keep the response side open through command cleanup.
            Some(stream)
        });
        let result = rt.execute(
            "run_command",
            json!({"argv":["/opt/homebrew/bin/python3","-c",script,case]}),
        );
        assert_eq!(result["status"], status, "{case} {result}");
        let event = &result["network_requests"][1];
        assert_eq!(event["status"], network, "{case} {result}");
        peer.join().unwrap();
        assert_eq!(event["scope"]["host"], "fixture.test");
        assert!(!was_refused(&result));
        if case == "reset" {
            assert_eq!(event["error"], "TCP tunnel interrupted");
        }
        assert_proxy_closed(&rt);
    }
}

#[test]
fn proxy_policy_blocks_default_npm_promptly_and_distinguishes_failures() {
    let dir = tempfile::tempdir().unwrap();
    let denied = TcpListener::bind("127.0.0.1:0").unwrap();
    denied.set_nonblocking(true).unwrap();
    let mut rt = Runtime::new(
        dir.path(),
        Box::new(|kind, _| {
            assert_ne!(kind, "network");
            true
        }),
        Cancellation::default(),
    )
    .unwrap();
    rt.timeout = Duration::from_secs(6);
    route(
        &mut rt,
        "registry.npmjs.org:443",
        &denied.local_addr().unwrap().to_string(),
    );
    rt.denied_network_origins
        .push("https://registry.npmjs.org".into());
    let result = rt.execute("run_command", json!({"argv":["npm","ping"]}));
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(
        result["network_requests"][0]["policy_refusal"], true,
        "{result}"
    );
    assert!(denied.accept().is_err());

    rt.approve = Box::new(|_, _| true);
    let unused = TcpListener::bind("127.0.0.1:0").unwrap();
    route(
        &mut rt,
        "down.test:80",
        &unused.local_addr().unwrap().to_string(),
    );
    drop(unused);
    let result = rt.execute(
        "run_command",
        json!({"argv":["curl","-fsS","http://down.test/"]}),
    );
    assert_eq!(
        result["network_requests"][1]["status"], "failed",
        "{result}"
    );
    assert!(!was_refused(&result));
    let missing = rt.execute(
        "run_command",
        json!({"argv":["curl","-fsS","http://missing.test/"]}),
    );
    assert_eq!(
        missing["network_requests"][1]["error"],
        "DNS resolution failed"
    );
    assert!(!was_refused(&missing));
}

#[test]
fn proxy_rejects_incompatible_and_protected_targets() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = Runtime::new(
        dir.path(),
        Box::new(|kind, _| {
            assert_ne!(kind, "network");
            true
        }),
        Cancellation::default(),
    )
    .unwrap();
    rt.ollama_port = 18002;
    for port in [11434, rt.ollama_port] {
        let result = rt.execute(
            "run_command",
            json!({
                "argv":["curl","-fsS",format!("http://service.test:{port}/")]
            }),
        );
        assert!(was_refused(&result), "{result}");
        assert!(
            result["network_requests"][0]["error"]
                .as_str()
                .unwrap()
                .contains("Ollama")
        );
    }
    for args in [
        json!({"argv":["touch","side-effect"],"tcp_relay":"user:relay-secret@service.test:80"}),
        json!({"argv":["touch","side-effect"],"http_get":true,"network_scope":"session"}),
        json!({"argv":["touch","side-effect"],"network_scope":"always"}),
        json!({"argv":["curl","https://service.test/"],"tcp_relay":"service.test:80"}),
    ] {
        let result = rt.execute("run_command", args.clone());
        assert_eq!(result["executed"], false, "{result}");
        assert!(!result.to_string().contains("relay-secret"));
        let error = result["error"].as_str().unwrap();
        for key in ["tcp_relay", "network_scope"] {
            assert_eq!(error.contains(key), args.get(key).is_some(), "{result}");
        }
        if args["http_get"] == true {
            assert!(error.contains("http_get") && error.contains("Omit network_scope"));
        }
    }
    let provider = crate::provider::Ollama::new(
        "fixture:local",
        crate::provider::DEFAULT_OLLAMA_URL,
        Duration::from_secs(1),
        16384,
    )
    .unwrap();
    let report = crate::agent::Agent::new(provider, rt).report("final_answer", None, "");
    assert!(!report.to_string().contains("relay-secret"));
    assert!(!dir.path().join("side-effect").exists());
}

#[test]
fn foreground_proxy_expired_confirmation_cannot_create_a_session_grant() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let mut rt = Runtime::new(dir.path(), Box::new(|_, _| false), Cancellation::default())
        .unwrap()
        .with_cancellable_approval(Box::new(|kind, _, cancel| {
            if kind == "network" {
                while !cancel.is_canceled() {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            true
        }));
    route(
        &mut rt,
        "late.test:80",
        fixture.url.trim_start_matches("http://"),
    );
    rt.timeout = Duration::from_secs(1);
    rt.local_dev = Some("session".parse().unwrap());
    let args = json!({"argv":["curl","-fsS","http://late.test/"],"network_scope":"session",
        "local_http":{"path":"/","expect":"ready"}});
    let result = rt.execute("run_command", args.clone());
    assert_eq!(result["status"], "limit_reached", "{result}");
    let events = result["network_requests"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{result}");
    assert_eq!(events[0]["status"], "stopped", "{result}");
    assert_eq!(
        events[0]["error"], "Command ended or timed out during destination approval",
        "{result}"
    );
    rt.cancellable_approval = None;
    rt.approve = Box::new(|kind, _| kind != "network");
    let next = rt.execute("run_command", args);
    assert_eq!(next["network_requests"][0]["status"], "denied", "{next}");
    assert!(fixture.requests.lock().unwrap().is_empty());
}

fn slow_review_runtime(root: &Path, reviewer: &Server, timeout: Duration) -> Runtime {
    let mut rt = review_runtime(root, reviewer, timeout);
    rt.local_dev = Some("session".parse().unwrap());
    rt.timeout = Duration::from_secs(1);
    rt.begin_task();
    rt
}

fn pending_command() -> Value {
    json!({"argv":["curl","-sS","-o","/dev/null","-w","%{http_code}","http://slow.test/"],
        "yield_time_ms":750})
}

fn reply_to_review(mut stream: &TcpStream, decision: &str) {
    let body = verdict(decision).body;
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

// Hold each response until both commands have yielded with a review in flight.
fn held_reviews() -> (Server, std::sync::mpsc::Receiver<TcpStream>) {
    let (send, pending) = std::sync::mpsc::channel();
    let reviewer = Server::script(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |stream, _, _| send.send(stream.try_clone().unwrap()).unwrap(),
    );
    (reviewer, pending)
}

async fn start_held_review(
    rt: &mut Runtime,
    pending: &std::sync::mpsc::Receiver<TcpStream>,
) -> (Value, TcpStream) {
    let result = rt
        .execute_with_history("run_command", pending_command(), &[])
        .await;
    assert_eq!(result["status"], "running", "{result}");
    let stream = pending.recv_timeout(Duration::from_secs(2)).unwrap();
    (json!({"process_id":result["process_id"]}), stream)
}

#[tokio::test]
async fn background_reviewer_limit_stops_another_command_before_it_can_write() {
    let dir = tempfile::tempdir().unwrap();
    let (reviewer, pending) = held_reviews();
    let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(10));
    let (_, mut review) = start_held_review(&mut rt, &pending).await;
    let limit = rt.task_history.as_ref().unwrap().review_limit.clone();
    let exhaust = async {
        // Hold the review until the second command is running, then allow
        // the delayed write only after the task has observed exhaustion.
        let deadline = Instant::now() + Duration::from_secs(3);
        while !dir.path().join("ready").exists() {
            assert!(Instant::now() < deadline, "second command did not start");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let body = json!({"error":"usage limit reached"}).to_string();
        write!(
            review,
            "HTTP/1.1 429 Limited\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), limit.cancel.wait())
            .await
            .unwrap();
        std::fs::write(dir.path().join("release"), "").unwrap();
    };
    let script = ": > ready; while [ ! -f release ]; do sleep 0.02; done; sleep 0.3; : > late";
    let command = rt.execute_with_history("run_command", json!({"argv":["sh","-c",script]}), &[]);
    let (result, ()) = tokio::join!(command, exhaust);
    assert!(!dir.path().join("late").exists(), "{result}");
    assert_eq!(result["executed"], true, "{result}");
    assert_eq!(result["status"], "limit_reached", "{result}");
    assert_eq!(result["limit"], rt.review_limit().unwrap());
    rt.end_task();
    assert!(!rt.cancel.is_canceled());
}

fn exhaust_review(mut review: &TcpStream, cancel: &Cancellation) {
    let body = json!({"error":"usage limit reached"}).to_string();
    write!(
        review,
        "HTTP/1.1 429 Limited\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !cancel.is_canceled() {
        assert!(Instant::now() < deadline, "task did not observe exhaustion");
        thread::sleep(Duration::from_millis(5));
    }
}

#[tokio::test]
async fn background_reviewer_limit_stops_foreground_http() {
    for operation in ["download", "get", "search"] {
        let dir = tempfile::tempdir().unwrap();
        let (reviewer, pending) = held_reviews();
        let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(10));
        let (_, review) = start_held_review(&mut rt, &pending).await;
        rt.timeout = Duration::from_secs(5);
        rt.download = toml::from_str("min_free_disk_gb = 0").unwrap();
        let cancel = rt.task_cancellation(&rt.cancel);
        // Allow the foreground request, but withhold its response until the
        // pending command's reviewer has exhausted the task.
        let approval = thread::spawn(move || {
            let stream = pending.recv_timeout(Duration::from_secs(3)).unwrap();
            reply_to_review(&stream, "allow");
        });
        let server = Server::new(move |_, _| {
            exhaust_review(&review, &cancel);
            Reply::json(json!({"results":[]}))
        });
        let (name, args) = match operation {
            "download" => (
                "run_command",
                json!({"argv":["curl","-o","asset",server.url]}),
            ),
            "get" => ("run_command", json!({"argv":["curl",server.url]})),
            _ => {
                rt.set_exa_api_keys(Some("exa-secret".into()), None);
                rt.set_brave_api_key(Some("brave-secret".into()));
                rt.exa_fixture_endpoint = Some(format!("{}/search", server.url));
                rt.brave_fixture_endpoint = Some(format!("{}/fallback", server.url));
                ("web_search", json!({"query":"fixture"}))
            }
        };
        let result = rt.execute_with_history(name, args, &[]).await;
        approval.join().unwrap();
        assert_eq!(result["executed"], true, "{result}");
        assert_eq!(result["status"], "limit_reached", "{operation} {result}");
        assert_eq!(result["limit"], rt.review_limit().unwrap());
        assert_eq!(reviewer.requests.lock().unwrap().len(), 2);
        if operation == "download" {
            assert_eq!(result["download_published"], false);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
            assert!(rt.modified.is_empty());
        }
        rt.end_task();
        assert!(!rt.cancel.is_canceled());
    }
}

#[tokio::test]
async fn background_reviewer_limit_interrupts_patch_publication() {
    for boundary in ["before_exchange", "before_publish"] {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        std::fs::write(&original, "old").unwrap();
        let (reviewer, pending) = held_reviews();
        let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(10));
        let (_, review) = start_held_review(&mut rt, &pending).await;
        let cancel = rt.task_cancellation(&rt.cancel);
        rt.hook = Some(Box::new(move |step| {
            if step == boundary {
                exhaust_review(&review, &cancel);
            }
        }));
        let args = json!({"version":2,"changes":[
            {"op":"add","path":"first","content":"one"},
            {"op":"replace","path":"original","content":"new"},
            {"op":"add","path":"later","content":"never"}
        ]});
        let result = rt.execute_with_history("apply_patch", args, &[]).await;
        let partial = boundary == "before_exchange";
        assert_eq!(
            result["status"],
            if partial { "partial" } else { "limit_reached" },
            "{result}"
        );
        assert_eq!(result["reason"], "limit_reached");
        assert_eq!(result["executed"], partial);
        let changes = &result["changes"];
        if partial {
            assert_eq!(changes[0]["status"], "ok");
            assert_eq!(
                changes[0]["committed_substeps"],
                json!(["destination_published"])
            );
            assert_eq!(std::fs::read(dir.path().join("first")).unwrap(), b"one");
        }
        let stopped = &changes[usize::from(partial)];
        assert_eq!(stopped["status"], "limit_reached");
        assert_eq!(stopped["executed"], false);
        assert_eq!(stopped["committed_substeps"], json!([]));
        assert_eq!(changes[2]["status"], "not_run");
        assert_eq!(std::fs::read(&original).unwrap(), b"old");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1 + usize::from(partial)
        );
        assert_eq!(rt.modified.contains("first"), partial);
        assert!(!rt.modified.contains("original"));
        rt.end_task();
        assert!(!rt.cancel.is_canceled());
    }
}

#[tokio::test]
async fn concurrent_reviewer_limit_interrupts_confirmation_without_input() {
    let dir = tempfile::tempdir().unwrap();
    let (reviewer, pending) = held_reviews();
    let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(10));
    let (_, first) = start_held_review(&mut rt, &pending).await;
    let (wait, second) = start_held_review(&mut rt, &pending).await;
    rt = rt.with_cancellable_approval(Box::new(move |kind, _, cancel| {
        assert_eq!(kind, "network");
        // Exhaust the other review only once this prompt is waiting for input.
        exhaust_review(&first, cancel);
        false
    }));
    reply_to_review(&second, "ask_user");
    let result = rt.execute_with_history("wait_command", wait, &[]).await;
    assert_eq!(result["status"], "limit_reached", "{result}");
    assert_eq!(result["network_requests"][0]["status"], "limit_reached");
    assert!(rt.human_decisions.is_empty());
    assert!(
        !rt.outbound
            .denied(&Fetch::parse("http://slow.test/").unwrap())
    );
    assert!(!rt.cancel.is_canceled());
}

#[tokio::test]
async fn queued_confirmation_observes_concurrent_session_denial() {
    let dir = tempfile::tempdir().unwrap();
    let (reviewer, pending) = held_reviews();
    let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(10));
    let (first_wait, first) = start_held_review(&mut rt, &pending).await;
    let (second_wait, second) = start_held_review(&mut rt, &pending).await;
    reply_to_review(&second, "ask_user");
    reply_to_review(&first, "deny");
    let denied = rt
        .execute_with_history("wait_command", first_wait, &[])
        .await;
    assert_eq!(denied["output"], "403", "{denied}");
    assert_eq!(denied["network_requests"][0]["status"], "denied");

    // The default approval callback panics on any unexpected prompt.
    let blocked = rt
        .execute_with_history("wait_command", second_wait, &[])
        .await;
    assert_eq!(blocked["output"], "403", "{blocked}");
    assert_eq!(
        blocked["network_requests"][0]["policy_refusal"], true,
        "{blocked}"
    );
    assert!(rt.human_decisions.is_empty());
    assert_eq!(reviewer.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn stopping_one_command_preserves_another_pending_keep_alive_review() {
    let dir = tempfile::tempdir().unwrap();
    let (send, pending) = std::sync::mpsc::channel();
    let mut first = true;
    let reviewer = Server::script(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |stream, _, _| {
            let mut stream = stream.try_clone().unwrap();
            if first {
                first = false;
                reply_to_review(&stream, "deny");
                // Accept the second request on either the idle socket or a new one.
                let send = send.clone();
                thread::spawn(move || {
                    if http_fixture::read_request(&mut stream).is_some() {
                        let _ = send.send(stream);
                    }
                });
            } else {
                let _ = send.send(stream);
            }
        },
    );
    let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(5));
    let first = rt
        .execute_with_history(
            "run_command",
            json!({"argv":["sh","-c","curl -sS http://first.test/; sleep 30"],"yield_time_ms":750}),
            &[],
        )
        .await;
    assert_eq!(first["status"], "running", "{first}");
    assert_eq!(first["network_requests"][0]["status"], "denied", "{first}");
    let second = rt
        .execute_with_history("run_command", pending_command(), &[])
        .await;
    assert_eq!(second["status"], "running", "{second}");
    let stream = pending.recv_timeout(Duration::from_secs(2)).unwrap();
    let stopped = rt
        .execute_with_history(
            "stop_command",
            json!({"process_id":first["process_id"]}),
            &[],
        )
        .await;
    assert_eq!(stopped["status"], "stopped", "{stopped}");
    reply_to_review(&stream, "deny");
    let result = rt
        .execute_with_history(
            "wait_command",
            json!({"process_id":second["process_id"]}),
            &[],
        )
        .await;
    assert_eq!(result["output"], "403", "{result}");
    assert_eq!(
        result["network_requests"][0]["status"], "denied",
        "{result}"
    );
    assert!(pending.try_recv().is_err(), "review retried");
}

#[tokio::test]
async fn slow_destination_review_outlives_bounded_waits_and_releases_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let (release, gate) = std::sync::mpsc::channel();
    let reviewer = Server::new(move |_, _| {
        let _ = gate.recv_timeout(Duration::from_secs(12));
        verdict("allow")
    });
    let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(15));
    route(
        &mut rt,
        "slow.test:80",
        fixture.url.trim_start_matches("http://"),
    );

    let start = Instant::now();
    let first = rt
        .execute_with_history("run_command", pending_command(), &[])
        .await;
    assert_eq!(first["status"], "running", "{first}");
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
    let args = json!({"process_id":first["process_id"],"yield_time_ms":5000});
    let start = Instant::now();
    let pending = rt
        .execute_with_history("wait_command", args.clone(), &[])
        .await;
    assert_eq!(pending["status"], "running", "{pending}");
    assert_eq!(pending["pid"], first["pid"]);
    assert!((Duration::from_secs(5)..Duration::from_secs(8)).contains(&start.elapsed()));
    assert!(fixture.requests.lock().unwrap().is_empty());
    assert!(rt.outbound.lookups.lock().unwrap().is_empty());

    release.send(()).unwrap();
    // The connection must proceed without another wait driving the review.
    let deadline = Instant::now() + Duration::from_secs(3);
    while fixture.requests.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "approval stalled between waits");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let last = rt.execute_with_history("wait_command", args, &[]).await;
    assert_eq!(last["status"], "passed", "{last}");
    assert_eq!(last["output"], "200");
    assert_eq!(last["network_requests"][0]["status"], "approved");
    assert_eq!(
        last["network_requests"][0]["automatic_review"]["decision"],
        "allow"
    );
    assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
    assert_proxy_closed(&rt);
}

#[tokio::test]
async fn slow_destination_denial_failure_and_model_timeout_refuse_only_the_connection() {
    for (case, status, code) in [
        ("deny", "denied", "403"),
        ("ask_user", "denied", "403"),
        ("invalid", "failed", "503"),
        ("timeout", "failed", "503"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let reviewer = Server::new(move |_, _| Reply {
            delay: Duration::from_millis(if case == "timeout" { 2000 } else { 1200 }),
            ..verdict(if case == "timeout" { "allow" } else { case })
        });
        let timeout = if case == "timeout" {
            Duration::from_millis(1600)
        } else {
            Duration::from_secs(5)
        };
        let mut rt = slow_review_runtime(dir.path(), &reviewer, timeout);
        if case == "ask_user" {
            rt.approve = Box::new(|kind, preview| {
                assert_eq!(kind, "network");
                assert!(preview.contains("Automatic review needs confirmation: fixture"));
                false
            });
        }
        route(&mut rt, "slow.test:80", "127.0.0.1:1");
        let first = rt
            .execute_with_history("run_command", pending_command(), &[])
            .await;
        assert_eq!(first["status"], "running", "{first}");
        let result = rt
            .execute_with_history(
                "wait_command",
                json!({"process_id":first["process_id"]}),
                &[],
            )
            .await;
        assert_eq!(result["status"], "passed", "{result}");
        assert_eq!(result["output"], code, "{result}");
        let event = &result["network_requests"][0];
        assert_eq!(event["status"], status, "{result}");
        if case != "timeout" && case != "invalid" {
            assert_eq!(event["automatic_review"]["decision"], case);
        }
        if case == "timeout" {
            assert!(
                event["error"].as_str().unwrap().contains("--model-timeout"),
                "{result}"
            );
        }
        assert!(rt.outbound.lookups.lock().unwrap().is_empty());
        assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn pending_destination_review_closes_with_task_interrupt_or_session() {
    use std::io::Read;

    for stop in ["task", "interrupt", "shutdown"] {
        let dir = tempfile::tempdir().unwrap();
        let (closed, observed) = std::sync::mpsc::channel();
        let reviewer = Server::script(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            move |stream, _, _| {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let result = stream.read(&mut [0]);
                let _ = closed.send(result);
            },
        );
        let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(30));
        route(&mut rt, "slow.test:80", "127.0.0.1:1");
        let first = rt
            .execute_with_history("run_command", pending_command(), &[])
            .await;
        assert_eq!(first["status"], "running", "{first}");
        assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
        let listener = rt.outbound.listener.clone().unwrap();
        match stop {
            "task" => {
                rt.end_task();
                let result = &rt.events.last().unwrap()["result"];
                assert_eq!(result["status"], "stopped", "{result}");
                assert_eq!(result["network_requests"][0]["status"], "stopped");
            }
            "interrupt" => rt.cancel.cancel(),
            _ => drop(rt),
        }
        assert_eq!(
            observed
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap(),
            0
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while listener.upgrade().is_some() {
            assert!(Instant::now() < deadline, "proxy survived {stop}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[tokio::test]
async fn reviewer_limit_between_waits_closes_the_pending_model_request() {
    let dir = tempfile::tempdir().unwrap();
    let (release, gate) = std::sync::mpsc::channel();
    let reviewer = Server::new(move |_, _| {
        let _ = gate.recv_timeout(Duration::from_secs(5));
        Reply::json(json!({"error":"usage limit reached"}))
    });
    let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(10));
    route(&mut rt, "slow.test:80", "127.0.0.1:1");
    let mut first = true;
    let (closed, observed) = tokio::sync::oneshot::channel();
    let mut closed = Some(closed);
    let model = Server::script(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |stream, _, _| {
            if first {
                first = false;
                let body = json!({"done":true,"message":{"role":"assistant","content":"",
                    "tool_calls":[{"function":{"name":"run_command","arguments":pending_command()}}]}})
                    .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                return;
            }
            release.send(()).unwrap();
            closed.take().unwrap().send(stream.read(&mut [0])).unwrap();
        },
    );
    let provider =
        crate::provider::Ollama::new("worker", &model.url, Duration::from_secs(5), 16384).unwrap();
    let mut agent = crate::agent::Agent::new(provider, rt);
    let report = agent.run("Check the response").await;
    assert_eq!(report["status"], "limit_reached", "{report}");
    let closed = tokio::time::timeout(Duration::from_secs(3), observed)
        .await
        .unwrap();
    assert_eq!(closed.unwrap().unwrap(), 0);
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("reviewer allowance")
    );
    assert!(!agent.cancellation().is_canceled());
    assert_eq!(report["checks"][0]["result"]["status"], "running");
    let result = &report["checks"][1]["result"];
    assert_eq!(result["status"], "limit_reached", "{result}");
    assert_eq!(result["network_requests"][0]["status"], "limit_reached");
    assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn reviewer_limit_stops_concurrent_review_before_it_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let (started, pending) = tokio::sync::oneshot::channel();
    let mut started = Some(started);
    let reviewer = Server::script(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |stream, _, _| {
            if let Some(started) = started.take() {
                started.send(stream.try_clone().unwrap()).unwrap();
                return;
            }
            let body = json!({"error":"usage limit reached"}).to_string();
            write!(
                stream,
                "HTTP/1.1 429 Limited\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        },
    );
    let rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(5));
    let concurrent = rt.review_action(json!({}), &[], &rt.cancel);
    let exhaust = async {
        let mut first = pending.await.unwrap();
        let (outcome, _) = rt.review_action(json!({}), &[], &rt.cancel).await;
        // Only release the retryable failure once the other review has exhausted the task.
        let _ = write!(
            first,
            "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n"
        );
        assert!(matches!(outcome, ReviewOutcome::Limit(_)));
    };
    let ((outcome, _), ()) = tokio::join!(concurrent, exhaust);
    assert!(matches!(outcome, ReviewOutcome::Limit(_)));
    assert_eq!(reviewer.requests.lock().unwrap().len(), 2);
    assert!(!rt.cancel.is_canceled());
}

#[tokio::test]
async fn destination_allowance_exhaustion_stops_the_command_without_denial() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let first = std::cell::Cell::new(true);
    let reviewer = Server::new(move |_, body| {
        let evidence: Value =
            serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
        let scope =
            &evidence["prepared_action"]["effective_policy"]["additional_network_permission"];
        if scope["host"] == "quota.test" && first.replace(false) {
            Reply {
                status: 429,
                ..Reply::json(json!({"error":"usage limit reached"}))
            }
        } else {
            verdict("allow")
        }
    });
    let (mut rt, reviewer) = auto_runtime(dir.path(), reviewer);
    rt.local_dev = Some("session".parse().unwrap());
    route(
        &mut rt,
        "quota.test:80",
        fixture.url.trim_start_matches("http://"),
    );
    rt.begin_task();
    let args = json!({"argv":["curl","-fsS","http://quota.test/"],"network_scope":"session"});
    let result = rt
        .execute_with_history("run_command", args.clone(), &[])
        .await;
    assert_eq!(result["status"], "limit_reached", "{result}");
    assert_eq!(result["network_requests"][0]["status"], "limit_reached");
    assert!(!was_refused(&result));
    assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
    assert!(fixture.requests.lock().unwrap().is_empty());

    rt.begin_task();
    let next = rt.execute_with_history("run_command", args, &[]).await;
    assert_eq!(next["network_requests"][0]["status"], "approved", "{next}");
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn local_dev_rechecks_a_rate_limited_destination_but_remembers_a_denial() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let limited = Arc::new(AtomicBool::new(true));
    let limit = limited.clone();
    let reviewer = Server::new(move |_, body| {
        let evidence: Value =
            serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(evidence["recorded_human_decisions"], json!([]));
        let scope =
            &evidence["prepared_action"]["effective_policy"]["additional_network_permission"];
        match scope["host"].as_str() {
            Some("retry.test") if limit.load(Ordering::SeqCst) => {
                let mut reply = Reply::json(json!({"error":"rate limited"}));
                reply.status = 429;
                reply
            }
            Some("deny.test") => verdict("deny"),
            _ => verdict("allow"),
        }
    });
    let (mut rt, reviewer) = auto_runtime(dir.path(), reviewer);
    rt.local_dev = Some("session".parse().unwrap());
    route(
        &mut rt,
        "retry.test:80",
        fixture.url.trim_start_matches("http://"),
    );
    let args = |host| json!({"argv":["curl","-sS","-o","/dev/null","-w","%{http_code}",format!("http://{host}/")],"network_scope":"session"});

    rt.begin_task();
    let failed = rt
        .execute_with_history("run_command", args("retry.test"), &[])
        .await;
    assert_eq!(failed["output"], "503", "{failed}");
    assert!(!was_refused(&failed));
    let events = failed["network_requests"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event["status"], "failed");
    assert_eq!(event["executed"], false);
    assert!(event["automatic_review"].get("decision").is_none());
    let message = event["error"].as_str().unwrap();
    assert!(message.contains("Automatic approval review failed") && message.contains("HTTP 429"));
    assert!(rt.outbound.lookups.lock().unwrap().is_empty());
    assert_eq!(reviewer.requests.lock().unwrap().len(), 3); // Three destination attempts.

    limited.store(false, Ordering::SeqCst);
    rt.begin_task();
    let recovered = rt
        .execute_with_history("run_command", args("retry.test"), &[])
        .await;
    assert_eq!(recovered["output"], "200", "{recovered}");
    assert_eq!(recovered["network_requests"][0]["status"], "approved");
    assert_eq!(reviewer.requests.lock().unwrap().len(), 4);
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);

    let denied = rt
        .execute_with_history("run_command", args("deny.test"), &[])
        .await;
    assert_eq!(
        denied["network_requests"][0]["status"], "denied",
        "{denied}"
    );
    assert_eq!(
        denied["network_requests"][0]["automatic_review"]["decision"],
        "deny"
    );
    rt.begin_task();
    let blocked = rt
        .execute_with_history("run_command", args("deny.test"), &[])
        .await;
    assert!(was_refused(&blocked), "{blocked}");
    assert_eq!(blocked["output"], "403");
    assert_eq!(reviewer.requests.lock().unwrap().len(), 5); // No repeat review after denial.
    assert_eq!(rt.outbound.lookups.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn session_local_dev_skips_routine_and_server_reviews_but_reviews_rm() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("index.html");
    std::fs::write(&file, "Orbit").unwrap();
    let (mut rt, reviewer) = auto_runtime(dir.path(), Server::new(|_, _| verdict("deny")));
    rt.local_dev = Some("session".parse().unwrap());
    rt.begin_task();

    let listing = rt
        .execute_with_history("run_command", json!({"argv":["ls","-la"]}), &[])
        .await;
    assert_eq!(listing["status"], "passed", "{listing}");
    assert_eq!(listing["local_dev"]["rule"]["mode"], "test");
    assert!(listing.get("automatic_review").is_none());

    let server = rt
        .execute_with_history(
            "run_command",
            json!({
                "argv":["/opt/homebrew/bin/python3","-m","http.server","0","--bind","127.0.0.1"],
                "local_http":{"path":"/","expect":"Orbit"}
            }),
            &[],
        )
        .await;
    assert_eq!(server["status"], "passed", "{server}");
    assert_eq!(server["http_status"], 200);
    assert_eq!(server["server_stopped"], true);
    assert!(server.get("automatic_review").is_none());
    assert!(reviewer.requests.lock().unwrap().is_empty());

    let removal = rt
        .execute_with_history("run_command", json!({"argv":["rm","index.html"]}), &[])
        .await;
    assert_eq!(removal["automatic_review"]["decision"], "deny", "{removal}");
    assert_eq!(removal["executed"], false);
    assert!(file.exists());
    let requests = reviewer.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let review: Value = serde_json::from_str(
        requests[0]["body"]["messages"][1]["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let action = &review["prepared_action"];
    assert_eq!(
        action["validated_arguments"]["argv"],
        json!(["rm", "index.html"])
    );
    assert_eq!(
        action["effective_policy"]["additional_network_permission"],
        listing["local_dev"]
    );
}

#[tokio::test]
async fn local_dev_auto_reviews_https_during_npm_start_probe() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_registry, addr) = tls_registry(root);
    let argv = json!(["npm", "start"]);
    let rule = json!({"mode":"serve","path":"/","expect":"Orbit"});
    std::fs::write(
        root.join("package.json"),
        r#"{"scripts":{"start":"node app.mjs"}}"#,
    )
    .unwrap();
    let app = r#"
import http from 'node:http';
import https from 'node:https';
import tls from 'node:tls';
import fs from 'node:fs';
import assert from 'node:assert/strict';
// Trust the fixture CA only in this process. Keep hostname verification enabled.
tls.setDefaultCACertificates([fs.readFileSync('ca.pem', 'utf8')]);
http.createServer(async (_, res) => {
    const url = 'https://registry.test/-/ping';
    const response = await fetch(url);
    assert.deepEqual(await response.json(), {});
    await assert.rejects(fetch('https://wrong.test/-/ping'),
        error => error.cause.code === 'ERR_TLS_CERT_ALTNAME_INVALID');
    https.get(url, reply => {
        assert.equal(reply.socket.authorized, true);
        assert.equal(reply.statusCode, 200);
        // Finish the tunnel before the local response triggers job cleanup.
        reply.socket.once('close', () => res.end('Orbit'));
        reply.resume();
    });
}).listen(0, '127.0.0.1');
"#;
    std::fs::write(root.join("app.mjs"), app).unwrap();
    let (mut rt, reviewer) = auto_approving_runtime(root);
    rt.local_dev = Some("session".parse().unwrap());
    rt.begin_task();
    rt.timeout = Duration::from_secs(8);
    for host in ["registry.test:443", "wrong.test:443"] {
        route(&mut rt, host, &addr);
    }
    let result = rt
        .execute_with_history(
            "run_command",
            json!({"argv":argv,"local_http":{"path":"/","expect":"Orbit"}}),
            &[],
        )
        .await;
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(result["http_status"], 200);
    assert_eq!(result["body_matched"], true);
    assert_eq!(result["server_stopped"], true);
    assert_eq!(result["local_dev"]["rule"], rule);
    let endpoint = reqwest::Url::parse(result["http_endpoint"].as_str().unwrap()).unwrap();
    assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
    let port = endpoint.port_or_known_default().unwrap();
    assert_ne!(port, 0);
    let events = result["network_requests"].as_array().unwrap();
    assert_eq!(events.len(), 2, "{result}");
    for (event, host) in events.iter().zip(["registry.test", "wrong.test"]) {
        assert_eq!(event["scope"]["host"], host);
        assert_eq!(event["status"], "approved");
        assert_eq!(event["automatic_review"]["decision"], "allow");
        assert_eq!(event["scope"]["duration"], "this command and children only");
    }
    let requests = reviewer.requests.lock().unwrap();
    assert!(result.get("automatic_review").is_none());
    assert_eq!(requests.len(), 2);
    let scope = &result["local_dev"];
    assert!(
        scope["client"]
            .as_str()
            .unwrap()
            .contains("existing local services")
    );
    let review: Value = serde_json::from_str(
        requests[0]["body"]["messages"][1]["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        &review["prepared_action"]["prepared"]["parent"]["requested_network"],
        scope
    );
    assert_eq!(std::fs::read_to_string(root.join("app.mjs")).unwrap(), app);
    http_fixture::assert_port_reusable(port);
    assert_proxy_closed(&rt);
}

#[test]
fn local_dev_npm_test_keeps_loopback_direct_and_scopes_proxy_and_relay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let port = http_fixture::local_dev_port();
    let argv = json!(["npm", "test"]);
    let rule = json!({"argv":argv,"mode":"test","port":port});
    std::fs::write(
        root.join("package.json"),
        r#"{"scripts":{"test":"node test.mjs"}}"#,
    )
    .unwrap();
    let test = r#"
import http from 'node:http';
import assert from 'node:assert/strict';
import {once} from 'node:events';
async function get(url) {
    const [reply] = await once(http.get(url), 'response');
    assert.equal(reply.statusCode, 200);
    let body = '';
    for await (const part of reply) body += part;
    return JSON.parse(body);
}
const server = http.createServer(async (_, res) => {
    const data = await get('http://packages.test/widget');
    res.end(JSON.stringify(data));
}).listen(@PORT@, '127.0.0.1');
await once(server, 'listening');
const local = await fetch('http://127.0.0.1:@PORT@/');
assert.equal(await local.json(), 'widget');
server.close();
const v6 = http.createServer((_, res) => res.end('true')).listen(@PORT@, '::1');
await once(v6, 'listening');
assert.equal(await get('http://[::1]:@PORT@/'), true);
assert.equal(await (await fetch('http://[::1]:@PORT@/')).json(), true);
v6.close();
if (process.env.COGNIX_TCP_PORT) {
    assert.equal(await get('http://127.0.0.1:' + process.env.COGNIX_TCP_PORT + '/relay'), 'relay');
}
"#
    .replace("@PORT@", &port.to_string());
    std::fs::write(root.join("test.mjs"), test).unwrap();
    let fixture = Server::new(|path, _| Reply::json(json!(path.trim_start_matches('/'))));
    let mut rt = Runtime::new(root, Box::new(|_, _| true), Cancellation::default()).unwrap();
    rt.local_dev = Some(rule.to_string().parse().unwrap());
    rt.timeout = Duration::from_secs(8);
    for dest in ["packages.test:80", "raw.test:9000"] {
        route(&mut rt, dest, fixture.url.trim_start_matches("http://"));
    }
    let first = rt.execute("run_command", json!({"argv":argv}));
    assert_eq!(first["status"], "passed", "{first}");
    assert_eq!(first["network_requests"].as_array().unwrap().len(), 1);
    assert_eq!(
        first["network_requests"][0]["scope"]["host"],
        "packages.test"
    );
    for (scope, status) in [("session", "approved"), ("command", "reused")] {
        let result = rt.execute(
            "run_command",
            json!({"argv":argv,"tcp_relay":"raw.test:9000","network_scope":scope}),
        );
        assert_eq!(result["exit_code"], 0, "{result}");
        assert_eq!(result["local_dev"]["rule"], rule);
        let events = result["network_requests"].as_array().unwrap();
        assert_eq!(events.len(), 2, "{result}");
        for (event, transport) in events.iter().zip(["proxy", "tcp_relay"]) {
            assert_eq!(event["status"], status);
            assert_eq!(event["scope"]["transport"], transport);
            assert!(
                event["scope"]["duration"]
                    .as_str()
                    .unwrap()
                    .contains("session")
            );
        }
        rt.approve = Box::new(|kind, _| {
            assert_eq!(kind, "command");
            true
        });
        assert_proxy_closed(&rt);
        http_fixture::assert_port_reusable(port);
    }
    assert_eq!(fixture.requests.lock().unwrap().len(), 5);
}

#[test]
fn local_dev_pending_review_allows_startup_and_probe_then_denies_or_cancels() {
    for interrupt in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let port = http_fixture::local_dev_port();
        let argv = json!(["node", "app.mjs"]);
        let rule = json!({"argv":argv,"mode":"serve","port":port,"path":"/","expect":"fallback"});
        let app = r#"
import http from 'node:http';
import fs from 'node:fs';
import {setTimeout} from 'node:timers/promises';
async function refused(url) {
    const status = await fetch(url).then(r => r.status, () => 0);
    return status === 403 || status === 0;
}
const pending = refused('http://pending.test/');
while (!fs.existsSync('reviewing')) await setTimeout(5);
http.createServer(async (_, res) => {
    fs.appendFileSync('probed', 'once');
    const fallback = await pending && await refused('http://blocked.test/')
        && await refused('http://protected.test:11434/');
    res.end(fallback ? 'fallback' : 'unexpected');
}).listen(@PORT@, '127.0.0.1');
"#
        .replace("@PORT@", &port.to_string());
        std::fs::write(root.join("app.mjs"), app).unwrap();
        let cancel = Cancellation::default();
        let signal = cancel.clone();
        let mut rt = Runtime::new(
            dir.path(),
            Box::new(move |kind, preview| {
                if kind == "command" {
                    return true;
                }
                assert!(
                    preview.starts_with("Public TCP to pending.test:80"),
                    "{preview}"
                );
                std::fs::write(root.join("reviewing"), "").unwrap();
                let deadline = Instant::now() + Duration::from_secs(4);
                while std::fs::read_to_string(root.join("probed")).unwrap_or_default() != "once" {
                    assert!(Instant::now() < deadline, "probe blocked by pending review");
                    thread::sleep(Duration::from_millis(5));
                }
                if interrupt {
                    signal.cancel();
                }
                false
            }),
            cancel,
        )
        .unwrap();
        rt.begin_task();
        rt.timeout = Duration::from_secs(8);
        rt.denied_network_origins.push("http://blocked.test".into());
        rt.local_dev = Some(rule.to_string().parse().unwrap());
        route(&mut rt, "pending.test:80", "127.0.0.1:1");
        let result = rt.execute(
            "run_command",
            json!({"argv":argv,"network_scope":"command"}),
        );
        assert_eq!(
            result["network_requests"][0]["status"],
            if interrupt { "stopped" } else { "denied" },
            "{result}"
        );
        assert_eq!(result["server_stopped"], true);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("probed")).unwrap(),
            "once"
        );
        assert!(rt.outbound.lookups.lock().unwrap().is_empty());
        if interrupt {
            assert_eq!(result["status"], "canceled", "{result}");
        } else {
            assert_eq!(result["status"], "passed", "{result}");
            assert_eq!(result["http_status"], 200);
            assert_eq!(result["body_matched"], true);
            for (index, host) in [(1, "blocked.test"), (2, "protected.test")] {
                let event = &result["network_requests"][index];
                assert_eq!(event["scope"]["host"], host, "{result}");
                assert_eq!(event["policy_refusal"], true);
            }
        }
        http_fixture::assert_port_reusable(port);
        assert_proxy_closed(&rt);
    }
}

#[tokio::test]
async fn command_grant_and_local_dev_survive_yield_until_exit() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let reviewer = Server::new(|_, _| verdict("allow"));
    let (mut rt, reviewer) = auto_runtime(dir.path(), reviewer);
    rt.local_dev = Some("session".parse().unwrap());
    rt.begin_task();
    for dest in ["one.test:80", "two.test:80"] {
        route(&mut rt, dest, fixture.url.trim_start_matches("http://"));
    }
    let script = r#"
        curl -fsS http://one.test/first
        printf '%s' "$HOME" > scratch
        while [ ! -e release ]; do sleep 0.02; done
        test "$HOME" = "$(cat scratch)"
        curl -fsS http://one.test/second
        curl -fsS http://two.test/third
    "#;
    let args = json!({"argv":["sh","-ec",script],"yield_time_ms":1000});
    let first = rt.execute_with_history("run_command", args, &[]).await;
    assert_eq!(first["status"], "running", "{first}");
    assert_eq!(first["output"], r#""ok""#);
    assert_eq!(first["network_requests"][0]["status"], "approved");
    assert_eq!(first["local_dev"]["transport"], "direct");
    assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
    let scratch = std::fs::read_to_string(dir.path().join("scratch")).unwrap();
    assert!(Path::new(&scratch).exists());
    std::fs::write(dir.path().join("release"), "").unwrap();
    let last = rt
        .execute_with_history(
            "wait_command",
            json!({"process_id":first["process_id"]}),
            &[],
        )
        .await;
    assert_eq!(last["status"], "passed", "{last}");
    assert_eq!(last["output"], r#""ok""ok""#);
    assert_eq!(last["network_requests"][0]["scope"]["host"], "two.test");
    assert_eq!(last["local_dev"], first["local_dev"]);
    assert_eq!(reviewer.requests.lock().unwrap().len(), 2);
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
    assert!(!Path::new(&scratch).exists());
    assert_proxy_closed(&rt);
}

#[tokio::test]
async fn proxy_refusal_between_waits_allows_an_independent_destination_review() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Server::new(|_, _| Reply::json(json!("ok")));
    let (mut rt, reviewer) = auto_runtime(dir.path(), Server::new(|_, _| verdict("allow")));
    route(
        &mut rt,
        "later.test:80",
        fixture.url.trim_start_matches("http://"),
    );
    rt.begin_task();
    let first = "while [ ! -e go ]; do sleep 0.02; done; curl -fsS http://protected.test:11434/ || touch proceed";
    let started = rt
        .execute_with_history(
            "run_command",
            json!({"argv":["sh","-c",first],"yield_time_ms":250}),
            &[],
        )
        .await;
    assert_eq!(started["status"], "running", "{started}");

    // The second command requests its own destination after the first
    // command has handled the refusal, before we collect its report.
    let second =
        "touch go; while [ ! -e proceed ]; do sleep 0.02; done; exec curl -fsS http://later.test/";
    let args = json!({"argv":["sh","-c",second],"network_scope":"session"});
    let result = rt.execute_with_history("run_command", args, &[]).await;
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(result["network_requests"][0]["status"], "approved");
    assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);

    let collected = rt
        .execute_with_history(
            "wait_command",
            json!({"process_id":started["process_id"]}),
            &[],
        )
        .await;
    assert_eq!(collected["status"], "passed", "{collected}");
    let refusal = &collected["network_requests"][0];
    assert_eq!(refusal["policy_refusal"], true, "{collected}");
    assert_eq!(refusal["scope"]["port"], 11434);
}

#[tokio::test]
async fn destination_denied_during_duplicate_launch_review_prevents_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let status = dir.path().join("status");
    let mut destination = None;
    let mut request = 0;
    let reviewer = Server::script(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |stream, _, _| {
            request += 1;
            match request {
                1 => reply_to_review(stream, "allow"),
                2 => destination = Some(stream.try_clone().unwrap()),
                3 => {
                    // The duplicate has passed preparation. Wait for the original
                    // command to observe the refusal before approving its duplicate.
                    reply_to_review(&destination.take().unwrap(), "deny");
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while std::fs::read_to_string(&status).unwrap_or_default() != "403" {
                        assert!(
                            Instant::now() < deadline,
                            "original command did not see denial"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    reply_to_review(stream, "allow");
                }
                _ => panic!("unexpected review"),
            }
        },
    );
    let mut rt = slow_review_runtime(dir.path(), &reviewer, Duration::from_secs(8));
    let argv = json!([
        "sh",
        "-c",
        "echo launched >> runs; curl -sS -o /dev/null -w '%{http_code}' http://slow.test/ > status"
    ]);
    let rule = json!({"argv":argv,"mode":"test","port":http_fixture::local_dev_port()});
    rt.local_dev = Some(rule.to_string().parse().unwrap());
    let args = json!({"argv":argv,"yield_time_ms":750});
    let first = rt
        .execute_with_history("run_command", args.clone(), &[])
        .await;
    assert_eq!(first["status"], "running", "{first}");
    assert_eq!(reviewer.requests.lock().unwrap().len(), 2);
    let replay = rt.execute_with_history("run_command", args, &[]).await;
    assert_eq!(replay["automatic_review"]["decision"], "allow", "{replay}");
    assert_eq!(replay["executed"], false, "{replay}");
    assert_eq!(replay["policy_refusal"], true, "{replay}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("runs")).unwrap(),
        "launched\n"
    );
}

#[tokio::test]
async fn uncollected_proxy_refusal_blocks_replay_before_wait() {
    let dir = tempfile::tempdir().unwrap();
    let (mut rt, reviewer) = auto_runtime(dir.path(), Server::new(|_, _| verdict("allow")));
    rt.begin_task();
    let script =
        "while [ ! -e go ]; do sleep 0.02; done; curl -fsS http://protected.test:11434/ || true";
    let mut args = json!({"argv":["sh","-c",script],"yield_time_ms":250});
    let started = rt
        .execute_with_history("run_command", args.clone(), &[])
        .await;
    assert_eq!(started["status"], "running", "{started}");
    assert!(!was_refused(&started));
    std::fs::write(dir.path().join("go"), "").unwrap();
    // Wait for the original proxy to close without collecting its report.
    let deadline = Instant::now() + Duration::from_secs(5);
    while rt.outbound.listener.as_ref().unwrap().strong_count() != 0 {
        assert!(Instant::now() < deadline, "command did not exit");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for executable in ["sh", "/bin/sh"] {
        args["argv"][0] = json!(executable);
        let replay = rt
            .execute_with_history("run_command", args.clone(), &[])
            .await;
        assert_eq!(replay["executed"], false, "{replay}");
        assert_eq!(replay["policy_refusal"], true, "{replay}");
    }
    let result = rt
        .execute_with_history(
            "wait_command",
            json!({"process_id":started["process_id"]}),
            &[],
        )
        .await;
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(
        result["network_requests"][0]["policy_refusal"], true,
        "{result}"
    );
    assert!(reviewer.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn refusal_during_wait_blocks_replaying_the_original_command() {
    let dir = tempfile::tempdir().unwrap();
    let reviewer = Server::new(|_, _| verdict("deny"));
    let (mut rt, reviewer) = auto_runtime(dir.path(), reviewer);
    route(&mut rt, "refused.test:80", "127.0.0.1:1");
    rt.begin_task();
    let mut args = json!({"argv":["sh","-c","while [ ! -e go ]; do sleep 0.02; done; curl -fsS http://refused.test/ || true"],"yield_time_ms":250});
    let started = rt
        .execute_with_history("run_command", args.clone(), &[])
        .await;
    assert_eq!(started["status"], "running", "{started}");
    std::fs::write(dir.path().join("go"), "").unwrap();
    let result = rt
        .execute_with_history(
            "wait_command",
            json!({"process_id":started["process_id"]}),
            &[],
        )
        .await;
    assert_eq!(result["status"], "passed", "{result}");
    assert_eq!(
        result["network_requests"][0]["status"], "denied",
        "{result}"
    );
    args["yield_time_ms"] = json!(500);
    let replay = rt.execute_with_history("run_command", args, &[]).await;
    assert_eq!(replay["executed"], false, "{replay}");
    assert_eq!(replay["policy_refusal"], true, "{replay}");
    assert_eq!(reviewer.requests.lock().unwrap().len(), 1);
}
