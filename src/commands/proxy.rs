//! Command-owned HTTP proxy and optional fixed TCP relay. All upstream sockets
//! pass the same decision point. No TLS interception or request logging.
use super::workspace;
use crate::Cancellation;
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    client, header, server,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use socket2::{Domain, Socket, Type};
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, broadcast, mpsc},
    time::timeout,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Destination {
    pub host: String,
    pub port: u16,
}

impl Destination {
    pub fn parse(text: &str, default: Option<u16>) -> Result<Self, &'static str> {
        const INVALID: &str = "Expected host:port without credentials, paths or queries";
        let authority = text
            .parse::<hyper::http::uri::Authority>()
            .map_err(|_| INVALID)?;
        let host = authority.host();
        let port = if host.len() == text.len() {
            default.ok_or(INVALID)?
        } else {
            authority.port_u16().ok_or(INVALID)?
        };
        if port == 0
            || text.contains('@')
            || host.ends_with('.')
            || host.len() > 253
            || host
                .split('.')
                .any(|label| label.is_empty() || label.len() > 63)
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        {
            return Err(INVALID);
        }
        // Use the same canonical host spelling as the fixed GET policy, including
        // alternate numeric IPv4 spellings and IPv6 literals.
        let url = reqwest::Url::parse(&format!("http://{host}/")).map_err(|_| INVALID)?;
        let host = url.host_str().ok_or(INVALID)?.to_owned();
        Ok(Self { host, port })
    }

    pub fn from_url(url: &str) -> Option<Self> {
        let url = reqwest::Url::parse(url).ok()?;
        Some(Self {
            host: url.host_str()?.to_owned(),
            port: url.port_or_known_default()?,
        })
    }

    fn name(&self) -> &str {
        self.host.trim_matches(['[', ']'])
    }

    fn restricted(&self) -> bool {
        self.name().parse::<IpAddr>().is_ok_and(|ip| !public(ip))
            || !self.host.contains('.') && !self.host.contains(':')
            || self.host.ends_with(".localhost")
            || self.host.ends_with(".local")
    }
}

// Permit global unicast only. Reject mapped, translation, special-use,
// documentation and transition ranges as well as private and local addresses.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            matches!(ip.segments()[0], 0x2000..=0x3fff)
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002 | 0x3fff, ..]
                )
        }
    }
}

fn local_address(ip: IpAddr) -> io::Result<bool> {
    let mut head = std::ptr::null_mut();
    // SAFETY: getifaddrs owns the linked list until freeifaddrs. Only read
    // non-null addresses with the matching address family.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut entry = head;
        let mut found = false;
        while !entry.is_null() {
            let addr = (*entry).ifa_addr;
            if !addr.is_null() {
                found |= match (i32::from((*addr).sa_family), ip) {
                    (libc::AF_INET, IpAddr::V4(v)) => {
                        (*addr.cast::<libc::sockaddr_in>())
                            .sin_addr
                            .s_addr
                            .to_ne_bytes()
                            == v.octets()
                    }
                    (libc::AF_INET6, IpAddr::V6(v)) => {
                        (*addr.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr == v.octets()
                    }
                    _ => false,
                };
            }
            entry = (*entry).ifa_next;
        }
        libc::freeifaddrs(head);
        Ok(found)
    }
}

// Retain raw answers from authorized lookups for refusal comparisons only.
// They never supply a connection target or bypass a fresh DNS check.
#[derive(Clone, Default)]
pub(crate) struct KnownAddresses(Arc<Mutex<HashMap<String, HashSet<IpAddr>>>>);

impl KnownAddresses {
    fn remember(&self, dest: &Destination, addresses: &[SocketAddr]) {
        // Even an ineligible mixed answer identifies potential aliases.
        self.0
            .lock()
            .unwrap()
            .entry(dest.host.clone())
            .or_default()
            .extend(addresses.iter().map(SocketAddr::ip));
    }

    fn vet(&self, dest: &Destination, addresses: &[SocketAddr]) -> Result<(), Failure> {
        self.remember(dest, addresses);
        validate_addresses(addresses)
    }

