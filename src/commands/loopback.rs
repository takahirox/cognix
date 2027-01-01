//! Host-owned TCP endpoint for a single approved workspace command.
//! Seatbelt's "localhost" filter also permits wildcard binds on macOS.
//! Give project code only the corresponding private Unix socket paths.
use super::Group;
use crate::{network::Fetch, schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use socket2::{Domain, Socket, Type};
use std::{
    fs::Permissions,
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU16,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    thread,
};
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream, UnixListener, UnixStream},
    sync::oneshot,
    task::JoinSet,
};

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum Operation {
    Listen,
    Connect,
    Both,
}

#[derive(Clone, Serialize)]
pub struct LoopbackPolicy {
    argv: Vec<String>,
    address: Ipv4Addr,
    port: NonZeroU16,
    operation: Operation,
}

impl std::str::FromStr for LoopbackPolicy {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Rule {
            argv: Value,
            address: String,
            port: NonZeroU16,
            operation: String,
        }
        let rule: Rule =
            serde_json::from_str(text).map_err(|e| format!("Invalid loopback policy: {e}"))?;
        if rule.address != "127.0.0.1" {
            return Err("Loopback address must be exactly 127.0.0.1".into());
        }
        let operation = match rule.operation.as_str() {
            "listen" => Operation::Listen,
            "connect" => Operation::Connect,
            "both" => Operation::Both,
            _ => return Err("Loopback operation must be listen, connect or both".into()),
        };
        let argv = schema::argv(&rule.argv)?;
        if Fetch::from_argv(&argv)?.is_some() {
            return Err("A brokered GET cannot use a loopback grant".into());
        }
        Ok(Self {
            argv,
            address: Ipv4Addr::LOCALHOST,
            port: rule.port,
            operation,
        })
    }
}

impl LoopbackPolicy {
    pub(crate) fn program(&self) -> &str {
        &self.argv[0]
    }

    pub(crate) fn matches(&self, argv: &[String]) -> bool {
        self.argv == argv
    }

    pub(crate) fn check(
        &self,
        denied: &[String],
        ollama_port: u16,
        mut refused_ports: impl Iterator<Item = u16>,
    ) -> Result<(), String> {
        let port = self.port.get();
        if port == 11434 || port == ollama_port {
            return Err("Loopback access to the Ollama port is prohibited".into());
        }
        if !matches!(self.operation, Operation::Listen) && refused_ports.any(|p| p == port) {
            return Err(format!(
                "Loopback TCP port {port} conflicts with a previously refused request in this session"
            ));
        }
        // Raw TCP has no scheme. Either HTTP or HTTPS denial blocks the port.
        for origin in denied {
            let url = reqwest::Url::parse(origin).map_err(|_| "Invalid denied origin")?;
            if matches!(
                url.host_str(),
                Some("127.0.0.1" | "localhost" | "[::1]" | "[::ffff:7f00:1]")
            ) && url.port_or_known_default() == Some(port)
            {
                return Err(format!("Loopback TCP port {port} is explicitly denied"));
            }
        }
        Ok(())
    }

    pub(super) fn scope(&self) -> Value {
        json!({"protocol":"tcp","address":self.address,"port":self.port,"operation":self.operation})
    }

    fn endpoint(&self) -> SocketAddr {
        (self.address, self.port.get()).into()
    }
}

pub(super) struct Paths {
    _directory: tempfile::TempDir,
    listen: Option<PathBuf>,
    connect: Option<PathBuf>,
    endpoint: SocketAddr,
}

