use super::{LocalDevPolicy, Mode};
use crate::{Cancellation, commands::workspace, network::MAX_BROKER_BODY};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use socket2::{Domain, Socket, Type};
use std::{
    collections::BTreeSet,
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    ptr, thread,
    time::{Duration, Instant},
};
use tokio::net::TcpStream;

type Response = (u16, bool);
type Probe = thread::JoinHandle<Result<Response, String>>;

pub(in crate::commands) struct Session {
    _guards: Vec<Socket>,
    addresses: BTreeSet<SocketAddr>,
    next_check: Instant,
    rule: LocalDevPolicy,
    coalition: u64,
    cancel: Cancellation,
    probe: Option<Probe>,
}

impl Session {
    pub(in crate::commands) fn prepare(
        rule: &LocalDevPolicy,
        job: &workspace::Job,
        cancel: &Cancellation,
    ) -> Result<Self, String> {
        let port = rule.port.get();
        let addresses = interfaces(port)?;
        // localhost also matches wildcard and interface binds. Hold non-listening
        // sockets with no SO_REUSEPORT through coalition drain. SO_REUSEADDR
        // permits specific binds alongside a wildcard, so guard each separately.
        let mut guards = Vec::new();
        for addr in [
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
        ]
        .into_iter()
        .chain(addresses.iter().copied())
        {
            guards.push(reserve(addr)?);
        }
        // Check both families for existing services without connecting to them.
        // Only the two loopback bindings are released for the application.
        let _v4 = reserve((Ipv4Addr::LOCALHOST, port).into())?;
        let _v6 = reserve((Ipv6Addr::LOCALHOST, port).into())?;
        if interfaces(port)? != addresses {
            return Err(
                "Network interfaces changed during direct TCP setup. Command not run".into(),
            );
        }
        Ok(Self {
            _guards: guards,
            addresses,
            next_check: Instant::now(),
            rule: rule.clone(),
            coalition: job.coalition(),
            cancel: cancel.child(),
            probe: None,
        })
    }

    pub(in crate::commands) fn serving(&self) -> bool {
        matches!(self.rule.mode, Mode::Serve { .. })
    }

    pub(in crate::commands) fn poll(&mut self) -> Result<Option<Response>, String> {
        let port = self.rule.port.get();
        if Instant::now() >= self.next_check {
            if interfaces(port)? != self.addresses {
                return Err("Network interfaces changed during direct TCP command".into());
            }
            self.next_check = Instant::now() + Duration::from_millis(25);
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
            let coalition = self.coalition;
            let cancel = self.cancel.clone();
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
                                result = verify(coalition, port, path, expect) =>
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
            "Cannot reserve local TCP port {} (occupied or unavailable); command not run: {e}",
            addr.port()
        )
    })
}

fn interfaces(port: u16) -> Result<BTreeSet<SocketAddr>, String> {
    let mut head = ptr::null_mut();
    let mut addresses = BTreeSet::new();
    // SAFETY: getifaddrs owns the list and its family-specific socket addresses
    // until the matching freeifaddrs. Preserve link-local IPv6 scope IDs.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return Err(format!(
                "Cannot enumerate local TCP addresses: {}",
                io::Error::last_os_error()
            ));
        }
        let mut item = head;
        while !item.is_null() {
            let raw = (*item).ifa_addr;
            item = (*item).ifa_next;
            if raw.is_null() {
                continue;
            }
            let addr = match (*raw).sa_family as i32 {
                libc::AF_INET => {
                    let ip = (*raw.cast::<libc::sockaddr_in>()).sin_addr.s_addr;
                    SocketAddr::from((Ipv4Addr::from(ip.to_ne_bytes()), port))
                }
                libc::AF_INET6 => {
                    let v6 = &*raw.cast::<libc::sockaddr_in6>();
                    SocketAddr::V6(SocketAddrV6::new(
                        v6.sin6_addr.s6_addr.into(),
                        port,
                        0,
                        v6.sin6_scope_id,
                    ))
                }
                _ => continue,
            };
            if addr.ip() != Ipv4Addr::LOCALHOST
                && addr.ip() != Ipv6Addr::LOCALHOST
                && !addr.ip().is_unspecified()
            {
                addresses.insert(addr);
            }
        }
        libc::freeifaddrs(head);
    }
    Ok(addresses)
}

async fn verify(
    coalition: u64,
    port: u16,
    path: String,
    expect: String,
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