    fn overlaps(
        &self,
        blocked: &HashSet<Destination>,
        port: u16,
        addresses: &[SocketAddr],
    ) -> bool {
        let known = self.0.lock().unwrap();
        blocked.iter().filter(|d| d.port == port).any(|d| {
            let literal = d.name().parse::<IpAddr>().ok();
            let observed = known.get(&d.host);
            addresses.iter().any(|addr| {
                literal == Some(addr.ip()) || observed.is_some_and(|ips| ips.contains(&addr.ip()))
            })
        })
    }
}

pub(crate) type Decision = Result<(), &'static str>;
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Transport {
    Proxy,
    TcpRelay,
}
pub(crate) struct Event(pub Destination, pub Transport);

pub(crate) struct Policy {
    pub connections: Arc<Mutex<crate::runtime::Connections>>,
    pub addresses: KnownAddresses,
    #[cfg(test)]
    pub lookups: Arc<Mutex<Vec<Destination>>>,
    pub events: mpsc::Sender<Event>,
    pub lifetime: Cancellation,
    pub ollama: u16,
    #[cfg(test)]
    pub fixtures: HashMap<Destination, SocketAddr>,
}

type Failure = (StatusCode, &'static str);
const PRIVATE: &str =
    "Only public destinations are supported. Use a host local-development rule for loopback.";
pub(crate) const BLOCKED: &str =
    "Destination explicitly denied or conflicts with a prior refusal (tunnels hide URL paths)";
const UPSTREAM: Failure = (StatusCode::BAD_GATEWAY, "Upstream connection failed");
const STOPPED: Failure = (StatusCode::SERVICE_UNAVAILABLE, "Command stopped");
const TIMEOUT: Failure = (
    StatusCode::GATEWAY_TIMEOUT,
    "Upstream lookup or connection timed out",
);

fn validate_addresses(addresses: &[SocketAddr]) -> Result<(), Failure> {
    if addresses.is_empty() {
        return Err((StatusCode::BAD_GATEWAY, "DNS returned no addresses"));
    }
    for addr in addresses {
        if !public(addr.ip()) || local_address(addr.ip()).map_err(|_| UPSTREAM)? {
            return Err((StatusCode::FORBIDDEN, PRIVATE));
        }
    }
    Ok(())
}

impl Policy {
    fn report(&self, dest: Option<&Destination>, transport: Transport, error: Failure) {
        let mut connections = self.connections.lock().unwrap();
        if error == STOPPED {
            connections.stopped(dest, transport, error.1);
        } else {
            connections.failure(dest, transport, error.1, error.0 == StatusCode::FORBIDDEN);
        }
    }

    async fn open(&self, dest: &Destination, transport: Transport) -> Result<TcpStream, Failure> {
        let port = dest.port;
        let refusal = if port == self.ollama || port == 11434 {
            Some("Ollama ports are protected")
        } else if dest.restricted() {
            Some(PRIVATE)
        } else {
            None
        };
        if let Some(reason) = refusal {
            return Err((StatusCode::FORBIDDEN, reason));
        }
        self.decision(dest, transport).await?;
        timeout(Duration::from_secs(15), self.connect(dest))
            .await
            .unwrap_or(Err(TIMEOUT))
    }

    pub(crate) async fn decision(
        &self,
        dest: &Destination,
        transport: Transport,
    ) -> Result<(), Failure> {
        let mut permit: Option<mpsc::Permit<'_, Event>> = None;
        let mut answer = loop {
            {
                let mut connections = self.connections.lock().unwrap();
                if let Some(decision) = connections.known(dest, transport) {
                    return decision.map_err(|reason| (StatusCode::FORBIDDEN, reason));
                }
                if let Some(reply) = connections.pending.get(dest) {
                    // Another request may have queued the review while we waited.
                    drop(permit);
                    break reply.subscribe();
                }
                if let Some(permit) = permit {
                    let (reply, answer) = broadcast::channel(1);
                    connections.pending.insert(dest.clone(), reply);
                    permit.send(Event(dest.clone(), transport));
                    break answer;
                }
            }
            // Reserve outside the lock, then recheck before registering a new
            // review so cancellation cannot strand waiters without an event.
            permit = Some(self.events.reserve().await.map_err(|_| UPSTREAM)?);
        };
        answer
            .recv()
            .await
            .map_err(|_| {
                if self.lifetime.is_canceled() {
                    STOPPED
                } else {
                    UPSTREAM
                }
            })?
            .map_err(|reason| (StatusCode::FORBIDDEN, reason))
    }

    async fn resolve(&self, dest: &Destination) -> Result<Vec<SocketAddr>, Failure> {
        const DNS: Failure = (StatusCode::BAD_GATEWAY, "DNS resolution failed");
        // Fixture runs replace public DNS with an explicit loopback routing
        // table. Unknown names cannot escape to a real resolver or service.
        #[cfg(test)]
        if !self.fixtures.is_empty() {
            self.lookups.lock().unwrap().push(dest.clone());
            let addr = *self.fixtures.get(dest).ok_or(DNS)?;
            self.addresses.remember(dest, &[addr]);
            return Ok(vec![addr]);
        }
        let addresses: Vec<_> = tokio::net::lookup_host((dest.name(), dest.port))
            .await
            .map_err(|_| DNS)?
            .collect();
        self.addresses.vet(dest, &addresses)?;
        Ok(addresses)
    }

    async fn connect(&self, dest: &Destination) -> Result<TcpStream, Failure> {
        let addresses = self.resolve(dest).await?;
        // Check the live deny list after DNS, including refusals made while
        // the lookup ran. Never issue a query for a refused name.
        if self.addresses.overlaps(
            &self.connections.lock().unwrap().blocked,
            dest.port,
            &addresses,
        ) {
            return Err((StatusCode::FORBIDDEN, BLOCKED));
        }
        if self.lifetime.is_canceled() {
            return Err(STOPPED);
        }
        // Connect to the vetted numeric answers, never a second name lookup.
        TcpStream::connect(addresses.as_slice())
            .await
            .map_err(|_| UPSTREAM)
    }

    async fn forward(
        &self,
        dest: &Destination,
        transport: Transport,
        mut client: impl AsyncRead + AsyncWrite + Unpin,
        mut upstream: TcpStream,
    ) {
        // The worker drops pending transfers when the command ends. Only that
        // cancellation is incidental. A completed I/O error remains a failure
        // even if shutdown races with reporting it.
        struct Transfer<'a> {
            policy: &'a Policy,
            dest: &'a Destination,
            transport: Transport,
            pending: bool,
        }
        impl Drop for Transfer<'_> {
            fn drop(&mut self) {
                if self.pending && self.policy.lifetime.is_canceled() {
                    self.policy.connections.lock().unwrap().stopped(
                        Some(self.dest),
                        self.transport,
                        "Command stopped with an open TCP stream",
                    );
                }
            }
        }
        let mut transfer = Transfer {
            policy: self,
            dest,
            transport,
            pending: true,
        };
        // A socket wakeup can run before the worker processes its shutdown
        // notification. Don't resume I/O on a stream already being torn down.
        let mut copy = std::pin::pin!(copy_bidirectional(&mut client, &mut upstream));
        let Some(result) = std::future::poll_fn(|cx| {
            if self.lifetime.is_canceled() {
                return std::task::Poll::Ready(None);
            }
            copy.as_mut().poll(cx).map(Some)
        })
        .await
        else {
            return;
        };
        transfer.pending = false;
        if result.is_err() {
            let reason = match transport {
                Transport::Proxy => "TCP tunnel interrupted",
                Transport::TcpRelay => "TCP relay interrupted",
            };
            self.report(Some(dest), transport, (StatusCode::BAD_GATEWAY, reason));
        }
    }
}