impl Paths {
    pub(super) fn new(grant: &LoopbackPolicy, root: &Path) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix(super::SOCKET_DIR_PREFIX)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/private/tmp")?;
        let private = directory.path();
        if private.starts_with(root) {
            return Err(io::Error::other(
                "Loopback sockets must be outside the project",
            ));
        }
        Ok(Self {
            listen: (!matches!(grant.operation, Operation::Connect))
                .then(|| private.join("listen")),
            connect: (!matches!(grant.operation, Operation::Listen))
                .then(|| private.join("connect")),
            endpoint: grant.endpoint(),
            _directory: directory,
        })
    }

    pub(super) fn profile(&self) -> String {
        let mut rules = String::new();
        if let Some(path) = &self.listen {
            // The host will connect here. Allow only socket creation, never
            // replacement, symlinks, or writes to the containing directory.
            let path = json!(path);
            rules.push_str(&format!(
                "(allow file-write-create (require-all (literal {path}) (vnode-type SOCKET))) (allow network-bind network-inbound (local unix-socket (path {path})))"
            ));
        }
        if let Some(path) = &self.connect {
            rules.push_str(&format!(
                " (allow network-outbound (remote unix-socket (path {})))",
                json!(path)
            ));
        }
        rules
    }

    pub(super) fn configure(&self, command: &mut Command) {
        if let Some(path) = &self.listen {
            command.env("COGNIX_LOOPBACK_LISTEN", path);
        }
        if let Some(path) = &self.connect {
            command.env("COGNIX_LOOPBACK_CONNECT", path);
        }
    }

    pub(super) fn start(&self) -> io::Result<Relay> {
        // Reserve before launching the command. SO_REUSEADDR on Darwin can
        // shadow an existing wildcard listener, so use an exclusive bind.
        let inbound = if self.listen.is_some() {
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
            socket.bind(&self.endpoint.into())?;
            socket.listen(32)?;
            socket.set_nonblocking(true)?;
            Some(std::net::TcpListener::from(socket))
        } else {
            None
        };
        let connect = self.connect.clone();
        let endpoint = self.endpoint;
        let path = self.listen.clone();
        let (owner, attached) = oneshot::channel();
        let (stop, stopped) = oneshot::channel();
        // The caller may be inside another Tokio runtime. Create and drop
        // this one on its own thread, including on socket setup failures.
        let (ready, started) = std::sync::mpsc::channel();
        let worker = thread::Builder::new().spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()?;
            runtime.block_on(async {
                let inbound = inbound.map(TcpListener::from_std).transpose()?.zip(path);
                let outbound = connect.map(UnixListener::bind).transpose()?;
                let _ = ready.send(());
                // Reserve both paths before spawn, but wait for the child's
                // group before forwarding anything on the private sockets.
                let Ok(group) = attached.await else {
                    return Ok(());
                };
                serve(inbound, outbound, endpoint, group, stopped).await
            })
        })?;
        if started.recv().is_err() {
            join(worker)?;
            return Err(io::Error::other("Loopback relay did not start"));
        }
        Ok(Relay {
            owner: Some(owner),
            stop: Some(stop),
            worker: Some(worker),
        })
    }
}

async fn serve(
    inbound: Option<(TcpListener, PathBuf)>,
    outbound: Option<UnixListener>,
    endpoint: SocketAddr,
    group: Group,
    mut stopped: oneshot::Receiver<()>,
) -> io::Result<()> {
    const MAX_STREAMS: usize = 64;
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut stopped => return Ok(()),
            Some(result) = streams.join_next() => result??,
            pair = async { inbound.as_ref().unwrap().0.accept().await },
                if inbound.is_some() && streams.len() < MAX_STREAMS => {
                let (tcp, peer) = match pair {
                    Err(e) if matches!(e.kind(), ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset) => continue,
                    other => other?,
                };
                if peer.ip().is_loopback() {
                    streams.spawn(forward_inbound(tcp, inbound.as_ref().unwrap().1.clone(), group));
                }
            }
            pair = async { outbound.as_ref().unwrap().accept().await },
                if outbound.is_some() && streams.len() < MAX_STREAMS => {
                let (local, _) = pair?;
                if !group.owns_peer(&local) {
                    continue;
                }
                streams.spawn(async move {
                    let tcp = TcpStream::connect(endpoint).await?;
                    forward(tcp, local).await
                });
            }
        }
    }
}

