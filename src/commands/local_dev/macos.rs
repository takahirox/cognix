use super::{LocalDevPolicy, Mode};
use crate::{Cancellation, commands::workspace, network::MAX_BROKER_BODY};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use socket2::{Domain, Socket, Type};
use std::{
    fs,
    io::{self, Read},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    os::{
        fd::AsRawFd,
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::net::TcpStream;

type Response = (u16, bool);
type Probe = thread::JoinHandle<Result<Response, String>>;

struct Endpoint {
    address: SocketAddr,
    handoff: Handoff,
}

enum Handoff {
    Available(UnixListener),
    // Keep the socket alive until recvmsg succeeds on Darwin. Fields drop
    // in declaration order so EOF tells the hook it now owns the only copy.
    Pending {
        _socket: Socket,
        channel: UnixStream,
    },
    Complete,
}

pub(in crate::commands) struct Session {
    directory: tempfile::TempDir,
    endpoints: [Endpoint; 2],
    rule: LocalDevPolicy,
    coalition: Option<u64>,
    cancel: Cancellation,
    request_started: Arc<AtomicBool>,
    probe: Option<Probe>,
}

impl Session {
    pub(in crate::commands) fn prepare(
        rule: &LocalDevPolicy,
        root: &Path,
        cancel: &Cancellation,
    ) -> Result<Self, String> {
        let port = rule.port.get();
        let v4 = (Ipv4Addr::LOCALHOST, port).into();
        let v6 = (Ipv6Addr::LOCALHOST, port).into();
        // Probe without contacting existing listeners. Keeping a bound socket
        // during startup makes pre-listen connects hang on Darwin.
        bind_loopback(v4)?;
        bind_loopback(v6)?;
        let prepare = || -> io::Result<_> {
            let directory = tempfile::Builder::new()
                .prefix("cognix-bind-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/private/tmp")?;
            let dir = directory.path();
            if dir.starts_with(root) {
                return Err(io::Error::other(
                    "Socket handoff must be outside the project",
                ));
            }
            fs::write(
                dir.join("sitecustomize.py"),
                include_str!("sitecustomize.py").replace("@PORT@", &port.to_string()),
            )?;
            fs::write(
                dir.join("listen.cjs"),
                include_str!("listen.cjs").replace("@PORT@", &port.to_string()),
            )?;
            fs::write(
                dir.join("claim.node"),
                include_bytes!(concat!(env!("OUT_DIR"), "/claim.node")),
            )?;
            let endpoint = |name: &str, address| -> io::Result<_> {
                let socket = UnixListener::bind(dir.join(name))?;
                socket.set_nonblocking(true)?;
                Ok(Endpoint {
                    address,
                    handoff: Handoff::Available(socket),
                })
            };
            let endpoints = [endpoint("v4", v4)?, endpoint("v6", v6)?];
            Ok((directory, endpoints))
        };
        let (directory, endpoints) = prepare()
            .map_err(|e| format!("Cannot prepare loopback socket handoff; command not run: {e}"))?;
        Ok(Self {
            directory,
            endpoints,
            rule: rule.clone(),
            coalition: None,
            cancel: cancel.child(),
            request_started: Arc::default(),
            probe: None,
        })
    }

    pub(in crate::commands) fn profile(&self) -> String {
        let dir = self.directory.path();
        let endpoint = format!("localhost:{}", self.rule.port);
        // network-inbound implies bind on Darwin. Override that implication
        // explicitly. The only bind capability lives in the host process.
        let mut rules = format!(
            r#"
            (allow file-read* (subpath {}))
            (allow network-outbound (remote unix-socket (path {})) (remote unix-socket (path {})))
            (allow network-inbound (local tcp "{endpoint}"))
            (deny network-bind)
            (deny syscall-unix (syscall-number SYS_bind) (with errno EPERM))"#,
            serde_json::json!(dir),
            serde_json::json!(dir.join("v4")),
            serde_json::json!(dir.join("v6"))
        );
        if matches!(self.rule.mode, Mode::Test {}) {
            rules.push_str(&format!(
                r#"(allow network-outbound (remote tcp "{endpoint}"))"#
            ));
        }
        rules
    }

    pub(in crate::commands) fn configure(&self, command: &mut Command) {
        let dir = self.directory.path();
        // Node's default HTTP(S) agents and fetch opt in at process startup.
        // Seatbelt still enforces the mode and port for direct connections.
        command.env("NODE_USE_ENV_PROXY", "1");
        // A fresh sandbox home otherwise triggers a registry check even for npm start.
        command.env("npm_config_update_notifier", "false");
        for key in ["NO_PROXY", "no_proxy"] {
            command.env(key, "localhost,127.0.0.1,::1,[::1]");
        }
        command.env("PYTHONPATH", dir).env(
            "NODE_OPTIONS",
            format!("--require={}/listen.cjs", dir.display()),
        );
    }

    pub(in crate::commands) fn attach(&mut self, job: &workspace::Job) {
        self.coalition = Some(job.coalition());
    }

    pub(in crate::commands) fn serving(&self) -> bool {
        matches!(self.rule.mode, Mode::Serve { .. })
    }

    pub(in crate::commands) fn request_started(&self) -> bool {
        self.request_started.load(Ordering::Acquire)
    }

    fn poll_handoffs(&mut self, coalition: u64) -> Result<(), String> {
        for endpoint in &mut self.endpoints {
            let listener = match &mut endpoint.handoff {
                Handoff::Available(listener) => listener,
                Handoff::Pending { channel, .. } => {
                    let mut ack = [0];
                    match channel.read(&mut ack) {
                        Ok(1) if ack == [1] => endpoint.handoff = Handoff::Complete,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        _ => return Err("Loopback socket receipt was not confirmed".into()),
                    }
                    continue;
                }
                Handoff::Complete => continue,
            };
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(format!("Cannot accept socket handoff: {e}")),
            };
            let fd = stream.as_raw_fd();
            // SAFETY: stream is a live connected Unix socket. Only a member
            // of this job may receive the host's loopback-bound descriptor.
            let pid = unsafe { cognix_peer_pid(fd) };
            if pid <= 1 || workspace::process_coalition(pid).ok() != Some(coalition) {
                continue;
            }
            stream
                .set_nonblocking(true)
                .map_err(|e| format!("Cannot configure socket handoff: {e}"))?;
            let socket = bind_loopback(endpoint.address)?;
            // SAFETY: both descriptors remain live for the nonblocking send.
            if !unsafe { cognix_send_socket(fd, socket.as_raw_fd()) } {
                return Err(format!(
                    "Cannot supply loopback socket: {}",
                    io::Error::last_os_error()
                ));
            }
            endpoint.handoff = Handoff::Pending {
                _socket: socket,
                channel: stream,
            };
        }
        Ok(())
    }

    pub(in crate::commands) fn poll(
        &mut self,
        leader_exited: bool,
    ) -> Result<Option<Response>, String> {
        let coalition = self
            .coalition
            .ok_or("Direct TCP requires a workspace job")?;
        if !leader_exited {
            self.poll_handoffs(coalition)?;
        }
        if let Some(probe) = &self.probe {
            if probe.is_finished() {
                return self
                    .probe
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| "HTTP check worker failed")?
                    .map(Some);
            }
        } else if let Mode::Serve { path, expect } = self.rule.mode.clone() {
            let port = self.rule.port.get();
            let cancel = self.cancel.clone();
            let request_started = self.request_started.clone();
            self.probe = Some(
                thread::Builder::new()
                    .spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|e| e.to_string())?;
                        runtime.block_on(async {
                            tokio::select! {
                                _ = cancel.wait() => Err("HTTP check canceled".into()),
                                result = verify(coalition, port, path, expect, &request_started) =>
                                    result.map_err(|e| format!("Server HTTP check failed: {e}")),
                            }
                        })
                    })
                    .map_err(|e| format!("Cannot start HTTP check: {e}"))?,
            );
        }
        Ok(None)
    }

    pub(in crate::commands) fn stop_probe(&mut self) {
        self.cancel.cancel();
        if let Some(probe) = self.probe.take() {
            let _ = probe.join();
        }
    }
}