type Body = UnsyncBoxBody<Bytes, hyper::Error>;

fn body(bytes: &'static [u8]) -> Body {
    Full::new(Bytes::from_static(bytes))
        .map_err(|never| match never {})
        .boxed_unsync()
}

async fn request(
    mut req: Request<Incoming>,
    policy: Arc<Policy>,
    slot: Arc<OwnedSemaphorePermit>,
) -> Result<Response<Body>, Infallible> {
    let tunnel = req.method() == Method::CONNECT;
    let uri = req.uri();
    let dest = uri
        .authority()
        .filter(|_| {
            if tunnel {
                uri.scheme().is_none() && uri.path_and_query().is_none()
            } else {
                uri.scheme_str() == Some("http")
            }
        })
        .and_then(|a| Destination::parse(a.as_str(), (!tunnel).then_some(80)).ok());
    let result = async {
        let Some(target) = dest.as_ref() else {
            return Err((
                StatusCode::BAD_REQUEST,
                "Use an absolute HTTP URI or CONNECT host:port",
            ));
        };
        let upstream = policy.open(target, Transport::Proxy).await?;
        if tunnel {
            let upgrade = hyper::upgrade::on(&mut req);
            let policy = policy.clone();
            let target = target.clone();
            tokio::spawn(async move {
                let _slot = slot;
                if let Ok(client) = upgrade.await {
                    policy
                        .forward(&target, Transport::Proxy, TokioIo::new(client), upstream)
                        .await;
                }
            });
            return Ok(Response::new(body(b"")));
        }

        // Each absolute-form HTTP request gets its own routing decision. Never
        // forward proxy credentials or let a second Host choose the origin.
        let host = req
            .uri()
            .authority()
            .unwrap()
            .as_str()
            .parse()
            .map_err(|_| UPSTREAM)?;
        *req.uri_mut() = Uri::builder()
            .path_and_query(req.uri().path_and_query().map_or("/", |p| p.as_str()))
            .build()
            .map_err(|_| UPSTREAM)?;
        let headers = req.headers_mut();
        headers.insert(header::HOST, host);
        headers.remove(header::PROXY_AUTHORIZATION);
        headers.remove("proxy-connection");
        headers.remove(header::UPGRADE);
        headers.insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
        let (mut sender, connection) = client::conn::http1::handshake(TokioIo::new(upstream))
            .await
            .map_err(|_| UPSTREAM)?;
        tokio::spawn(connection);
        let res = sender
            .send_request(req)
            .await
            .map_err(|_| (StatusCode::BAD_GATEWAY, "Upstream HTTP exchange failed"))?;
        Ok(res.map(BodyExt::boxed_unsync))
    }
    .await;
    match result {
        Ok(res) => Ok(res),
        Err(error) => {
            policy.report(dest.as_ref(), Transport::Proxy, error);
            let mut res = Response::new(body(error.1.as_bytes()));
            *res.status_mut() = error.0;
            Ok(res)
        }
    }
}

