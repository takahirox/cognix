//! Per-search CONNECT listener. The browser owns TLS and the HTTP session.
use crate::Cancellation;
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use std::{
    fs::File,
    io::{self, Read},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{self, TcpStream},
    sync::OnceCell,
    task::JoinSet,
    time::{sleep_until, timeout},
};

pub(crate) const MAX_CONNECTIONS: usize = 16;
pub(crate) const MAX_TUNNEL_BYTES: usize = 4 * 1024 * 1024;
const MAX_HEAD: usize = 8192;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Usage {
    pub connections: AtomicUsize,
    pub bytes: AtomicUsize,
    pub limited: AtomicBool,
}

pub(super) struct Proxy {
    listener: TcpListener,
    authority: String,
    credentials: String,
    url: String,
}

impl Proxy {
    pub fn bind(authority: String) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let mut secret = [0; 24];
        File::open("/dev/urandom")?.read_exact(&mut secret)?;
        let password = URL_SAFE_NO_PAD.encode(secret);
        let credentials = format!("Basic {}", STANDARD.encode(format!("cognix:{password}")));
        let url = format!("http://cognix:{password}@{}", listener.local_addr()?);
        Ok(Self {
            listener,
            authority,
            credentials,
            url,
        })
    }

    pub fn port(&self) -> io::Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn serve(
        self,
        deadline: Instant,
        stop: &Cancellation,
        usage: Arc<Usage>,
    ) -> io::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(async {
            let listener = net::TcpListener::from_std(self.listener)?;
            let target = Arc::new(Target {
                authority: self.authority,
                credentials: self.credentials,
                addresses: OnceCell::new(),
                deadline,
                stop: stop.clone(),
                usage,
            });
            let mut workers = JoinSet::new();
            let mut accepted = 0;
            loop {
                tokio::select! {
                    biased;
                    _ = stop.wait() => break,
                    _ = sleep_until(deadline.into()) => break,
                    Some(_) = workers.join_next(), if !workers.is_empty() => {}
                    incoming = listener.accept() => {
                        let (client, _) = incoming?;
                        if accepted == MAX_CONNECTIONS {
                            target.limit();
                            break;
                        }
                        accepted += 1;
                        let target = target.clone();
                        workers.spawn(async move { let _ = target.connect(client).await; });
                    }
                }
            }
            drop(listener);
            workers.shutdown().await;
            Ok(())
        });
        // A system DNS lookup can outlive its canceled future. Its blocking
        // worker has no sockets for relaying traffic and cannot start a tunnel.
        runtime.shutdown_background();
        result
    }
}

struct Target {
    authority: String,
    credentials: String,
    addresses: OnceCell<Vec<SocketAddr>>,
    deadline: Instant,
    stop: Cancellation,
    usage: Arc<Usage>,
}

