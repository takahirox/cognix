#![allow(dead_code)]
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
pub struct Reply {
    pub status: u16,
    pub body: String,
    pub delay: Duration,
}
impl Reply {
    pub fn json(v: Value) -> Self {
        Self {
            status: 200,
            body: v.to_string(),
            delay: Duration::ZERO,
        }
    }
}
pub struct Server {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    // Exercise the deterministic fallback with scripts indexed by working replies.
    pub fn with_failed_summaries(handler: impl Fn(&str, &Value) -> Reply + Send + 'static) -> Self {
        Self::new(move |path, body| {
            if body.get("tools").is_none() {
                return Reply::json(
                    json!({"done":true,"message":{"role":"assistant","content":""}}),
                );
            }
            handler(path, body)
        })
    }

    pub fn working_requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["body"].get("tools").is_some())
            .cloned()
            .collect()
    }

    pub fn new(handler: impl Fn(&str, &Value) -> Reply + Send + 'static) -> Self {
        Self::listen(TcpListener::bind("127.0.0.1:0").unwrap(), handler)
    }

    pub fn listen(
        listener: TcpListener,
        handler: impl Fn(&str, &Value) -> Reply + Send + 'static,
    ) -> Self {
        Self::listen_with_content_type(listener, "application/json", handler)
    }

    pub fn html(handler: impl Fn(&str, &Value) -> Reply + Send + 'static) -> Self {
        Self::listen_with_content_type(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            "text/html",
            handler,
        )
    }

    fn listen_with_content_type(
        listener: TcpListener,
        content_type: &'static str,
        handler: impl Fn(&str, &Value) -> Reply + Send + 'static,
    ) -> Self {
        Self::script(listener, move |stream, path, body| {
            let reply = handler(path, body);
            std::thread::sleep(reply.delay);
            let _ = write!(
                stream,
                "HTTP/1.1 {} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.status,
                reply.body.len(),
                reply.body
            );
        })
    }

    pub fn script(
        listener: TcpListener,
        mut handler: impl FnMut(&mut TcpStream, &str, &Value) + Send + 'static,
    ) -> Self {
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let records = requests.clone();
        let worker = std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(s) => s,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                if let Some((path, body)) = read_request(&mut stream) {
                    records
                        .lock()
                        .unwrap()
                        .push(json!({"path":path,"body":body}));
                    handler(&mut stream, &path, &body);
                }
            }
        });
        Self {
            url,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.worker.take().unwrap().join().unwrap();
    }
}
pub fn read_request(stream: &mut TcpStream) -> Option<(String, Value)> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let end;
    loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            end = i + 4;
            break;
        }
    }
    let header = String::from_utf8_lossy(&raw[..end]);
    let path = header.split_whitespace().nth(1)?.to_owned();
    let length = header
        .lines()
        .find_map(|l| {
            l.to_lowercase()
                .strip_prefix("content-length:")
                .and_then(|s| s.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while raw.len() < end + length {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    Some((
        path,
        serde_json::from_slice(&raw[end..end + length]).unwrap_or(Value::Null),
    ))
}
pub fn ready(path: &str, _: &Value) -> Reply {
    Reply::json(match path {
        "/api/version" => json!({"version":"fixture-1"}),
        "/api/show" => {
            json!({"capabilities":["completion","tools"],"model_info":{"fixture.context_length":32768}})
        }
        _ => {
            json!({"done":true,"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"cognix_probe","arguments":{"value":"ok"}}}]}})
        }
    })
}
// Use the interpreter binary directly for the sandbox probes.
#[cfg(target_os = "macos")]
pub const FRAMEWORK_PYTHON: &str = "/opt/homebrew/opt/python@3/Frameworks/Python.framework/Versions/Current/Resources/Python.app/Contents/MacOS/Python";

#[cfg(target_os = "macos")]
pub fn raw_get(
    path: &str,
    response: String,
) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    expect_get(path, response, None)
}

#[cfg(target_os = "macos")]
pub fn expect_get(
    path: &str,
    response: String,
    token: Option<&'static str>,
) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    expect_request(path, response, token, None)
}

#[cfg(target_os = "macos")]
pub fn expect_request(
    path: &str,
    response: String,
    token: Option<&'static str>,
    exa_body: Option<Value>,
) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let method = if exa_body.is_some() { "POST" } else { "GET" };
    let request_line = format!("{method} {path} HTTP/1.1\r\n");
    let worker = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("No approved HTTP request: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, request_line);
        let mut seen = false;
        let mut length = 0;
        let mut json_type = false;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line.is_empty() || line == "\r\n" {
                break;
            }
            let (name, value) = line.trim_end().split_once(": ").unwrap();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse::<usize>().unwrap(),
                "content-type" => json_type = value == "application/json",
                "x-subscription-token" | "x-api-key" => {
                    assert_eq!(name.eq_ignore_ascii_case("x-api-key"), exa_body.is_some());
                    assert!(!seen && token == Some(value), "unexpected search token");
                    seen = true;
                }
                _ => (),
            }
        }
        assert_eq!(seen, token.is_some());
        if let Some(body) = exa_body {
            assert!(json_type && length <= 2048);
            let mut data = vec![0; length];
            reader.read_exact(&mut data).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&data).unwrap(), body);
        } else {
            assert_eq!(length, 0);
        }
        stream.write_all(response.as_bytes()).unwrap();
    });
    (addr, worker)
}

pub fn local_dev_port() -> u16 {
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
pub fn assert_port_reusable(port: u16) {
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
