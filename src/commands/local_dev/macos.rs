use super::{HttpCheck, LocalDevPolicy, Mode};
use crate::commands::Group;
use crate::{Cancellation, commands::workspace, network::MAX_BROKER_BODY};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use socket2::{Domain, Socket, Type};
use std::{
    fs,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::{
        fd::AsRawFd,
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    process::Command,
    sync::{Arc, OnceLock},
    task::Poll,
    thread,
    time::{Duration, Instant},
};
use tokio::net::TcpStream;

type Response = (u16, bool);
type Probe = thread::JoinHandle<Result<Response, String>>;

// Three request bytes: IP version and big-endian port. No client-supplied
// address. Bound pending channels so a stalled peer cannot block cleanup.
struct Handoff {
    request: [u8; 3],
    received: usize,
    // Drop the host descriptor before channel EOF releases the receiver.
    socket: Option<Socket>,
    channel: UnixStream,
}

pub(in crate::commands) struct Session {
    directory: tempfile::TempDir,
    listener: UnixListener,
    pending: Vec<Handoff>,
    endpoint: Option<SocketAddr>,
    rule: LocalDevPolicy,
    group: Option<Group>,
    cancel: Cancellation,
    // Retain both the requested address (possibly port zero) and actual port.
    listeners: Vec<(SocketAddr, u16)>,
    probe_client: Arc<OnceLock<u16>>,
    probe: Option<Probe>,
}

impl Session {
    pub(in crate::commands) fn prepare(
        rule: &LocalDevPolicy,
        root: &Path,
        cancel: &Cancellation,
    ) -> Result<Self, String> {
        let endpoint = if let Some(port) = rule.port() {
            // Preserve preflight and IPv4 probe semantics of fixed grants.
            let v4 = (Ipv4Addr::LOCALHOST, port).into();
            for addr in [v4, (Ipv6Addr::LOCALHOST, port).into()] {
                bind_loopback(addr).map_err(|e| {
                    format!("Cannot reserve local TCP port {port} (occupied or unavailable): {e}")
                })?;
            }
            Some(v4)
        } else {
            None
        };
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
                include_str!("sitecustomize.py"),
            )?;
            fs::write(dir.join("listen.cjs"), include_str!("listen.cjs"))?;
            fs::write(
                dir.join("claim.node"),
                include_bytes!(concat!(env!("OUT_DIR"), "/claim.node")),
            )?;
            let listener = UnixListener::bind(dir.join("claim"))?;
            listener.set_nonblocking(true)?;
            Ok((directory, listener))
        };
        let (directory, listener) = prepare()
            .map_err(|e| format!("Cannot prepare loopback socket handoff; command not run: {e}"))?;
        Ok(Self {
            directory,
            listener,
            pending: Vec::new(),
            endpoint,
            rule: rule.clone(),
            group: None,
            cancel: cancel.child(),
            listeners: Vec::new(),
            probe_client: Arc::default(),
            probe: None,
        })
    }

    pub(in crate::commands) fn profile(
        &self,
        root: &Path,
        scratch: &Path,
    ) -> Result<String, String> {
        let dir = self.directory.path();
        // Even without bind(), listen() on a fresh socket can implicitly
        // open a wildcard port. Only the host creates TCP listeners.
        let mut rules = format!(
            r#"
            (allow network-outbound (remote unix-socket (path {})))
            (deny network-inbound network-bind)"#,
            serde_json::json!(dir.join("claim")),
        );
        if self.rule.is_session() {
            // Python's start_new_session uses setsid after fork. posix_spawn
            // already supports creating a new session without this syscall.
            rules.push_str(" (allow syscall-unix (syscall-number SYS_setsid))");
            // A syscall denial would also block AF_UNIX. Narrow the network
            // exceptions to the same two directories as workspace writes.
            for directory in [root, scratch] {
                let path =
                    serde_json::to_string(directory).map_err(|_| "Sandbox paths must be UTF-8")?;
                rules.push_str(&format!(
                    " (allow network-bind network-inbound (local unix-socket (subpath {path}))) \
                      (allow network-outbound (remote unix-socket (subpath {path})))"
                ));
            }
            // File-write denials cover bind, but connecting to an existing
            // socket does not require file-read access.
            rules.push_str(&format!(
                " (deny network-outbound (remote unix-socket {}))",
                crate::commands::GIT_FILTER
            ));
            rules.push_str(r#" (allow network-outbound (remote tcp "localhost:*"))"#);
            for port in &self.rule.excluded {
                rules.push_str(&format!(
                    r#" (deny network-outbound (remote tcp "localhost:{port}"))"#
                ));
            }
        } else {
            rules.push_str(
                " (deny syscall-unix (syscall-number SYS_bind SYS_listen) (with errno EPERM))",
            );
            if matches!(self.rule.mode, Mode::Test {}) {
                let port = self.rule.port().unwrap();
                rules.push_str(&format!(
                    r#" (allow network-outbound (remote tcp "localhost:{port}"))"#
                ));
            }
        }
        Ok(rules)
    }

    pub(in crate::commands) fn configure(&self, command: &mut Command) {
        let dir = self.directory.path();
        // Node's default HTTP(S) agents and fetch opt in at process startup.
        // Seatbelt still enforces the mode and port for direct connections.
        command.env("NODE_USE_ENV_PROXY", "1");
        for key in ["NO_PROXY", "no_proxy"] {
            command.env(key, "localhost,127.0.0.1,::1,[::1]");
        }
        command.env("PYTHONPATH", dir).env(
            "NODE_OPTIONS",
            format!("--require={}/listen.cjs", dir.display()),
        );
    }

    pub(in crate::commands) fn attach(&mut self, job: &workspace::Job) {
        self.group = Some(job.group());
    }

    pub(in crate::commands) fn serving(&self) -> bool {
        matches!(self.rule.mode, Mode::Serve(_))
    }

    pub(in crate::commands) fn request_started(&self) -> bool {
        self.probe_client.get().is_some()
    }

    pub(in crate::commands) fn record_ports(&self, env: &mut crate::commands::SandboxEnvironment) {
        for (index, &(requested, actual)) in self.listeners.iter().enumerate() {
            env.listener_requests.push(requested);
            if requested.port() == 0 {
                env.assignments
                    .push((format!("listener-{index}"), actual.to_string()));
            }
        }
        if let Some(port) = self.probe_client.get() {
            env.assignments
                .push(("probe-client".into(), port.to_string()));
        }
    }

    pub(in crate::commands) fn http_endpoint(&self) -> Option<String> {
        let Mode::Serve(check) = &self.rule.mode else {
            return None;
        };
        Some(format!("http://{}{}", self.endpoint?, check.path))
    }

    fn poll_handoffs(&mut self) -> Result<(), String> {
        // Seatbelt allows this private broker path across process groups.
        match self.listener.accept() {
            Ok((mut channel, _)) => {
                if let Err(e) = channel.set_nonblocking(true) {
                    reply_error(&mut channel, &e);
                    return Err(e.to_string());
                }
                if self.pending.len() < 64 {
                    self.pending.push(Handoff {
                        request: [0; 3],
                        received: 0,
                        socket: None,
                        channel,
                    });
                } else {
                    // A bound socket can wait indefinitely for listen().
                    // Refuse excess handoffs instead of blocking bind().
                    reply_error(&mut channel, &io::Error::from_raw_os_error(libc::EMFILE));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(format!("Cannot accept socket handoff: {e}")),
        }
        let mut index = 0;
        while index < self.pending.len() {
            let handoff = &mut self.pending[index];
            match handoff.advance(&self.rule) {
                Ok(Poll::Ready(Some(address))) => {
                    self.endpoint.get_or_insert(address);
                    let [_, hi, lo] = handoff.request;
                    let requested = SocketAddr::new(address.ip(), u16::from_be_bytes([hi, lo]));
                    self.listeners.push((requested, address.port()));
                }
                Ok(Poll::Ready(None)) => {}
                Ok(Poll::Pending) => {
                    index += 1;
                    continue;
                }
                Err(e) => {
                    // Reply even when a fixed grant must also fail the job.
                    reply_error(&mut handoff.channel, &e);
                    if !self.rule.is_session() && e.kind() == io::ErrorKind::AddrInUse {
                        return Err(format!("Cannot reserve local TCP port: {e}"));
                    }
                }
            }
            self.pending.swap_remove(index);
        }
        Ok(())
    }

    pub(in crate::commands) fn poll(
        &mut self,
        leader_exited: bool,
    ) -> Result<Option<Response>, String> {
        let group = self.group.ok_or("Direct TCP requires a workspace job")?;
        if !leader_exited {
            self.poll_handoffs()?;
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
        } else if let (Mode::Serve(check), Some(address)) = (&self.rule.mode, self.endpoint) {
            let check = check.clone();
            let cancel = self.cancel.clone();
            let probe_client = self.probe_client.clone();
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
                                result = verify(group, address, check, &probe_client) =>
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

fn reply_error(channel: &mut UnixStream, error: &io::Error) {
    // The peer may have disconnected. Never wait for a stalled receiver.
    let errno = error.raw_os_error().unwrap_or(libc::EIO);
    let _ = channel.write_all(&[errno as u8]);
}

impl Handoff {
    fn advance(&mut self, rule: &LocalDevPolicy) -> io::Result<Poll<Option<SocketAddr>>> {
        let mut ack = [0];
        let buffer = if self.socket.is_some() {
            &mut ack[..]
        } else {
            &mut self.request[self.received..]
        };
        let n = match self.channel.read(buffer) {
            Ok(0) => return Ok(Poll::Ready(None)),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Poll::Pending),
            Err(e) => return Err(e),
        };
        if let Some(socket) = &self.socket {
            if ack != [1] {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            // Only the receiver knows whether a bound socket will serve.
            // Listen on our original descriptor, never a client-supplied fd.
            socket.listen(511)?;
            return Ok(Poll::Ready(socket.local_addr()?.as_socket()));
        }
        self.received += n;
        if self.received != self.request.len() {
            return Ok(Poll::Pending);
        }
        let [family, hi, lo] = self.request;
        let ip = match family {
            4 => IpAddr::V4(Ipv4Addr::LOCALHOST),
            6 => IpAddr::V6(Ipv6Addr::LOCALHOST),
            _ => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        };
        let port = u16::from_be_bytes([hi, lo]);
        if rule.port().is_some_and(|fixed| port != fixed) || rule.excluded.contains(&port) {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        for _ in 0..16 {
            let socket = bind_loopback((ip, port).into())?;
            let actual = socket.local_addr()?.as_socket().unwrap();
            if rule.excluded.contains(&actual.port()) {
                continue;
            }
            // SAFETY: both descriptors remain live through the nonblocking send.
            if !unsafe { cognix_send_socket(self.channel.as_raw_fd(), socket.as_raw_fd()) } {
                return Err(io::Error::last_os_error());
            }
            self.socket = Some(socket);
            return Ok(Poll::Pending);
        }
        Err(io::Error::from_raw_os_error(libc::EADDRNOTAVAIL))
    }
}

fn bind_loopback(mut addr: SocketAddr) -> io::Result<Socket> {
    // SO_REUSEADDR permits a specific bind alongside a wildcard listener.
    // Hold the wildcard through bind, including for OS-assigned ports.
    let wildcard = match addr {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, addr.port()).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, addr.port()).into(),
    };
    let guard = reserve(wildcard)?;
    addr.set_port(guard.local_addr()?.as_socket().unwrap().port());
    reserve(addr)
}

fn reserve(addr: SocketAddr) -> io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    Ok(socket)
}

unsafe extern "C" {
    fn cognix_send_socket(fd: i32, socket: i32) -> bool;
}

async fn verify(
    group: Group,
    address: SocketAddr,
    HttpCheck { path, expect }: HttpCheck,
    probe_client: &OnceLock<u16>,
) -> Result<Response, Box<dyn std::error::Error + Send + Sync>> {
    let stream = loop {
        match TcpStream::connect(address).await {
            Ok(stream) => break stream,
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            Err(e) => return Err(e.into()),
        }
    };
    let client = stream.local_addr()?.port();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !workspace::owns_connection(group, address, client)? {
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
        .header("Host", address.to_string())
        .header("Connection", "close")
        .body(Empty::<Bytes>::new())?;
    // A one-shot server can exit before we even read the response headers.
    // Mark only the GET on the verified stream, never a readiness attempt.
    let _ = probe_client.set(client);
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
