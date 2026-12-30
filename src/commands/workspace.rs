//! macOS workspace commands run in a private session inherited from a direct child.
use super::Group;
use std::{
    fs::File,
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    os::unix::process::ExitStatusExt,
    process::{Child, Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

const PID_IDENTITY: i32 = 17;

#[repr(C)]
struct ProcessIdentity {
    _uuid: [u8; 16],
    _unique_id: u64,
    _parent_unique_id: u64,
    pid_version: u32,
    _original_parent_pid_version: u32,
    _reserved: [u64; 2],
}

type Signal = unsafe extern "C" fn(token: *mut [u32; 8], signal: i32) -> i32;

impl Group {
    // Darwin includes the unreaped leader, even after exit. Require that
    // sentinel and retry a full buffer rather than trusting a partial list.
    fn members(self) -> io::Result<Vec<i32>> {
        let mut pids = vec![0i32; 32];
        loop {
            let size = size_of_val(&pids[..])
                .try_into()
                .map_err(io::Error::other)?;
            let count = unsafe { libc::proc_listpgrppids(self.0, pids.as_mut_ptr().cast(), size) };
            if count <= 0 {
                return Err(io::Error::last_os_error());
            }
            if (count as usize) < pids.len() {
                pids.truncate(count as usize);
                if !pids.contains(&self.0) {
                    return Err(io::Error::other("Missing workspace process group leader"));
                }
                return Ok(pids);
            }
            pids.resize(pids.len() * 2, 0);
        }
    }
}

pub(super) struct Job {
    child: Child,
    signal: Signal,
    reaped: bool,
}

impl Job {
    pub(super) fn spawn(command: Command) -> Result<(File, Self), String> {
        let signal = signaling()
            .map_err(|e| format!("Cannot prepare workspace cleanup; command not run: {e}"))?;
        // spawn_isolated calls setsid before exec. The direct child retains
        // the terminal's TCC attribution while owning its own process group.
        let (reader, child) = super::spawn_captured(command)?;
        Ok((
            reader,
            Self {
                child,
                signal,
                reaped: false,
            },
        ))
    }

    pub(super) fn id(&self) -> i32 {
        self.child.id() as i32
    }

    pub(super) fn group(&self) -> Group {
        Group(self.id())
    }

    fn signal_members(&self, value: i32) -> io::Result<bool> {
        let mut sent_to_leader = false;
        let group = self.group();
        for pid in group.members()? {
            let Ok(identity) = process_identity(pid) else {
                continue;
            };
            // Check membership after reading the identity. Exit or exec can
            // invalidate the token, in which case the next pass retries.
            if group.contains(pid)
                && signal_process(self.signal, pid, identity.pid_version, value).is_ok()
                && pid == self.id()
            {
                sent_to_leader = true;
            }
        }
        Ok(sent_to_leader)
    }

    fn drained(&self) -> io::Result<bool> {
        // WNOWAIT pins the group ID until no other members can fork.
        Ok(super::command_exit(self.id())?.is_some() && self.group().members()? == [self.id()])
    }

    pub(super) fn stop(&mut self, graceful: bool) -> io::Result<(ExitStatus, bool)> {
        let mut terminated = false;
        let mut killed = false;
        if graceful {
            // Let a one-shot server finish exiting after its final write.
            let settle = Instant::now() + Duration::from_millis(50);
            while Instant::now() < settle && matches!(super::command_exit(self.id()), Ok(None)) {
                thread::sleep(Duration::from_millis(5));
            }
            terminated = self.signal_members(libc::SIGTERM).unwrap_or(false);
            let grace = Instant::now() + Duration::from_millis(250);
            while Instant::now() < grace && !matches!(self.drained(), Ok(true)) {
                thread::sleep(Duration::from_millis(5));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let drained = self.drained();
            if matches!(drained, Ok(true)) {
                let exit = self.child.wait()?;
                self.reaped = true;
                let sent = match exit.signal() {
                    Some(libc::SIGTERM) => terminated,
                    Some(libc::SIGKILL) => killed,
                    _ => false,
                };
                return Ok((exit, sent));
            }
            let signaled = self.signal_members(libc::SIGKILL);
            killed |= matches!(signaled, Ok(true));
            if Instant::now() >= deadline {
                let detail = drained.err().or_else(|| signaled.err());
                let message = "Could not verify workspace process group stopped";
                return Err(io::Error::other(match detail {
                    Some(error) => format!("{message}: {error}"),
                    None => message.into(),
                }));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // Emergency cleanup on unwind or failed enumeration. Only target
        // the private group while we still own its unreaped leader.
        if !self.reaped && super::command_exit(self.id()).is_ok() {
            unsafe { libc::kill(-self.id(), libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }
}

fn signaling() -> io::Result<Signal> {
    // Older macOS versions lack PID-version signaling. Leave the other
    // command profiles usable and refuse this one before running anything.
    let symbol =
        unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"proc_signal_with_audittoken".as_ptr()) };
    if symbol.is_null() {
        return Err(io::Error::other(
            "macOS lacks identity-bound process signaling",
        ));
    }
    let signal = unsafe { std::mem::transmute::<*mut libc::c_void, Signal>(symbol) };
    process_identity(std::process::id() as i32)?;
    Ok(signal)
}

fn process_identity(pid: i32) -> io::Result<ProcessIdentity> {
    let mut info = std::mem::MaybeUninit::<ProcessIdentity>::uninit();
    let size = size_of::<ProcessIdentity>() as i32;
    let bytes = unsafe { libc::proc_pidinfo(pid, PID_IDENTITY, 0, info.as_mut_ptr().cast(), size) };
    if bytes != size {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

fn signal_process(signal: Signal, pid: i32, version: u32, value: i32) -> io::Result<()> {
    // XNU validates both PID and version atomically before signaling.
    let mut token = [0, 0, 0, 0, 0, pid as u32, 0, version];
    let error = unsafe { signal(&mut token, value) };
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error))
    }
}

unsafe extern "C" {
    fn cognix_tcp_listener(pid: i32, fd: i32, port: *mut u16) -> i32;
    fn cognix_connected_tcp(
        pid: i32,
        fd: i32,
        local: u16,
        remote: u16,
        client: bool,
        ipv6: bool,
    ) -> bool;
}

// Discovery only selects a candidate. The accepted connection must still
// pass owns_connection before we send a request.
pub(super) fn loopback_listener(group: Group) -> io::Result<Option<SocketAddr>> {
    find_socket(Some(group), group.0, |pid, fd| {
        let mut port = 0;
        // SAFETY: the SDK helper writes at most one port into a live u16.
        match unsafe { cognix_tcp_listener(pid, fd, &mut port) } {
            libc::AF_INET => Some((Ipv4Addr::LOCALHOST, port).into()),
            libc::AF_INET6 => Some((Ipv6Addr::LOCALHOST, port).into()),
            _ => None,
        }
    })
}

// Check the server end of this particular connection before writing any HTTP
// bytes. Checking a listening PID alone would race port reuse or SO_REUSEPORT.
pub(super) fn owns_connection(group: Group, server: SocketAddr, client: u16) -> io::Result<bool> {
    owns_tcp(
        Some(group),
        0,
        server.port(),
        client,
        false,
        server.is_ipv6(),
    )
}

// A read-only child cannot fork and remains unreaped throughout the check.
// Workspace commands may open a connection from any member of their group.
pub(super) fn owns_tcp_client(
    group: Option<Group>,
    leader: i32,
    peer: SocketAddr,
    remote: u16,
) -> io::Result<bool> {
    // cognix_connected_tcp checks both addresses against INADDR_LOOPBACK.
    // Another loopback address can share the same pair of ports.
    if peer.ip() != Ipv4Addr::LOCALHOST {
        return Ok(false);
    }
    owns_tcp(group, leader, peer.port(), remote, true, false)
}

fn owns_tcp(
    group: Option<Group>,
    leader: i32,
    local: u16,
    remote: u16,
    client: bool,
    ipv6: bool,
) -> io::Result<bool> {
    Ok(find_socket(group, leader, |pid, fd| {
        // SAFETY: the SDK helper accepts only integer identifiers and
        // returns false for closed descriptors and incomplete results.
        unsafe { cognix_connected_tcp(pid, fd, local, remote, client, ipv6) }.then_some(())
    })?
    .is_some())
}

fn find_socket<T>(
    group: Option<Group>,
    leader: i32,
    inspect: impl Fn(i32, i32) -> Option<T>,
) -> io::Result<Option<T>> {
    let processes = match group {
        Some(group) => group.members()?,
        None => vec![leader],
    };
    for pid in processes {
        let Ok(mut fds) = super::descriptor_buffer(pid) else {
            continue;
        };
        let size = size_of_val(&fds[..]) as i32;
        if size == 0 {
            continue;
        }
        // SAFETY: the buffer is live and sized for the requested descriptor list.
        let bytes = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size)
        };
        if bytes <= 0 || bytes > size {
            continue;
        }
        for fd in &fds[..bytes as usize / size_of::<libc::proc_fdinfo>()] {
            if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
                continue;
            }
            if let Some(found) = inspect(pid, fd.proc_fd) {
                if group.is_none_or(|group| group.contains(pid)) {
                    return Ok(Some(found));
                }
            }
        }
    }
    Ok(None)
}

#[test]
fn only_client_checks_accept_a_write_shutdown_socket() {
    use std::net::{Shutdown, TcpListener, TcpStream};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).unwrap();
    // Order the FIN before inspection regardless of proxy scheduling.
    client.shutdown(Shutdown::Write).unwrap();
    let (_stream, peer) = listener.accept().unwrap();
    let pid = std::process::id() as i32;
    assert!(owns_tcp_client(None, pid, peer, addr.port()).unwrap());
    assert!(!owns_tcp(None, pid, peer.port(), addr.port(), false, false).unwrap());
}

#[test]
fn matching_ports_do_not_authorize_a_different_loopback_peer() {
    use std::net::{TcpListener, TcpStream};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _client = TcpStream::connect(addr).unwrap();
    let (_stream, peer) = listener.accept().unwrap();
    let pid = std::process::id() as i32;
    assert!(owns_tcp_client(None, pid, peer, addr.port()).unwrap());
    let other = SocketAddr::from(([127, 0, 0, 2], peer.port()));
    assert!(!owns_tcp_client(None, pid, other, addr.port()).unwrap());
}