fn bind_loopback(addr: SocketAddr) -> Result<Socket, String> {
    // SO_REUSEADDR permits a specific bind alongside a wildcard listener.
    // Check both at preflight and handoff, holding the wildcard only through bind.
    let wildcard = match addr {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, addr.port()).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, addr.port()).into(),
    };
    let _guard = reserve(wildcard)?;
    reserve(addr)
}

fn reserve(addr: SocketAddr) -> Result<Socket, String> {
    let bind = || -> io::Result<Socket> {
        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
        if addr.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        socket.set_reuse_address(true)?;
        socket.bind(&addr.into())?;
        Ok(socket)
    };
    bind().map_err(|e| {
        format!(
            "Cannot reserve local TCP port {} (occupied or unavailable): {e}",
            addr.port()
        )
    })
}

unsafe extern "C" {
    fn cognix_peer_pid(fd: i32) -> i32;
    fn cognix_send_socket(fd: i32, socket: i32) -> bool;
}

async fn verify(
    coalition: u64,
    port: u16,
    path: String,
    expect: String,
    request_started: &AtomicBool,
) -> Result<Response, Box<dyn std::error::Error + Send + Sync>> {
    let stream = loop {
        match TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
            Ok(stream) => break stream,
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            Err(e) => return Err(e.into()),
        }
    };
    let client = stream.local_addr()?.port();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !workspace::owns_connection(coalition, port, client)? {
        if Instant::now() >= deadline {
            return Err(
                "could not verify the server connection belongs to the launched job".into(),
            );
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    // Hyper uses only the already verified stream. No resolution, pooling,
    // redirects, proxy, credentials or fallback connections.
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    let request = Request::get(path)
        .header("Host", format!("127.0.0.1:{port}"))
        .header("Connection", "close")
        .body(Empty::<Bytes>::new())?;
    // A one-shot server can exit before we even read the response headers.
    // Mark only the GET on the verified stream, never a readiness attempt.
    request_started.store(true, Ordering::Release);
    let response = sender.send_request(request).await?;
    let status = response.status().as_u16();
    let body = Limited::new(response.into_body(), MAX_BROKER_BODY)
        .collect()
        .await?
        .to_bytes();
    Ok((
        status,
        body.windows(expect.len())
            .any(|window| window == expect.as_bytes()),
    ))
}
