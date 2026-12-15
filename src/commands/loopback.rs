//! Host-owned TCP endpoint for a single approved workspace command.
//! Seatbelt's "localhost" filter also permits wildcard binds on macOS.
//! Give project code only the corresponding private Unix socket paths.
use crate::{network::Fetch, schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use socket2::{Domain, Socket, Type};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU16,
    os::unix::fs::FileTypeExt,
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
        super::resolve_executable(&argv[0])?;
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
    pub(crate) fn matches(&self, argv: &[String]) -> bool {
        self.argv == argv
    }

    pub(crate) fn check(&self, denied: &[String], ollama_port: u16) -> Result<(), String> {
        let port = self.port.get();
        if port == 11434 || port == ollama_port {
            return Err("Loopback access to the Ollama port is prohibited".into());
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
            .prefix("cognix-tcp-")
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
                serve(inbound, outbound, endpoint, stopped).await
            })
        })?;
        if started.recv().is_err() {
            join(worker)?;
            return Err(io::Error::other("Loopback relay did not start"));
        }
        Ok(Relay {
            stop: Some(stop),
            worker: Some(worker),
        })
    }
}

async fn serve(
    inbound: Option<(TcpListener, PathBuf)>,
    outbound: Option<UnixListener>,
    endpoint: SocketAddr,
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
                let (tcp, peer) = pair?;
                if peer.ip().is_loopback() {
                    streams.spawn(forward_inbound(tcp, inbound.as_ref().unwrap().1.clone()));
                }
            }
            pair = async { outbound.as_ref().unwrap().accept().await },
                if outbound.is_some() && streams.len() < MAX_STREAMS => {
                let (mut local, _) = pair?;
                streams.spawn(async move {
                    let mut tcp = TcpStream::connect(endpoint).await?;
                    copy_bidirectional(&mut local, &mut tcp).await?;
                    Ok(())
                });
            }
        }
    }
}

async fn forward_inbound(mut tcp: TcpStream, path: PathBuf) -> io::Result<()> {
    // Abort unfinished accepted connections at teardown so an immediate
    // rerun can still use an exclusive bind on Darwin.
    socket2::SockRef::from(&tcp).set_linger(Some(std::time::Duration::ZERO))?;
    if !path.symlink_metadata()?.file_type().is_socket() {
        return Err(io::Error::other("Invalid loopback server socket"));
    }
    let mut local = UnixStream::connect(path).await?;
    copy_bidirectional(&mut tcp, &mut local).await?;
    Ok(())
}

// Dropping the current-thread runtime closes every pending connection. Join
// even on launch failure so nothing outlives the command or its private paths.
pub(super) struct Relay {
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<io::Result<()>>>,
}

impl Relay {
    pub(super) fn finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
    }

    pub(super) fn stop(&mut self) -> io::Result<()> {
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