async fn forward_inbound(tcp: TcpStream, path: PathBuf, group: Group) -> io::Result<()> {
    // Abort unfinished accepted connections at teardown so an immediate
    // rerun can still use an exclusive bind on Darwin.
    socket2::SockRef::from(&tcp).set_linger(Some(std::time::Duration::ZERO))?;
    // The TCP listener is reserved before the command binds and listens.
    // Drop early probes, but keep invalid socket types and access errors fatal.
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.file_type().is_socket() => {
            return Err(io::Error::other("Invalid loopback server socket"));
        }
        Ok(_) => {}
    }
    match UnixStream::connect(path).await {
        Ok(local) if group.owns_peer(&local) => forward(tcp, local).await,
        Ok(_) => Ok(()),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => Ok(()),
        Err(e) if peer_disconnected(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

async fn forward(mut tcp: TcpStream, mut local: UnixStream) -> io::Result<()> {
    // A peer disconnect can surface on either leg of a "both" grant.
    match copy_bidirectional(&mut tcp, &mut local).await {
        Ok(_) => Ok(()),
        Err(e) if peer_disconnected(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

fn peer_disconnected(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
            | ErrorKind::TimedOut
    )
}

// Dropping the current-thread runtime closes every pending connection. Join
// even on launch failure so nothing outlives the command or its private paths.
pub(super) struct Relay {
    owner: Option<oneshot::Sender<Group>>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
}

impl Relay {
    pub(super) fn attach(&mut self, group: Group) {
        if let Some(owner) = self.owner.take() {
            let _ = owner.send(group);
        }
    }

    pub(super) fn finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
    }

    pub(super) fn stop(&mut self) -> io::Result<()> {
        self.owner.take();
        self.stop.take();
        if let Some(worker) = self.worker.take() {
            join(worker)?;
        }
        Ok(())
    }
}

fn join(worker: thread::JoinHandle<io::Result<()>>) -> io::Result<()> {
    worker
        .join()
        .map_err(|_| io::Error::other("Loopback worker failed"))?
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn paths() -> Paths {
        let port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let policy = json!({"argv":["pwd"],"address":"127.0.0.1","port":port,"operation":"both"})
            .to_string()
            .parse()
            .unwrap();
        Paths::new(&policy, Path::new("/project")).unwrap()
    }

    #[test]
    fn relay_paths_are_private_under_permissive_umask() {
        // Set the process-wide mask only in an isolated copy of this test.
        if std::env::var_os("COGNIX_TEST_UMASK").is_none() {
            let result = Command::new("/bin/sh")
                .args(["-c", r#"umask 000 && exec "$@""#, "sh"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("COGNIX_TEST_UMASK", "1")
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            return;
        }
        let paths = paths();
        for path in [paths.listen.unwrap(), paths.connect.unwrap()] {
            let directory = path.parent().unwrap().metadata().unwrap();
            assert_eq!(directory.permissions().mode() & 0o777, 0o700);
        }
    }

    async fn check_next_client(paths: &Paths, server: &UnixListener) -> io::Result<()> {
        let mut client = TcpStream::connect(paths.endpoint).await?;
        let (mut connection, _) = server.accept().await?;
        client.write_all(b"?").await?;
        assert_eq!(connection.read_u8().await?, b'?');
        connection.write_all(b"!").await?;
        assert_eq!(client.read_u8().await?, b'!');
        Ok(())
    }

    #[tokio::test]
    async fn early_probe_does_not_stop_listener() -> io::Result<()> {
        let paths = paths();
        let mut relay = paths.start()?;
        relay.attach(Group(unsafe { libc::getpgrp() }));
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut probe = TcpStream::connect(paths.endpoint).await?;
            assert!(matches!(
                probe.read_u8().await.unwrap_err().kind(),
                ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
            ));
            // A sandboxed client can also probe through the connect socket.
            let mut local = UnixStream::connect(paths.connect.as_ref().unwrap()).await?;
            assert_eq!(local.read(&mut [0]).await?, 0);
            let server = UnixListener::bind(paths.listen.as_ref().unwrap())?;
            check_next_client(&paths, &server).await
        })
        .await??;
        relay.stop()
    }

    #[tokio::test]
    async fn invalid_server_path_still_fails_the_relay() -> io::Result<()> {
        let paths = paths();
        std::fs::write(paths.listen.as_ref().unwrap(), b"not a socket")?;
        let mut relay = paths.start()?;
        relay.attach(Group(unsafe { libc::getpgrp() }));
        let _client = TcpStream::connect(paths.endpoint).await?;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !relay.finished() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await?;
        assert_eq!(
            relay.stop().unwrap_err().to_string(),
            "Invalid loopback server socket"
        );
        Ok(())
    }

    #[tokio::test]
    async fn client_reset_during_response_does_not_stop_listener() -> io::Result<()> {
        let paths = paths();
        let mut relay = paths.start()?;
        relay.attach(Group(unsafe { libc::getpgrp() }));
        tokio::time::timeout(Duration::from_secs(3), async {
            let server = UnixListener::bind(paths.listen.as_ref().unwrap())?;
            let mut client = TcpStream::connect(paths.endpoint).await?;
            let (mut connection, _) = server.accept().await?;
            connection.write_all(b"partial").await?;
            assert_eq!(client.read_u8().await?, b'p');
            socket2::SockRef::from(&client).set_linger(Some(Duration::ZERO))?;
            drop(client);
            // Wait until the relay has processed the reset.
            assert_eq!(connection.read(&mut [0]).await?, 0);
            check_next_client(&paths, &server).await
        })
        .await??;
        relay.stop()
    }
}
