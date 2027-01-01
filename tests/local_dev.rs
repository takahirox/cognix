#[cfg(target_os = "macos")]
mod common;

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
    use crate::common::{assert_port_reusable, local_dev_port as port};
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
    fn session(root: &Path) -> Runtime {
        let mut rt = Runtime::new(
            root,
            Box::new(|kind, preview| {
                assert_eq!(kind, "command");
                assert!(preview.contains("existing local services"), "{preview}");
                true
            }),
            Cancellation::default(),
        )
        .unwrap();
        rt.local_dev = Some("session".parse().unwrap());
        rt.timeout = Duration::from_secs(6);
        rt
    }

    #[test]
    fn native_tcp_requires_session_access_and_supports_local_http() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpStream,
        };

        // Run this compiled Rust fixture under the real command profile.
        if let Ok(mode) = std::env::var("COGNIX_TEST_NATIVE_TCP") {
            assert!(std::env::var_os("NODE_OPTIONS").is_none());
            assert!(std::env::var_os("PYTHONPATH").is_none());
            let host = if mode == "wildcard" {
                "0.0.0.0"
            } else {
                "127.0.0.1"
            };
            let bound = TcpListener::bind((host, 0));
            if mode == "denied" {
                assert_eq!(bound.unwrap_err().raw_os_error(), Some(libc::EPERM));
                return;
            }
            let server = bound.unwrap();
            if mode == "client" {
                let mut client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
                server.accept().unwrap().0.write_all(b"ok").unwrap();
                let mut body = [0; 2];
                client.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"ok");
                return;
            }
            let (mut peer, address) = server.accept().unwrap();
            assert!(address.ip().is_loopback());
            let mut request = BufReader::new(&peer).lines();
            assert_eq!(request.next().unwrap().unwrap(), "GET /ready HTTP/1.1");
            while !request.next().unwrap().unwrap().is_empty() {}
            peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nnative")
                .unwrap();
            drop(peer);
            // Only Cognix should stop this server.
            std::thread::sleep(Duration::from_secs(10));
            return;
        }

        let project = tempfile::tempdir().unwrap();
        let argv = |mode: &str| {
            json!([
                "/usr/bin/env",
                format!("COGNIX_TEST_NATIVE_TCP={mode}"),
                std::env::current_exe().unwrap(),
                "--exact",
                std::thread::current().name().unwrap()
            ])
        };
        let mut rt = session(project.path());
        let result = run(&mut rt, &argv("client"));
        assert_eq!(result["status"], "passed", "{result}");
        assert!(result["output"].as_str().unwrap().contains("1 passed"));
        for (mode, expect, status) in [
            ("server", "native", "passed"),
            ("wildcard", "missing", "failed"),
        ] {
            let result = rt.execute(
                "run_command",
                json!({"argv":argv(mode), "local_http":{"path":"/ready","expect":expect}}),
            );
            assert_eq!(result["status"], status, "{result}");
            assert_eq!(result["http_status"], 200, "{result}");
            assert_eq!(result["body_matched"], expect == "native");
            assert_eq!(result["server_stopped"], true);
            let endpoint = reqwest::Url::parse(result["http_endpoint"].as_str().unwrap()).unwrap();
            assert_eq!(endpoint.host_str(), Some("127.0.0.1"));
            assert_port_reusable(endpoint.port().unwrap());
        }

        rt.local_dev = None;
        rt.approve = Box::new(|_, _| true);
        let result = run(&mut rt, &argv("denied"));
        assert_eq!(result["status"], "passed", "{result}");
        assert!(result["output"].as_str().unwrap().contains("1 passed"));
    }

    #[test]
    fn detached_node_child_serves_loopback() {
        let project = tempfile::tempdir().unwrap();
        let script = r#"
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {createInterface} from 'node:readline';
const child = spawn(process.execPath, ['-e', `
    const server = require('node:http').createServer((req, res) => {
        res.end('detached');
        server.close();
    });
    server.listen(0, '127.0.0.1', () => console.log(server.address().port));
`], {detached: true, stdio: ['ignore', 'pipe', 'inherit'], timeout: 4000});
const exit = once(child, 'exit');
try {
    const lines = createInterface({input: child.stdout});
    const {value: port} = await lines[Symbol.asyncIterator]().next();
    assert.ok(port);
    const response = await fetch('http://127.0.0.1:' + port, {headers: {connection: 'close'}});
    assert.equal(await response.text(), 'detached');
    assert.deepEqual(await exit, [0, null]);
} finally {
    child.kill();
}
"#;
        fs::write(project.path().join("parent.mjs"), script).unwrap();
        let result = run(&mut session(project.path()), &json!(["node", "parent.mjs"]));
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn detached_python_child_serves_loopback() {
        let project = tempfile::tempdir().unwrap();
        let script = r#"
import socket, subprocess, sys
server = """
import os, socket
assert os.getpgrp() == os.getpid()
with socket.create_server(('127.0.0.1', 0)) as listener:
    listener.settimeout(3)
    print(listener.getsockname()[1], flush=True)
    with listener.accept()[0] as client:
        client.sendall(b'detached')
"""
with subprocess.Popen([sys.executable, '-c', server], start_new_session=True,
                      stdout=subprocess.PIPE) as child:
    port = int(child.stdout.readline())
    with socket.create_connection(('127.0.0.1', port), timeout=2) as client:
        assert client.makefile('rb').read() == b'detached'
    assert child.wait(timeout=2) == 0
"#;
        let result = run(&mut session(project.path()), &json!([PYTHON, "-c", script]));
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn detached_listener_cannot_answer_local_http() {
        let project = tempfile::tempdir().unwrap();
        let script = r#"
import subprocess, sys
subprocess.run([sys.executable, '-c', """
import socket
with socket.create_server(('127.0.0.1', 0)) as server:
    server.settimeout(0.5)
    try:
        server.accept()
    except TimeoutError:
        pass
    else:
        raise AssertionError('unexpected probe outside the job')
"""], start_new_session=True, check=True)
"#;
        let result = session(project.path()).execute(
            "run_command",
            json!({"argv":[PYTHON, "-c", script], "local_http":{"path":"/","expect":"ok"}}),
        );
        assert_eq!(result["status"], "failed", "{result}");
        assert_eq!(result["exit_code"], 0, "{result}");
        assert!(result.get("http_endpoint").is_none(), "{result}");
    }

    #[test]
    fn setpgid_stays_denied_in_session_and_setsid_in_fixed_grants() {
        let project = tempfile::tempdir().unwrap();
        let script = r#"
import errno, subprocess, sys
flags = {'process_group': 0} if sys.argv[1] == 'session' else {'start_new_session': True}
try:
    subprocess.run(['/usr/bin/true'], **flags)
except PermissionError as e:
    assert e.errno == errno.EPERM
else:
    raise AssertionError(flags)
"#;
        let fixed = json!([PYTHON, "-c", script, "fixed"]);
        let rule = json!({"argv":fixed, "port":port(), "mode":"test"});
        let result = run(&mut runtime(project.path(), &rule), &fixed);
        assert_eq!(result["status"], "passed", "{result}");
        let argv = json!([PYTHON, "-c", script, "session"]);
        let result = run(&mut session(project.path()), &argv);
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn full_fixed_handoff_queue_reports_emfile_and_recovers() {
        let project = tempfile::tempdir().unwrap();
        let script = r#"
import errno, os, socket, subprocess, sys
from unittest.mock import patch
port = int(sys.argv[1])
pending = [socket.socket(socket.AF_UNIX) for _ in range(64)]
for sock in pending:
    sock.connect(os.path.join(os.environ['PYTHONPATH'], 'claim'))
# Force the ordering where the full broker closes before the request write.
with patch.object(socket.socket, 'sendall', side_effect=BrokenPipeError(errno.EPIPE, 'closed')):
    with socket.socket() as extra:
        try:
            extra.bind(('127.0.0.1', port))
        except OSError as e:
            assert e.errno == errno.EMFILE, e
        else:
            raise AssertionError('accepted a 65th handoff')
subprocess.run(['node', '-e', """
const server = require('node:net').createServer();
server.once('error', error => {
    require('node:assert/strict').equal(error.code, 'EMFILE');
    process.exitCode = 0;
});
process.exitCode = 1;
server.listen(Number(process.argv[1]), '127.0.0.1', () => server.close());
""", str(port)], check=True)
with pending.pop() as channel:
    channel.shutdown(socket.SHUT_WR)
    assert channel.recv(1) == b''
with socket.create_server(('127.0.0.1', port)):
    pass
"#;
        let port = port();
        let argv = json!([PYTHON, "-c", script, port.to_string()]);
        let rule = json!({"argv":argv, "port":port, "mode":"test"});
        let result = run(&mut runtime(project.path(), &rule), &argv);
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn session_runs_node_tests_then_verifies_a_different_start_command() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let fixed = port();
        let script = r#"
import http from 'node:http';
import assert from 'node:assert/strict';
import {once} from 'node:events';
const host = '127.0.0.1';
async function check(server, body, wildcard = false) {
    const {address, port} = server.address();
    if (wildcard) assert.ok(address === '::' || address === '0.0.0.0');
    else assert.equal(address, host);
    assert.ok(port > 0);
    const res = await fetch('http://' + host + ':' + port + '/', {headers:{connection:'close'}});
    assert.equal(res.status, 200);
    assert.equal(await res.text(), body);
}
const first = http.createServer((_, res) => res.end('one')).listen(0, host);
await once(first, 'listening');
await check(first, 'one');
const second = http.createServer((_, res) => res.end('two'));
const fixed = Number(process.argv[2]);
let callbacks = 0;
second.listen(first.address().port, host, function () {
    assert.equal(this, second);
    callbacks++;
});
const [busy] = await once(second, 'error');
assert.equal(busy.code, 'EADDRINUSE');
assert.equal(callbacks, 0);
for (const port of [0, fixed, fixed, fixed]) {
    second.listen(port, host);
    await once(second, 'listening');
    assert.equal(callbacks, 1);
    assert.notEqual(first.address().port, second.address().port);
    if (port) assert.equal(second.address().port, port);
    await Promise.all([check(first, 'one'), check(second, 'two')]);
    await new Promise(resolve => second.close(resolve));
}
for (const args of [[], [null], [{host, port: undefined}]]) {
    second.listen(...args);
    await once(second, 'listening');
    await check(second, 'two', !args[0]?.host);
    await new Promise(resolve => second.close(resolve));
}
await new Promise(resolve => second.listen(resolve));
await check(second, 'two', true);
await new Promise(resolve => second.close(resolve));

const controller = new AbortController();
second.listen({host, port: 0, signal: controller.signal});
await once(second, 'listening');
const {port} = second.address();
await check(second, 'two');
const closed = once(second, 'close');
controller.abort();
assert.equal(second.listening, false);
await closed;
second.listen(port, host);
await once(second, 'listening');
await check(second, 'two');
second.close();
first.close();
"#;
        fs::write(root.join("test.mjs"), script).unwrap();
        fs::write(
            root.join("app.py"),
            APP.replace("'ready'", "server.server_port"),
        )
        .unwrap();
        let mut rt = session(root);
        let tests = json!(["node", "test.mjs", fixed.to_string()]);
        let result = run(&mut rt, &tests);
        assert_eq!(result["status"], "passed", "{result}");
        assert_port_reusable(fixed);

        let start = json!({"argv":[PYTHON,"app.py","0"],
            "local_http":{"path":"/ready","expect":"hello from the project"}});
        rt.approve = Box::new(|_, _| false);
        assert_eq!(run(&mut rt, &json!(["pwd"]))["status"], "denied");
        rt.approve = Box::new(|_, preview| {
            assert!(preview.contains("hello from the project"));
            true
        });
        let result = rt.execute("run_command", start);
        assert_eq!(result["status"], "passed", "{result}");
        let actual: u16 = result["output"]
            .as_str()
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(actual, 0);
        assert_eq!(
            result["http_endpoint"],
            format!("http://127.0.0.1:{actual}/ready")
        );
        assert_eq!(result["http_status"], 200);
        assert_eq!(result["server_stopped"], true);
        assert_port_reusable(actual);
    }

    #[test]
    fn node_localhost_respects_dns_order_and_client_source() {
        let project = tempfile::tempdir().unwrap();
        let mut rt = session(project.path());
        let argv = json!([
            "node",
            "--dns-result-order=ipv6first",
            "--input-type=module",
            "-e",
            r#"
import http from 'node:http';
import dns from 'node:dns';
import assert from 'node:assert/strict';
import {once} from 'node:events';
const port = Number(process.argv[1]);
assert.deepEqual(await dns.promises.lookup('localhost', {all: true}),
                 [{address: '::1', family: 6}, {address: '127.0.0.1', family: 4}]);
const servers = ['127.0.0.1', 'localhost'].map(host =>
    http.createServer((req, res) => res.end(req.socket.remoteAddress)).listen(port, host));
await Promise.all(servers.map(server => once(server, 'listening')));
assert.equal(servers[1].address().address, '::1');

async function check(options, expected) {
    const request = http.get({host: 'localhost', port, agent: false, ...options});
    const [res] = await once(request, 'response');
    let body = '';
    for await (const chunk of res) body += chunk;
    assert.equal(body, expected);
}
await check({autoSelectFamily: false}, '::1');
await check({autoSelectFamily: false, lookup: (host, opts, cb) =>
    dns.lookup(host, {...opts, order: 'ipv4first'}, cb)}, '127.0.0.1');
await check({family: 6, localAddress: '::1'}, '::1');
await check({family: 4, localAddress: '127.0.0.1'}, '127.0.0.1');
dns.setDefaultResultOrder('ipv4first');
await check({autoSelectFamily: false}, '127.0.0.1');
await check({family: 6, localAddress: '::1'}, '::1');
for (const server of servers) server.close();
"#,
            port().to_string()
        ]);
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn node_http_clients_bind_loopback_sources() {
        let project = tempfile::tempdir().unwrap();
        let mut rt = session(project.path());
        rt.ollama_port = port();
        let argv = json!([
            "node",
            "--input-type=module",
            "-e",
            r#"
import http from 'node:http';
import dns from 'node:dns';
import assert from 'node:assert/strict';
import {once} from 'node:events';
import {createConnection} from 'node:net';
const [fixed, implicit, tcp, excluded] = process.argv.slice(1).map(Number);
await assert.rejects(dns.promises.lookup('localhost.invalid'), {code: 'ENOTFOUND'});
for (const [family, expected] of [[4, '127.0.0.1'], [6, '::1']]) {
    const {address: host, family: resolved} = await dns.promises.lookup('localhost', {family});
    assert.equal(resolved, family);
    assert.equal(host, expected);
    const server = http.createServer(({socket}, res) => {
        res.end(JSON.stringify([socket.remoteAddress, socket.remotePort]));
    }).listen(0, host);
    await once(server, 'listening');
    const options = {host, port: server.address().port, agent: false};
    const client = createConnection({host: 'localhost', family, port: options.port, localPort: tcp});
    await once(client, 'connect');
    assert.equal(client.localAddress, host);
    assert.equal(client.localPort, tcp);
    client.end();
    await once(client, 'close');

    const wildcard = family === 6 ? '::' : '0.0.0.0';
    for (const source of [{localAddress: wildcard}, {localAddress: host}, {localAddress: host, localPort: 0},
                          {host: 'localhost', family, localAddress: host, localPort: fixed},
                          {localPort: implicit}]) {
        const [res] = await once(http.get({...options, ...source}), 'response');
        assert.equal(res.statusCode, 200);
        let body = '';
        for await (const chunk of res) body += chunk;
        const [address, port] = JSON.parse(body);
        assert.equal(address, host);
        assert.ok(port > 0);
        if (source.localPort) assert.equal(port, source.localPort);
    }
    for (const blocked of [{localAddress: host, localPort: excluded}, {localPort: excluded},
                           {localAddress: host, port: excluded}]) {
        await assert.rejects(once(http.get({...options, ...blocked}), 'response'),
                             {code: 'EPERM', syscall: blocked.port ? 'connect' : 'bind'});
    }
    await new Promise(resolve => server.close(resolve));
}
"#,
            port().to_string(),
            port().to_string(),
            port().to_string(),
            rt.ollama_port.to_string()
        ]);
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn python_concurrent_http_and_ipv6_verification() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join("app.py"), APP).unwrap();
        let mut rt = session(root);
        let argv = json!([
            PYTHON,
            "-c",
            r#"
from app import HTTPServer, Handler
from http.client import HTTPConnection
from threading import Thread
import socket
try:
    socket.gethostbyname('localhost.invalid')
except socket.gaierror:
    pass
else:
    raise AssertionError('unexpected non-localhost resolution')
ip = socket.gethostbyname('localhost')
assert ip == '127.0.0.1' == socket.gethostbyname(b'localhost')
with HTTPServer(('localhost', 0), Handler) as first:
    port = 0
    for _ in range(3):
        with HTTPServer((ip, port), Handler) as second:
            port = second.server_port
            assert port and port != first.server_port
            for server in (first, second):
                worker = Thread(target=server.handle_request, daemon=True)
                worker.start()
                host = 'localhost' if server is first else ip
                client = HTTPConnection(host, server.server_port, timeout=2,
                                        source_address=('127.0.0.1', 0))
                client.request('GET', '/ready')
                response = client.getresponse()
                assert response.status == 200 and response.read() == b'hello from the project'
                client.close()
                worker.join()
"#
        ]);
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
        let result = rt.execute(
            "run_command",
            json!({
            "argv":[PYTHON, "-c", r#"
from app import HTTPServer, Handler
import errno
import socket
with socket.socket() as temporary:
    temporary.bind(('127.0.0.1', 0))
    assert temporary.getsockname()[1] != 0
    temporary.setblocking(False)
    try:
        temporary.accept()
    except OSError as exc:
        assert exc.errno == errno.EINVAL, exc
    else:
        raise AssertionError('bind started a listener')
HTTPServer.address_family = socket.AF_INET6
with HTTPServer(('::1', 0), Handler) as server:
    print(server.server_port, flush=True)
    server.serve_forever()
"#], "local_http":{"path":"/ready","expect":"hello"}}),
        );
        assert_eq!(result["status"], "passed", "{result}");
        let port = result["output"].as_str().unwrap().lines().next().unwrap();
        assert_eq!(
            result["http_endpoint"],
            format!("http://[::1]:{port}/ready")
        );
    }

    #[test]
    fn python_byte_addresses_and_duplicated_bindings_serve_http() {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("app.py"), APP).unwrap();
        let mut rt = session(project.path());
        let argv = json!([
            PYTHON,
            "-c",
            r#"
from app import Handler
from http.client import HTTPConnection
import socket

for family, host in [(socket.AF_INET, b'127.0.0.1'), (socket.AF_INET6, b'::1')]:
    with socket.socket(family) as original:
        original.bind((host, 0))
        address = original.getsockname()
        assert address[0] == host.decode() and address[1] != 0
        pending = original.dup()
    # Closing the last duplicate without listening must release the port.
    pending.close()
    with socket.socket(family) as original:
        original.bind((host, address[1]))
        listener = original.dup()
    with listener, listener.dup() as sibling:
        listener.listen()
        sibling.listen()
        client = HTTPConnection(*address[:2], timeout=2)
        client.request('GET', '/ready')
        conn, peer = listener.accept()
        with conn:
            Handler(conn, peer, None)
        response = client.getresponse()
        assert response.status == 200 and response.read() == b'hello from the project'
        client.close()
"#
        ]);
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn python_asyncio_serves_http_on_copied_and_rewrapped_listeners() {
        let project = tempfile::tempdir().unwrap();
        let mut rt = session(project.path());
        let argv = json!([
            PYTHON,
            "-c",
            r#"
import asyncio, os, socket, ssl, sys

async def handle(reader, writer):
    request = await reader.readuntil(b'\r\n\r\n')
    assert request.startswith(b'GET /ready ')
    writer.write(b'HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok')
    await writer.drain()
    writer.close()
    await writer.wait_closed()

async def main():
    fixed = int(sys.argv[1])
    for method, family, host, port, listening in [
        ('fromfd', socket.AF_INET, '127.0.0.1', 0, True),
        ('fromfd', socket.AF_INET, '127.0.0.1', fixed, False),
        ('detach', socket.AF_INET, '127.0.0.1', fixed, False),
        ('ssl', socket.AF_INET, '127.0.0.1', fixed, False),
        ('fromfd', socket.AF_INET, '127.0.0.1', fixed, True),
        ('detach', socket.AF_INET6, '::1', 0, True),
        ('detach', socket.AF_INET6, '::1', 0, False),
    ]:
        if listening:
            original = socket.create_server((host, port), family=family)
        else:
            original = socket.socket(family)
            original.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            original.bind((host, port))
        with original:
            address = original.getsockname()[:2]
            assert address[0] == host and address[1] and (port == 0 or address[1] == port)
            if method == 'fromfd':
                listener = socket.fromfd(original.fileno(), original.family, original.type)
            elif method == 'detach':
                listener = socket.socket(fileno=original.detach())
            else:
                context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
                with context.wrap_socket(original, server_side=True) as wrapped:
                    wrapped.listen()
                    # asyncio accepts a plain socket here. Test HTTP without a TLS fixture.
                    listener = socket.socket(fileno=wrapped.detach())
        async with await asyncio.start_server(handle, sock=listener):
            reader, writer = await asyncio.open_connection(*address)
            writer.write(b'GET /ready HTTP/1.0\r\n\r\n')
            await writer.drain()
            response = await reader.read()
            assert response.startswith(b'HTTP/1.0 200 ') and response.endswith(b'\r\n\r\nok')
            writer.close()
            await writer.wait_closed()

    # A detached fd can outlive the last Python wrapper without ever listening.
    for close in (os.close, socket.close):
        with socket.socket() as unused:
            unused.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            unused.bind(('127.0.0.1', fixed))
            close(unused.detach())
    with socket.socket() as reused:
        reused.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        reused.bind(('127.0.0.1', fixed))

asyncio.run(main())
"#,
            port().to_string()
        ]);
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn unix_sockets_are_scoped_to_session_scratch_and_project() {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let base = tempfile::tempdir_in("/private/tmp").unwrap();
        let root = base.path().join("project");
        let outside = base.path().join("project-other");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("link")).unwrap();
        // Connecting to a missing socket would fail even without the sandbox.
        let _outside = UnixListener::bind(outside.join("live")).unwrap();
        let _git = UnixListener::bind(root.join(".git/live")).unwrap();
        let _inside = UnixListener::bind(root.join("live")).unwrap();
        let script = r#"
import os, socket, sys
def denied(operation, path):
    with socket.socket(socket.AF_UNIX) as sock:
        try:
            getattr(sock, operation)(path)
        except PermissionError:
            return
        raise AssertionError((operation, path))

for directory in (sys.argv[1], 'link', '.git'):
    denied('bind', os.path.join(directory, 'new'))
    denied('connect', os.path.join(directory, 'live'))

try:
    os.unlink(os.path.join(sys.argv[1], 'live'))
except PermissionError:
    pass
else:
    raise AssertionError('removed a socket outside the project under /tmp')

for directory in (os.environ['TMPDIR'], os.getcwd(), 'dep/.git'):
    folder = os.path.join(directory, 'ipc')
    os.makedirs(folder, exist_ok=True)
    path = os.path.join(folder, 'test.pipe')
    if sys.argv[2] == 'denied':
        denied('bind', path)
        continue
    with socket.socket(socket.AF_UNIX) as server, socket.socket(socket.AF_UNIX) as client:
        server.bind(path)
        server.listen()
        client.connect(path)
        with server.accept()[0] as peer:
            peer.sendall(b'ok')
            assert client.recv(2) == b'ok'
    os.unlink(path)
if sys.argv[2] == 'denied':
    denied('connect', 'live')
"#;
        let mut rt = session(&root);
        let argv = json!([PYTHON, "-c", script, outside, "allowed"]);
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");

        let argv = json!([PYTHON, "-c", script, outside, "denied"]);
        rt.local_dev = None;
        rt.approve = Box::new(|_, _| true);
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
        let rule = json!({"argv":argv,"port":port(),"mode":"test"});
        let result = run(&mut runtime(&root, &rule), &argv);
        assert_eq!(result["status"], "passed", "{result}");
    }

    #[test]
    fn session_keeps_excluded_ports_udp_and_public_connections_blocked() {
        let project = tempfile::tempdir().unwrap();
        let mut rt = session(project.path());
        let existing = listener();
        let model = listener();
        let denied = listener();
        let refused = listener();
        let port_of = |l: &TcpListener| l.local_addr().unwrap().port();
        rt.ollama_port = port_of(&model);
        rt.denied_network_origins = vec![format!("https://service.invalid:{}", port_of(&denied))];
        rt.approve = Box::new(|_, _| false);
        let get = json!(["curl", format!("http://127.0.0.1:{}/", port_of(&refused))]);
        assert_eq!(run(&mut rt, &get)["status"], "denied");
        rt.approve = Box::new(|_, _| true);
        let argv = json!([
            PYTHON,
            "-c",
            r#"
import socket, sys, errno
def blocked(op):
    try: op()
    except PermissionError as e: assert e.errno == errno.EPERM
    else: raise AssertionError('permission missing')
with socket.create_connection(('127.0.0.1', int(sys.argv[1])), timeout=1):
    pass
with socket.socket() as s:
    blocked(lambda: s.connect(('localhost', int(sys.argv[2]))))
for host in ['127.0.0.1', '::1', '::ffff:127.0.0.1']:
    family = socket.AF_INET6 if ':' in host else socket.AF_INET
    for port in map(int, sys.argv[2:]):
        with socket.socket(family) as s:
            blocked(lambda: s.connect((host, port)))
            blocked(lambda: s.bind((host, port)))
    with socket.socket(family, socket.SOCK_DGRAM) as s:
        blocked(lambda: s.bind((host, 0)))
for host in ['0.0.0.0', '::']:
    with socket.socket(socket.AF_INET6 if ':' in host else socket.AF_INET) as s:
        for port in map(int, sys.argv[2:]):
            blocked(lambda: s.bind((host, port)))
        s.bind((host, 0))
with socket.socket() as s:
    s.settimeout(1)
    blocked(lambda: s.connect(('192.0.2.1', 80)))
"#,
            port_of(&existing).to_string(),
            port_of(&model).to_string(),
            "11434",
            port_of(&denied).to_string(),
            port_of(&refused).to_string()
        ]);
        let result = run(&mut rt, &argv);
        assert_eq!(result["status"], "passed", "{result}");
        existing.set_nonblocking(true).unwrap();
        existing.accept().unwrap();
        for service in [model, denied, refused] {
            service.set_nonblocking(true).unwrap();
            assert_eq!(
                service.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn local_http_never_grants_access() {
        let project = tempfile::tempdir().unwrap();
        let mut rt = session(project.path());
        rt.local_dev = None;
        rt.approve = Box::new(|_, _| panic!("unexpected review"));
        let mut args = json!({"argv":["pwd"],"local_http":{"path":"/","expect":"ok"}});
        assert_eq!(rt.execute("run_command", args.clone())["executed"], false);
        rt.local_dev = Some("session".parse().unwrap());
        args["local_http"]["port"] = json!(11434);
        assert_eq!(rt.execute("run_command", args.clone())["executed"], false);
        args["local_http"] = json!({"path":"//remote","expect":"ok"});
        assert_eq!(rt.execute("run_command", args)["executed"], false);
        rt.allowed_commands = vec![vec!["ls".into()]];
        assert_eq!(run(&mut rt, &json!(["pwd"]))["status"], "not_run");
        rt.allowed_commands.clear();
        rt.local_dev = None;
        rt.approve = Box::new(|_, _| true);
        let result = run(
            &mut rt,
            &json!([
                PYTHON,
                "-c",
                "import socket; socket.socket().bind(('127.0.0.1',0))"
            ]),
        );
        assert_eq!(result["status"], "failed", "{result}");
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("PermissionError")
        );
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
require('node:assert/strict').equal(process.env.npm_config_update_notifier, 'false');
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
        let mut rt = runtime(root, &serve(&argv, port));
        rt.approve = Box::new(|kind, preview| {
            assert_eq!(kind, "command", "unexpected review {preview}");
            true
        });
        let result = run(&mut rt, &argv);
        assert!(result.get("network_requests").is_none(), "{result}");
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
        let conflict = rt.execute("run_command", json!({"argv":argv,"http_get":true}));
        assert_eq!(conflict["executed"], false);
        let error = conflict["error"].as_str().unwrap();
        assert!(error.contains("--allow-local-dev") && error.contains("Omit http_get"));
        let invalid = rt.execute("run_command", json!({"argv":argv,"local_dev":true}));
        assert_eq!(invalid["executed"], false);
        rt.allowed_commands = vec![vec!["ls".into()]];
        assert_eq!(run(&mut rt, &argv)["status"], "not_run");
        rt.allowed_commands.clear();
        rt.approve = Box::new(|_, preview| {
            assert!(
                preview.contains("No direct local client access")
                    && preview.contains("Public TCP requires destination approval")
                    && preview.contains("pwd")
            );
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
assert open(".git/config").read() == "protected"
for op in [lambda:open(outside+"/outside","w"),lambda:open(".git/config","w")]:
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
s.bind(("127.0.0.1", 0 if sys.argv[2] == "cancel" else int(sys.argv[1])))
s.listen()
if sys.argv[2] == "cancel":
    second = socket.socket()
    second.bind(("127.0.0.1", int(sys.argv[1])))
    second.listen()
if os.fork() == 0:
    c,_ = s.accept()
    assert c.recv(256).startswith(b"GET /ready ")
    with open("ready.tmp","w") as marker: marker.write(str(s.getsockname()[1]))
    os.replace("ready.tmp", "ready")
    if sys.argv[2]=="overflow": print("x"*2048,flush=True)
time.sleep(15)
"#,
                port.to_string(),
                mode
            ]);
            let mut rt = if mode == "cancel" {
                session(root)
            } else {
                runtime(root, &serve(&argv, port))
            };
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
            let result = if mode == "cancel" {
                rt.execute(
                    "run_command",
                    json!({"argv":argv, "local_http":{"path":"/ready","expect":"ok"}}),
                )
            } else {
                run(&mut rt, &argv)
            };
            if let Some(worker) = worker {
                worker.join().unwrap();
                let actual: u16 = fs::read_to_string(&ready).unwrap().parse().unwrap();
                assert_eq!(
                    result["http_endpoint"],
                    format!("http://127.0.0.1:{actual}/ready")
                );
                assert_port_reusable(actual);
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