// Seatbelt accepts "localhost", not an IPv4 literal. Reserve both families
// before launch, including the wildcard addresses, and keep them through reap.
// Only the IPv4 loopback socket listens. No sandbox bind permission is added.
struct Endpoint {
    listener: Arc<TcpListener>,
    port: u16,
    _guards: [Socket; 3],
}

impl Endpoint {
    fn bind(local_dev_port: Option<u16>) -> io::Result<Self> {
        fn reserve(addr: SocketAddr, specific: bool) -> io::Result<Socket> {
            let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
            if addr.is_ipv6() {
                socket.set_only_v6(true)?;
            }
            socket.set_reuse_address(specific)?;
            socket.bind(&addr.into())?;
            Ok(socket)
        }
        for _ in 0..16 {
            let wildcard = reserve((Ipv4Addr::UNSPECIFIED, 0).into(), false)?;
            let port = wildcard.local_addr()?.as_socket().unwrap().port();
            // The local server claims its port later, during startup.
            if Some(port) == local_dev_port {
                continue;
            }
            let v6 = match reserve((Ipv6Addr::UNSPECIFIED, port).into(), false) {
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
                result => result?,
            };
            let local = match reserve((Ipv6Addr::LOCALHOST, port).into(), true) {
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
                result => result?,
            };
            let listener = reserve((Ipv4Addr::LOCALHOST, port).into(), true)?;
            listener.listen(128)?;
            listener.set_nonblocking(true)?;
            return Ok(Self {
                listener: Arc::new(TcpListener::from_std(listener.into())?),
                port,
                _guards: [wildcard, v6, local],
            });
        }
        Err(io::Error::other("Cannot reserve private proxy port"))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Owner {
    pub coalition: Option<u64>,
    pub pid: i32,
}

async fn serve(
    listener: Arc<TcpListener>,
    owner: Owner,
    policy: Arc<Policy>,
    relay: Option<Destination>,
) -> io::Result<()> {
    let port = listener.local_addr()?.port();
    let slots = Arc::new(tokio::sync::Semaphore::new(128));
    loop {
        let permit = slots.clone().acquire_owned().await.unwrap();
        let (stream, peer) = listener.accept().await?;
        // Match the *client* end of this connected four-tuple, before even
        // parsing a request. A local process knowing the port has no grant.
        if !workspace::owns_tcp_client(owner.coalition, owner.pid, peer, port).unwrap_or(false) {
            continue;
        }
        let policy = policy.clone();
        let relay = relay.clone();
        tokio::spawn(async move {
            let slot = Arc::new(permit);
            if let Some(dest) = relay {
                match policy.open(&dest, Transport::TcpRelay).await {
                    Ok(upstream) => {
                        policy
                            .forward(&dest, Transport::TcpRelay, stream, upstream)
                            .await;
                    }
                    Err(error) => policy.report(Some(&dest), Transport::TcpRelay, error),
                }
            } else {
                let service = service_fn(move |req| request(req, policy.clone(), slot.clone()));
                let _ = server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            }
        });
    }
}

pub(crate) struct Session {
    proxy: Endpoint,
    relay: Option<Endpoint>,
    owner: tokio::sync::watch::Sender<Option<Owner>>,
    shutdown: Arc<tokio::sync::Notify>,
    lifetime: Cancellation,
    worker: Option<thread::JoinHandle<()>>,
}

impl Session {
    fn bind(
        with_relay: bool,
        local_dev_port: Option<u16>,
    ) -> io::Result<(tokio::runtime::Runtime, Endpoint, Option<Endpoint>)> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let entered = runtime.enter();
        let proxy = Endpoint::bind(local_dev_port)?;
        let relay = with_relay
            .then(|| Endpoint::bind(local_dev_port))
            .transpose()?;
        drop(entered);
        Ok((runtime, proxy, relay))
    }

    pub fn new(
        policy: Policy,
        relay: Option<Destination>,
        local_dev_port: Option<u16>,
    ) -> io::Result<Self> {
        let lifetime = policy.lifetime.clone();
        let (owner, mut ready) = tokio::sync::watch::channel(None);
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let done = shutdown.clone();
        let stop = lifetime.clone();
        // Build and drop the runtime only on the worker. The caller may be in
        // an async context, including when thread creation or binding fails.
        let (bound, endpoints) = std::sync::mpsc::sync_channel(1);
        let worker = thread::Builder::new().spawn(move || {
            let (runtime, proxy, endpoint) = match Self::bind(relay.is_some(), local_dev_port) {
                Ok(setup) => setup,
                Err(error) => {
                    let _ = bound.send(Err(error));
                    return;
                }
            };
            // The session keeps the same sockets reserved through reap even
            // if serving stops earlier.
            let primary = proxy.listener.clone();
            let secondary = endpoint.as_ref().map(|e| e.listener.clone());
            if bound.send(Ok((proxy, endpoint))).is_err() {
                return;
            }
            let policy = Arc::new(policy);
            runtime.block_on(async {
                tokio::select! {
                    _ = done.notified() => return,
                    _ = ready.changed() => (),
                }
                let Some(owner) = *ready.borrow() else { return };
                let raw = async {
                    match secondary {
                        Some(listener) => serve(listener, owner, policy.clone(), relay).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = done.notified() => return,
                    _ = stop.wait() => return,
                    _ = serve(primary,owner,policy.clone(),None) => (),
                    _ = raw => (),
                }
                policy.report(
                    None,
                    Transport::Proxy,
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Command proxy listener failed",
                    ),
                );
            });
            // A system resolver may still be finishing. It cannot open a
            // connection after this runtime drops the awaiting tasks.
            runtime.shutdown_background();
        })?;
        let (proxy, endpoint) = endpoints
            .recv()
            .map_err(|_| io::Error::other("Proxy worker stopped during setup"))??;
        Ok(Self {
            proxy,
            relay: endpoint,
            owner,
            lifetime,
            shutdown,
            worker: Some(worker),
        })
    }

    #[cfg(test)]
    pub(crate) fn listener(&self) -> std::sync::Weak<TcpListener> {
        Arc::downgrade(&self.proxy.listener)
    }

    pub(super) fn profile(&self) -> String {
        // Native TLS clients use SecTrust to validate the server chain.
        let mut profile =
            String::from(r#"(allow mach-lookup (global-name "com.apple.trustd.agent"))"#);
        profile.extend(
            std::iter::once(&self.proxy)
                .chain(&self.relay)
                .map(|endpoint| {
                    format!(
                        r#" (allow network-outbound (remote tcp "localhost:{}"))"#,
                        endpoint.port
                    )
                }),
        );
        profile
    }

    pub(super) fn configure(&self, command: &mut Command) {
        let url = format!("http://127.0.0.1:{}", self.proxy.port);
        for key in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            command.env(key, &url);
        }
        if let Some(endpoint) = &self.relay {
            command.env("COGNIX_TCP_PORT", endpoint.port.to_string());
        }
    }

    pub(super) fn attach(&self, owner: Owner) {
        let _ = self.owner.send(Some(owner));
    }

    pub(super) fn stop(&self) {
        self.lifetime.cancel();
        self.shutdown.notify_one();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_matches_fixed_get_policy_and_requires_unambiguous_routing() {
        for bad in [
            "user:pass@registry.test:80",
            "registry.test.:80",
            "registry.test:0",
            "host",
            "a.test:99999",
            "a.test:80/x",
            "a.test:80?secret",
        ] {
            assert!(Destination::parse(bad, None).is_err(), "{bad}");
        }
        assert_eq!(
            Destination::parse("REGISTRY.test:443", None).unwrap(),
            Destination::from_url("https://registry.test/path").unwrap()
        );
        for host in [
            "localhost",
            "127.1",
            "0x7f000001",
            "[::ffff:127.0.0.1]",
            "[::1]",
            "printer.local",
        ] {
            assert!(
                Destination::parse(host, Some(80)).unwrap().restricted(),
                "{host}"
            );
        }
    }

    #[test]
    fn mixed_dns_answer_still_blocks_public_aliases_after_refusal() {
        let known = KnownAddresses::default();
        let denied = Destination::parse("refused.test:443", None).unwrap();
        let public: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let private = "10.0.0.1:443".parse().unwrap();
        assert_eq!(
            known.vet(&denied, &[public, private]),
            Err((StatusCode::FORBIDDEN, PRIVATE))
        );
        let blocked = HashSet::from([denied]);
        assert!(known.overlaps(&blocked, 443, &[public]));
        assert!(!known.overlaps(&blocked, 80, &[public]));
        assert!(!known.overlaps(&blocked, 443, &["93.184.216.35:443".parse().unwrap()]));
        let literal = Destination::parse("93.184.216.34:443", None).unwrap();
        assert!(known.overlaps(&HashSet::from([literal]), 443, &[public]));
    }

    #[test]
    fn revalidate_every_dns_answer_including_mixed_and_rebound_addresses() {
        let public = "93.184.216.34:443".parse().unwrap();
        validate_addresses(&[public]).unwrap();
        for addr in [
            "169.254.169.254:443",
            "0.0.0.0:443",
            "10.0.0.1:443",
            "192.168.0.1:443",
            "100.64.0.1:443",
            "127.0.0.1:443",
            "[fd00::1]:443",
            "[fe80::1]:443",
            "[::ffff:7f00:1]:443",
            "[64:ff9b::a00:1]:443",
        ] {
            let forbidden = addr.parse().unwrap();
            assert_eq!(
                validate_addresses(&[public, forbidden]),
                Err((StatusCode::FORBIDDEN, PRIVATE))
            );
            assert_eq!(
                validate_addresses(&[forbidden]),
                Err((StatusCode::FORBIDDEN, PRIVATE))
            );
        }
        assert_eq!(
            validate_addresses(&[]).unwrap_err().0,
            StatusCode::BAD_GATEWAY
        );
    }
}