impl Target {
    fn active(&self) -> io::Result<()> {
        if self.stop.is_canceled() || Instant::now() >= self.deadline {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }

    fn limit(&self) {
        self.usage.limited.store(true, Relaxed);
        self.stop.cancel();
    }

    async fn connect(&self, mut client: TcpStream) -> io::Result<()> {
        let upstream = timeout(HANDSHAKE_TIMEOUT, async {
            if !read_connect(&mut client, &self.authority, &self.credentials).await? {
                client
                    .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
                    .await?;
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.active()?;
            let addresses = self
                .addresses
                .get_or_try_init(|| async {
                    net::lookup_host(&self.authority)
                        .await
                        .map(|resolved| resolved.take(8).collect())
                })
                .await?;
            self.active()?;
            TcpStream::connect(addresses.as_slice()).await
        })
        .await??;
        self.usage.connections.fetch_add(1, Relaxed);
        self.active()?;
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        let (client_read, client_write) = client.split();
        let (upstream_read, upstream_write) = upstream.into_split();
        tokio::try_join!(
            self.relay(client_read, upstream_write),
            self.relay(upstream_read, client_write)
        )?;
        Ok(())
    }

    async fn relay(
        &self,
        mut from: impl AsyncRead + Unpin,
        mut to: impl AsyncWrite + Unpin,
    ) -> io::Result<()> {
        let mut bytes = [0; 8192];
        loop {
            self.active()?;
            let count = from.read(&mut bytes).await?;
            if count == 0 {
                return to.shutdown().await;
            }
            self.active()?;
            if self
                .usage
                .bytes
                .fetch_update(Relaxed, Relaxed, |used| {
                    (used + count <= MAX_TUNNEL_BYTES).then_some(used + count)
                })
                .is_err()
            {
                self.limit();
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            to.write_all(&bytes[..count]).await?;
        }
    }
}

async fn read_connect(
    client: &mut TcpStream,
    authority: &str,
    credentials: &str,
) -> io::Result<bool> {
    let mut bytes = [0; MAX_HEAD];
    let mut length = 0;
    while length < bytes.len() {
        let count = client.read(&mut bytes[length..]).await?;
        if count == 0 {
            break;
        }
        length += count;
        if bytes[..length].ends_with(b"\r\n\r\n") {
            let Ok(head) = std::str::from_utf8(&bytes[..length - 4]) else {
                break;
            };
            let mut lines = head.split("\r\n");
            let mut request = lines.next().unwrap_or_default().split(' ');
            if request.next() != Some("CONNECT")
                || request.next() != Some(authority)
                || !matches!(request.next(), Some("HTTP/1.0" | "HTTP/1.1"))
                || request.next().is_some()
            {
                break;
            }
            let mut authorized = false;
            for line in lines {
                let Some((name, value)) = line.split_once(':') else {
                    return Ok(false);
                };
                if name.eq_ignore_ascii_case("proxy-authorization") {
                    if authorized || value.trim() != credentials {
                        return Ok(false);
                    }
                    authorized = true;
                }
            }
            return Ok(authorized);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpStream, thread};

    const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

    fn client(port: u16) -> TcpStream {
        let client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client
    }

    fn request(method: &str, authority: &str, credentials: &str) -> String {
        format!(
            "{method} {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Authorization: {credentials}\r\n\r\n"
        )
    }

    fn establish(port: u16, authority: &str, credentials: &str) -> TcpStream {
        let mut client = client(port);
        client
            .write_all(request("CONNECT", authority, credentials).as_bytes())
            .unwrap();
        let mut head = [0; ESTABLISHED.len()];
        client.read_exact(&mut head).unwrap();
        assert_eq!(head, ESTABLISHED);
        client
    }

    #[test]
    fn refuses_other_host_port_method_and_credentials_before_dialing() {
        let allowed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let denied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let authority = allowed.local_addr().unwrap().to_string();
        let other = denied.local_addr().unwrap().to_string();
        let hostname = format!("localhost:{}", allowed.local_addr().unwrap().port());
        let proxy = Proxy::bind(authority.clone()).unwrap();
        let credentials = proxy.credentials.clone();
        let port = proxy.port().unwrap();
        let usage = Arc::new(Usage::default());
        let stop = Cancellation::default();
        thread::scope(|scope| {
            let state = usage.clone();
            let stop_signal = &stop;
            let worker = scope.spawn(move || {
                proxy
                    .serve(Instant::now() + Duration::from_secs(3), stop_signal, state)
                    .unwrap();
            });
            for (method, target, auth) in [
                ("CONNECT", other.as_str(), credentials.as_str()),
                ("CONNECT", hostname.as_str(), credentials.as_str()),
                ("GET", authority.as_str(), credentials.as_str()),
                ("CONNECT", authority.as_str(), "Basic wrong"),
            ] {
                let mut client = client(port);
                client
                    .write_all(request(method, target, auth).as_bytes())
                    .unwrap();
                let mut response = String::new();
                client.read_to_string(&mut response).unwrap();
                assert!(response.starts_with("HTTP/1.1 403"), "{response}");
            }
            stop.cancel();
            worker.join().unwrap();
        });
        assert_eq!(usage.connections.load(Relaxed), 0);
        for server in [allowed, denied] {
            server.set_nonblocking(true).unwrap();
            assert_eq!(
                server.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn bounds_connection_attempts() {
        let allowed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let proxy = Proxy::bind(allowed.local_addr().unwrap().to_string()).unwrap();
        let port = proxy.port().unwrap();
        let usage = Arc::new(Usage::default());
        let state = usage.clone();
        let stop = Cancellation::default();
        let worker = thread::spawn(move || {
            proxy
                .serve(Instant::now() + Duration::from_secs(3), &stop, state)
                .unwrap();
        });
        for _ in 0..MAX_CONNECTIONS {
            let mut client = client(port);
            client.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
            assert!(
                io::read_to_string(client)
                    .unwrap()
                    .starts_with("HTTP/1.1 403")
            );
        }
        drop(client(port));
        worker.join().unwrap();
        assert!(usage.limited.load(Relaxed));
        assert_eq!(usage.connections.load(Relaxed), 0);
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
    }

    #[test]
    fn bounds_combined_transfer_and_closes_tunnel() {
        let allowed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let authority = allowed.local_addr().unwrap().to_string();
        let proxy = Proxy::bind(authority.clone()).unwrap();
        let port = proxy.port().unwrap();
        let credentials = proxy.credentials.clone();
        let usage = Arc::new(Usage::default());
        let state = usage.clone();
        let worker = thread::spawn(move || {
            proxy
                .serve(
                    Instant::now() + Duration::from_secs(3),
                    &Cancellation::default(),
                    state,
                )
                .unwrap();
        });
        let mut client = establish(port, &authority, &credentials);
        let (mut server, _) = allowed.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client.write_all(b"from browser").unwrap();
        let mut received = [0; 12];
        server.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"from browser");
        let sender = thread::spawn(move || {
            let _ = server.write_all(&vec![0; MAX_TUNNEL_BYTES]);
        });
        let received = io::copy(&mut client, &mut io::sink()).unwrap() as usize;
        sender.join().unwrap();
        worker.join().unwrap();
        assert!(usage.limited.load(Relaxed));
        assert!(received >= MAX_TUNNEL_BYTES - 8192 - 12);
        assert!(received + 12 <= MAX_TUNNEL_BYTES);
        assert_eq!(usage.bytes.load(Relaxed), received + 12);
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
    }

    #[test]
    fn expiry_closes_the_listener_and_both_ends_of_an_active_tunnel() {
        let allowed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let authority = allowed.local_addr().unwrap().to_string();
        let proxy = Proxy::bind(authority.clone()).unwrap();
        let port = proxy.port().unwrap();
        let credentials = proxy.credentials.clone();
        let worker = thread::spawn(move || {
            proxy
                .serve(
                    Instant::now() + Duration::from_millis(500),
                    &Cancellation::default(),
                    Arc::new(Usage::default()),
                )
                .unwrap();
        });
        let mut client = establish(port, &authority, &credentials);
        let (mut upstream, _) = allowed.accept().unwrap();
        worker.join().unwrap();
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        upstream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(upstream.read(&mut [0]).unwrap(), 0);
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
    }
}
