//! Exact argv policy and macOS Seatbelt isolation. Never retry unsandboxed.
use crate::{
    Cancellation,
    action::{ActionPlan, SandboxMode, unexecuted},
    documentation,
    network::{
        BrokerResponse, CURL, Fetch, MAX_BROKER_BODY, MAX_BROKER_HEADERS, MAX_BROKER_OUTPUT,
        response_head,
    },
    schema,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
mod workspace;

#[cfg(test)]
thread_local! {
    pub(crate) static INTERRUPT_AT: std::cell::RefCell<Option<(&'static str,Cancellation)>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn boundary(phase: &str) {
    INTERRUPT_AT.with(|point| {
        if let Some((selected, cancel)) = &*point.borrow() {
            if *selected == phase {
                cancel.cancel();
            }
        }
    });
}

pub const RUNTIME_DIRS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/System",
    "/Library/Apple",
    "/Library/Frameworks",
    COMMAND_LINE_TOOLS,
    "/Applications/Xcode.app/Contents/Developer",
    "/opt/homebrew/Cellar",
    "/opt/homebrew/opt",
    "/opt/homebrew/lib",
    "/opt/homebrew/bin",
];
const COMMAND_PATH: &str = "/usr/bin:/bin:/opt/homebrew/bin";
const COMMAND_LINE_TOOLS: &str = "/Library/Developer/CommandLineTools";
// macOS system Ruby loads Rake, Minitest and other runtime gems from here.
const SYSTEM_RUBY_GEMS: &str = "/Library/Ruby/Gems/2.6.0";
const SYSTEM_CA_BUNDLE: &str = "/private/etc/ssl/cert.pem";

pub fn parse_command(text: &str) -> Result<Vec<String>, String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| format!("--allow-command needs JSON argv: {e}"))?;
    let argv = schema::argv(&v)?;
    resolve_executable(&argv[0]).map_err(|e| format!("--allow-command: {e}"))?;
    Ok(argv)
}

fn resolve_executable(program: &str) -> Result<(PathBuf, PathBuf, fs::Metadata), &'static str> {
    let path = Path::new(program);
    if path.is_absolute() {
        return installed_executable(path)
            .map(|(canonical, metadata)| (path.to_owned(), canonical, metadata))
            .ok_or("Absolute executable must resolve to a file in a documented system runtime directory");
    }
    if program.is_empty() || program.contains('/') || matches!(program, "." | "..") {
        return Err("Use a bare command name or an absolute executable path");
    }
    for dir in COMMAND_PATH.split(':') {
        let invocation = Path::new(dir).join(program);
        if let Some((canonical, metadata)) = installed_executable(&invocation) {
            return Ok((invocation, canonical, metadata));
        }
    }
    Err(
        "Command not found in /usr/bin, /bin or /opt/homebrew/bin. Use an installed command or an eligible absolute path",
    )
}

fn installed_executable(path: &Path) -> Option<(PathBuf, fs::Metadata)> {
    let canonical = path.canonicalize().ok()?;
    let metadata = canonical.symlink_metadata().ok()?;
    if metadata.is_file()
        && metadata.permissions().mode() & 0o111 != 0
        && RUNTIME_DIRS
            .iter()
            .filter_map(|s| Path::new(s).canonicalize().ok())
            .any(|dir| canonical.starts_with(dir))
    {
        Some((canonical, metadata))
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecutionPolicy {
    Sandbox(SandboxMode),
    FullAccess,
}

pub(crate) struct PreparedCommand {
    argv: Vec<String>,
    invocation: PathBuf,
    executable: PathBuf,
    metadata: fs::Metadata,
    root: PathBuf,
    policy: ExecutionPolicy,
    developer_dir: Option<&'static str>,
    pub fetch: Option<Fetch>,
    pub broker: bool,
    renderer: bool,
}

impl PreparedCommand {
    pub(crate) fn new(
        root: &Path,
        argv: Vec<String>,
        policy: ExecutionPolicy,
    ) -> Result<Self, String> {
        let program = argv.first().ok_or("Command needs an executable")?;
        let fetch = match policy {
            ExecutionPolicy::Sandbox(_) => {
                sandbox_available()?;
                Fetch::from_argv(&argv)?
            }
            ExecutionPolicy::FullAccess => None,
        };
        let (invocation, executable, metadata) =
            Self::resolve(root, policy, program, fetch.is_some())?;
        // Apple's tool shims can use the standalone toolchain without consulting
        // full Xcode's GUI services and preferences, which Seatbelt bars.
        let developer_dir = (policy == ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite)
            && fetch.is_none()
            && Path::new(COMMAND_LINE_TOOLS)
                .join("usr/bin/clang")
                .is_file())
        .then_some(COMMAND_LINE_TOOLS);
        for path in [root, &invocation, &executable] {
            path.to_str().ok_or("Command paths must be UTF-8")?;
        }
        Ok(Self {
            argv,
            invocation,
            executable,
            metadata,
            root: root.to_owned(),
            policy,
            developer_dir,
            fetch,
            broker: false,
            renderer: false,
        })
    }

    pub(crate) fn lightpanda(root: &Path, path: &Path) -> Result<Self, String> {
        sandbox_available()?;
        let (invocation, executable, metadata) = Self::resolve_renderer(root, path)?;
        Ok(Self {
            argv: vec![path.to_str().ok_or("Lightpanda path must be UTF-8")?.into()],
            invocation,
            executable,
            metadata,
            root: root.to_owned(),
            policy: ExecutionPolicy::Sandbox(SandboxMode::ReadOnly),
            developer_dir: None,
            fetch: None,
            broker: false,
            renderer: true,
        })
    }

    fn resolve_renderer(
        root: &Path,
        path: &Path,
    ) -> Result<(PathBuf, PathBuf, fs::Metadata), String> {
        let error = "COGNIX_GOOGLE_LIGHTPANDA must be an absolute path to an executable outside the project";
        if !path.is_absolute() || path.starts_with(root) {
            return Err(error.into());
        }
        let executable = path.canonicalize().map_err(|_| error)?;
        let metadata = executable.symlink_metadata().map_err(|_| error)?;
        if executable.starts_with(root)
            || executable.to_str().is_none()
            || !metadata.is_file()
            || metadata.permissions().mode() & 0o111 == 0
        {
            return Err(error.into());
        }
        Ok((path.to_owned(), executable, metadata))
    }

    pub(crate) fn enable_broker(&mut self) -> Result<(), String> {
        if self.policy == ExecutionPolicy::FullAccess || self.fetch.is_some() {
            return Err("http_get requires an ordinary sandboxed command".into());
        }
        self.broker = true;
        Ok(())
    }

    fn resolve(
        root: &Path,
        policy: ExecutionPolicy,
        program: &str,
        fetch: bool,
    ) -> Result<(PathBuf, PathBuf, fs::Metadata), String> {
        if let ExecutionPolicy::Sandbox(_) = policy {
            return resolve_executable(if fetch { CURL } else { program }).map_err(str::to_owned);
        }
        let path = Path::new(program);
        let mut paths = Vec::new();
        if path.is_absolute() || program.contains('/') {
            paths.push(root.join(path));
        } else if let Some(path) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&path).map(|p| root.join(p).join(program)));
        }
        paths
            .into_iter()
            .find_map(|invocation| {
                let executable = invocation.canonicalize().ok()?;
                let metadata = executable.metadata().ok()?;
                (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
                    .then_some((invocation, executable, metadata))
            })
            .ok_or_else(|| "Executable not found on PATH or at the given path".into())
    }

    pub(crate) fn plan(&self) -> ActionPlan {
        let working_directory = if self.fetch.is_some() {
            "private scratch".to_owned()
        } else {
            format!("{:?}", self.root)
        };
        let mut preview = format!(
            "argv = {}\nWorking directory = {working_directory}\n",
            json!(self.argv)
        );
        if self.invocation != self.executable && self.invocation.to_str() != Some(&self.argv[0]) {
            preview.push_str(&format!("Invocation path = {:?}\n", self.invocation));
        }
        if self.executable.to_str() != Some(&self.argv[0]) {
            preview.push_str(&format!("Resolved executable = {:?}\n", self.executable));
        }
        let restrictions = match self.policy {
            _ if self.fetch.is_some() => "Brokered HTTP(S) GET. Redirects are disabled.",
            ExecutionPolicy::Sandbox(SandboxMode::ReadOnly) => {
                "Read-only project; no network; scratch writes only."
            }
            ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite) => {
                "Writes to the live project and private scratch; no direct network or .git access. Child processes inherit the sandbox and are stopped with the command."
            }
            ExecutionPolicy::FullAccess => {
                "Full access to files, network and inherited environment."
            }
        };
        preview.push_str(restrictions);
        if self.broker {
            preview.push_str(
                "\nProject requests to the private HTTP(S) GET broker require separate approval.",
            );
        }
        let permissions = self.fetch.as_ref().map(Fetch::scope);
        if let Some(scope) = &permissions {
            preview.push_str(&format!("\nRequested network destination = {scope}"));
        }
        ActionPlan {
            kind: "command",
            path: None,
            preview,
            evidence: json!({"executable":self.executable,"invocation":self.invocation,
                "project_root":self.root, "working_directory":if self.fetch.is_some() { json!("private scratch") } else { json!(self.root) },
                "restrictions":restrictions,"requested_network":permissions,"http_get_broker":self.broker,
                "effective_argv":self.fetch.as_ref().map(Fetch::args),"developer_dir":self.developer_dir,
                "executable_identity":[self.metadata.dev(),self.metadata.ino(),self.metadata.ctime() as u64,self.metadata.ctime_nsec() as u64]}),
        }
    }

    pub(crate) fn low_risk(&self) -> bool {
        // Only fixed argument shapes for known system binaries. An absolute alias,
        // command option, filename or wrapper never qualifies for this exemption.
        !self.broker
            && (matches!((self.executable.to_str(), self.argv.as_slice()),
            (Some("/bin/ls"), [name]) if name == "ls" || name == "/bin/ls")
                || matches!((self.executable.to_str(), self.argv.as_slice()),
            (Some("/bin/pwd"), [name]) if name == "pwd" || name == "/bin/pwd"))
    }

    fn check_executable(&self) -> Result<(), String> {
        let changed = "Command executable changed after preview; command not run";
        let (invocation, resolved, current) = if self.renderer {
            Self::resolve_renderer(&self.root, Path::new(&self.argv[0]))
        } else {
            Self::resolve(&self.root, self.policy, &self.argv[0], self.fetch.is_some())
        }
        .map_err(|_| changed)?;
        if invocation != self.invocation
            || resolved != self.executable
            || current.dev() != self.metadata.dev()
            || current.ino() != self.metadata.ino()
            || current.ctime() != self.metadata.ctime()
            || current.ctime_nsec() != self.metadata.ctime_nsec()
        {
            return Err(changed.into());
        }
        Ok(())
    }
}

fn sandbox_available() -> Result<(), String> {
    if !cfg!(target_os = "macos") || !Path::new("/usr/bin/sandbox-exec").is_file() {
        return Err(
            "Command sandbox unavailable: only macOS sandbox-exec is supported; command not run"
                .into(),
        );
    }
    Ok(())
}

pub fn sandbox_argv(root: &Path, scratch: &Path, argv: &[String]) -> Result<Vec<String>, String> {
    wrap_sandbox(root, scratch, argv, SandboxMode::ReadOnly, None, None)
}

fn wrap_sandbox(
    root: &Path,
    scratch: &Path,
    argv: &[String],
    mode: SandboxMode,
    socket: Option<&Path>,
    renderer: Option<(&Path, &RendererControl<'_>)>,
) -> Result<Vec<String>, String> {
    sandbox_available()?;
    let quote =
        |p: &Path| serde_json::to_string(p.to_str().expect("validated sandbox path")).unwrap();
    for path in [root, scratch] {
        path.to_str().ok_or("Sandbox paths must be UTF-8")?;
    }
    let workspace_runtime = (mode == SandboxMode::WorkspaceWrite).then_some(SYSTEM_RUBY_GEMS);
    let readable: Vec<PathBuf> = renderer
        .is_none()
        .then(|| root.to_owned())
        .into_iter()
        .chain(std::iter::once(scratch.to_owned()))
        .chain(
            RUNTIME_DIRS
                .iter()
                .copied()
                .chain(workspace_runtime)
                .filter_map(|p| Path::new(p).canonicalize().ok())
                .filter(|p| p.to_str().is_some()),
        )
        .collect();
    let reads = readable
        .iter()
        .map(|p| format!("(subpath {})", quote(p)))
        .collect::<Vec<_>>()
        .join(" ");
    let workspace = match mode {
        SandboxMode::ReadOnly => String::new(),
        SandboxMode::WorkspaceWrite => format!(
            "(allow process-fork) (deny syscall-unix (syscall-number SYS_setsid SYS_setpgid) (with errno EPERM)) (allow file-write* (subpath {})) (deny file-write* (literal {})) (deny file-link)",
            quote(root),
            quote(root)
        ),
    };
    let broker = socket.map_or_else(String::new, |path| {
        format!(
            "(allow network-outbound (remote unix-socket (path {})))",
            quote(path)
        )
    });
    // LibreSSL treats an inaccessible optional config as fatal. Make it appear
    // absent for workspace builds and the sandboxed network clients.
    let tls_config =
        if mode == SandboxMode::WorkspaceWrite || socket.is_some() || renderer.is_some() {
            r#"(deny file-read-data (literal "/private/etc/ssl/openssl.cnf") (with errno ENOENT))"#
        } else {
            ""
        };
    let renderer = renderer.map_or_else(String::new, |(executable, control)| {
        // Match the IPv4 listener only. A different service can own the same
        // port on ::1.
        let ca = control.ca.unwrap_or(Path::new(SYSTEM_CA_BUNDLE));
        format!(
            "(allow file-read* (literal {}) (literal {})) (deny file-read* file-write* (subpath {})) (allow file-write* (literal {})) (allow network-bind network-inbound (local unix-socket (path {}))) (allow network-outbound (remote tcp4 \"localhost:{}\"))",
            quote(executable), quote(ca), quote(root), quote(control.socket),
            quote(control.socket), control.proxy_port,
        )
    });
    let profile = format!(
        r#"(version 1) (deny default) (allow process-exec) (allow sysctl-read) (allow file-read-metadata) (allow file-read* {reads} (literal "/") (literal "/dev/null") (literal "/dev/urandom") (literal "/dev/random") (subpath "/private/var/db/dyld")) (allow file-write* (subpath {}) (literal "/dev/null")) {workspace} {broker} {tls_config} {renderer} (deny file-read* file-write* (regex #"/[.][gG][iI][tT](/|$)"))"#,
        quote(scratch)
    );
    let mut out = vec!["/usr/bin/sandbox-exec".into(), "-p".into(), profile];
    out.extend_from_slice(argv);
    Ok(out)
}

fn validate_project_reads(
    root: &Path,
    cancel: &Cancellation,
    deadline: Instant,
) -> Result<(), String> {
    // Seatbelt's subpath rules cannot distinguish an ordinary project file from
    // a hard link to outside data or .git. Reject the entire command rather than
    // trying to infer which paths an interpreter or test runner might open.
    // Run this after approval, immediately before launch. As with the file tools,
    // concurrent hostile changes by another same-user process are out of scope.
    let mut directories = vec![root.to_owned()];
    let mut entries = 0;
    while let Some(directory) = directories.pop() {
        let listing = fs::read_dir(directory).map_err(|e| {
            format!("Cannot inspect project command boundary; command not run: {e}")
        })?;
        for entry in listing {
            if cancel.is_canceled() || Instant::now() >= deadline {
                return Err("Project command boundary check interrupted".into());
            }
            entries += 1;
            if entries > 100_000 {
                return Err(
                    "Project command boundary exceeds 100000 entries; command not run".into(),
                );
            }
            let entry = entry.map_err(|e| format!("Cannot inspect project entry: {e}"))?;
            // Seatbelt already denies .git, including case aliases. Never follow
            // symlinks; Seatbelt checks their resolved targets at access time.
            if entry
                .file_name()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(b".git")
            {
                continue;
            }
            let info = fs::symlink_metadata(entry.path())
                .map_err(|e| format!("Cannot inspect project entry: {e}"))?;
            if info.is_file() && info.nlink() != 1 {
                return Err("Project contains a file with multiple hard links; command not run. Use an ordinary copy of the file instead".into());
            }
            if info.is_dir() {
                directories.push(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn descriptor_buffer() -> std::io::Result<Vec<libc::proc_fdinfo>> {
    // Allocate before fork. The kernel includes spare entries in its size estimate;
    // if other threads outgrow it before fork, the child fails closed below.
    let bytes = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            std::ptr::null_mut(),
            0,
        )
    };
    if bytes <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((0..bytes as usize / size_of::<libc::proc_fdinfo>())
        .map(|_| libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        })
        .collect())
}

#[cfg(target_os = "macos")]
fn sanitize_descriptors(buffer: &mut [libc::proc_fdinfo]) -> std::io::Result<()> {
    // Only called in the forked child. libproc's proc_pidinfo is a thin syscall
    // wrapper, so this uses no allocator or userspace locks after fork.
    // Enumerate the child's actual table, including Rust's newly created spawn
    // error pipe and descriptors above any subsequently lowered RLIMIT_NOFILE.
    let capacity = i32::try_from(std::mem::size_of_val(buffer))
        .map_err(|_| std::io::Error::from_raw_os_error(libc::E2BIG))?;
    if capacity == 0 {
        return Err(std::io::Error::from_raw_os_error(libc::E2BIG));
    }
    let bytes = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            buffer.as_mut_ptr().cast(),
            capacity,
        )
    };
    if bytes <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    // A full buffer may be truncated. Never launch with an incomplete list.
    if bytes >= capacity || !(bytes as usize).is_multiple_of(size_of::<libc::proc_fdinfo>()) {
        return Err(std::io::Error::from_raw_os_error(libc::E2BIG));
    }
    for entry in &buffer[..bytes as usize / size_of::<libc::proc_fdinfo>()] {
        if entry.proc_fd >= 3 {
            let flags = unsafe { libc::fcntl(entry.proc_fd, libc::F_GETFD) };
            if flags < 0
                || (flags & libc::FD_CLOEXEC == 0
                    && unsafe {
                        libc::fcntl(entry.proc_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC)
                    } < 0)
            {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    // CLOEXEC, rather than close(), keeps Rust's error pipe usable if exec fails.
    // The caller's stdin/stdout/stderr have already been redirected by Command.
    Ok(())
}

#[cfg(target_os = "macos")]
fn command_exited(pid: i32) -> std::io::Result<bool> {
    // WNOWAIT leaves the leader's PID reserved until group cleanup completes.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as _,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(error)
        };
    }
    Ok(unsafe { info.si_pid() } != 0)
}

enum RunningCommand {
    Local(Child),
    #[cfg(target_os = "macos")]
    Workspace(workspace::Job),
}

impl RunningCommand {
    fn id(&self) -> i32 {
        match self {
            Self::Local(child) => child.id() as i32,
            #[cfg(target_os = "macos")]
            Self::Workspace(job) => job.id(),
        }
    }

    fn exited(&mut self) -> std::io::Result<bool> {
        match self {
            Self::Local(child) => {
                #[cfg(target_os = "macos")]
                return command_exited(child.id() as i32);
                #[cfg(not(target_os = "macos"))]
                return child.try_wait().map(|status| status.is_some());
            }
            #[cfg(target_os = "macos")]
            Self::Workspace(job) => job.exit_status().map(|status| status.is_some()),
        }
    }
}

fn spawn_local(mut command: Command) -> Result<(fs::File, RunningCommand), String> {
    // One pipe keeps stdout/stderr ordering and permits a single combined byte cap.
    let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    command
        .stdout(writer.try_clone().map_err(|e| e.to_string())?)
        .stderr(writer);
    #[cfg(target_os = "macos")]
    let mut descriptors = descriptor_buffer()
        .map_err(|e| format!("Cannot prepare descriptor isolation; command not run: {e}"))?;
    // SAFETY: only syscall wrappers and preallocated memory are used after fork.
    unsafe {
        command.pre_exec(move || {
            #[cfg(target_os = "macos")]
            sanitize_descriptors(&mut descriptors)?;
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|e| format!("Command launch failed: {e}"))?;
    Ok((OwnedFd::from(reader).into(), RunningCommand::Local(child)))
}

pub fn run(
    root: &Path,
    argv: &[String],
    cancel: &Cancellation,
    timeout: Duration,
    limit: usize,
) -> Result<Value, String> {
    if cancel.is_canceled() {
        return Ok(unexecuted("canceled"));
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let prepared = PreparedCommand::new(
        &root,
        argv.to_vec(),
        ExecutionPolicy::Sandbox(SandboxMode::ReadOnly),
    )?;
    // This low-level API only runs sandboxed commands; it has no approval path.
    if prepared.fetch.is_some() {
        return Err("Brokered network requests require approval through the runtime".into());
    }
    run_prepared(prepared, cancel, timeout, limit)
}

pub(crate) fn run_prepared(
    prepared: PreparedCommand,
    cancel: &Cancellation,
    timeout: Duration,
    limit: usize,
) -> Result<Value, String> {
    run_command(prepared, cancel, timeout, limit, None)
}

pub(crate) fn run_command(
    prepared: PreparedCommand,
    cancel: &Cancellation,
    timeout: Duration,
    limit: usize,
    broker: Option<(&Path, &Cancellation)>,
) -> Result<Value, String> {
    if prepared.broker != broker.is_some() {
        return Err("Command broker does not match the prepared permissions".into());
    }
    let (mut result, output) = capture(&prepared, cancel, timeout, limit, broker, false, None)?;
    if result["executed"] == true {
        if let Some(fetch) = &prepared.fetch {
            result["source_url"] = json!(fetch.url());
            result["untrusted"] = json!(true);
            let header = &output[..output.len().min(MAX_BROKER_HEADERS)];
            if let Some(head) = response_head(header) {
                result["http_status"] = json!(head.status);
                let html_redirect =
                    (300..400).contains(&head.status) && head.has_html_content_type();
                if html_redirect {
                    result["content_format"] = json!("html_redirect");
                }
                if let Some(location) = fetch.redirect(&head) {
                    if location.url().len() <= limit {
                        result["redirect_location"] = json!(location.url());
                        // Keep complete header-only redirects compact for follow-up GETs.
                        if output.len() == head.body_start && result["status"] == "passed" {
                            return Ok(result);
                        }
                    } else {
                        if result["status"] == "passed" {
                            result["status"] = json!("limit_reached");
                            result["limit"] = json!("output");
                        }
                        result["error"] =
                            json!("Redirect destination exceeds the tool result size limit");
                    }
                } else if html_redirect {
                    if result["error"].is_null() {
                        result["error"] = json!("HTML redirect has no valid Location");
                    }
                } else if head.is_successful_html() {
                    if cancel.is_canceled() {
                        return Ok(result);
                    }
                    let (text, truncated) =
                        documentation::extract(&output[head.body_start..], limit);
                    result["output"] = json!(text);
                    result["content_format"] = json!("readable_html");
                    result["truncated"] = json!(truncated || result["status"] != "passed");
                    return Ok(result);
                }
                // Location validation and body suppression are independent.
                if html_redirect {
                    return Ok(result);
                }
            } else if header.len() == MAX_BROKER_HEADERS {
                result["error"] = json!("HTTP response exceeded the header size limit");
                return Ok(result);
            }
        }
        // Lossy decoding can expand invalid bytes; keep even decoded text bounded.
        let mut decoded = String::from_utf8_lossy(&output[..output.len().min(limit)]).into_owned();
        if decoded.len() > limit {
            let mut end = limit;
            while !decoded.is_char_boundary(end) {
                end -= 1;
            }
            decoded.truncate(end);
        }
        result["output"] = json!(decoded);
    }
    Ok(result)
}

pub(crate) fn broker_get(
    prepared: PreparedCommand,
    cancel: &Cancellation,
    timeout: Duration,
) -> Result<BrokerResponse, String> {
    capture_get(prepared, cancel, timeout)?
        .reply
        .ok_or_else(|| "Upstream GET failed or exceeded its action limits".into())
}

pub(crate) struct CapturedGet {
    pub outcome: Value,
    pub reply: Option<BrokerResponse>,
    pub incomplete: Option<IncompleteGet>,
}

pub(crate) struct IncompleteGet {
    pub status: u16,
    pub location: Option<Fetch>,
    pub body_prefix: Vec<u8>,
}

pub(crate) fn capture_get(
    prepared: PreparedCommand,
    cancel: &Cancellation,
    timeout: Duration,
) -> Result<CapturedGet, String> {
    let fetch = prepared.fetch.as_ref().ok_or("Missing approved GET")?;
    let (mut outcome, mut bytes) = capture(
        &prepared,
        cancel,
        timeout,
        MAX_BROKER_OUTPUT,
        None,
        true,
        None,
    )?;
    if outcome["status"] == "passed" {
        match fetch.broker_response(&bytes) {
            Ok(reply) => {
                return Ok(CapturedGet {
                    outcome,
                    reply: Some(reply),
                    incomplete: None,
                });
            }
            Err(error) => {
                outcome["status"] = json!("failed");
                outcome["error"] = json!(error);
            }
        }
    }
    // Incomplete responses can still supply status, redirect, and challenge evidence.
    let header = &bytes[..bytes.len().min(MAX_BROKER_HEADERS)];
    let incomplete = if let Some(head) = response_head(header) {
        let status = head.status;
        let location = fetch.redirect(&head);
        let body_start = head.body_start;
        outcome["http_status"] = json!(status);
        bytes.truncate(body_start + MAX_BROKER_BODY);
        bytes.drain(..body_start);
        Some(IncompleteGet {
            status,
            location,
            body_prefix: bytes,
        })
    } else {
        None
    };
    Ok(CapturedGet {
        outcome,
        reply: None,
        incomplete,
    })
}

pub(crate) struct RendererControl<'a> {
    pub socket: &'a Path,
    pub message_limit: usize,
    pub proxy_port: u16,
    pub proxy_url: &'a str,
    pub ca: Option<&'a Path>,
}

pub(crate) fn run_lightpanda(
    prepared: &PreparedCommand,
    control: RendererControl<'_>,
    cancel: &Cancellation,
    timeout: Duration,
) -> Result<(), String> {
    let (outcome, _) = capture(
        prepared,
        cancel,
        timeout,
        MAX_BROKER_OUTPUT,
        None,
        false,
        Some(control),
    )?;
    if let Some(error) = outcome["error"].as_str() {
        return Err(error.into());
    }
    if outcome["status"] == "limit_reached" {
        return Err("Lightpanda reached its runtime or output limit".into());
    }
    Ok(())
}

fn capture(
    prepared: &PreparedCommand,
    cancel: &Cancellation,
    timeout: Duration,
    limit: usize,
    broker: Option<(&Path, &Cancellation)>,
    broker_reply: bool,
    renderer_control: Option<RendererControl<'_>>,
) -> Result<(Value, Vec<u8>), String> {
    let root = &prepared.root;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("Command timeout is too large")?;
    if cancel.is_canceled() {
        return Ok((unexecuted("canceled"), Vec::new()));
    }
    let mut temporary = None;
    #[cfg(target_os = "macos")]
    let mut workspace_scratch_parent = None;
    let mut command = Command::new(&prepared.invocation);
    command.current_dir(root).stdin(Stdio::null());
    if let ExecutionPolicy::Sandbox(mode) = prepared.policy {
        let scratch_parent = std::env::temp_dir()
            .canonicalize()
            .map_err(|e| e.to_string())?;
        if scratch_parent.starts_with(root) {
            return Err("Command scratch directory would be inside the project".into());
        }
        let temp = tempfile::Builder::new()
            .prefix("cognix-check-")
            .tempdir_in(&scratch_parent)
            .map_err(|e| e.to_string())?;
        let scratch = temp.path().canonicalize().map_err(|e| e.to_string())?;
        let scratch_str = scratch.to_str().ok_or("Non-UTF8 scratch")?;
        if let Some(control) = &renderer_control {
            let argv = [
                prepared
                    .executable
                    .to_str()
                    .ok_or("Non-UTF8 Lightpanda path")?,
                "serve",
                "--unix-socket",
                control
                    .socket
                    .to_str()
                    .ok_or("Non-UTF8 renderer control socket")?,
                "--cdp-max-message-size",
                &control.message_limit.to_string(),
                "--cdp-max-connections",
                "1",
                "--log-level",
                "fatal",
                "--ca-cert",
                control
                    .ca
                    .unwrap_or(Path::new(SYSTEM_CA_BUNDLE))
                    .to_str()
                    .ok_or("Non-UTF8 renderer CA path")?,
                "--http-proxy",
                control.proxy_url,
                "--http-max-response-size",
                &MAX_BROKER_BODY.to_string(),
            ]
            .map(str::to_owned);
            let wrapped = wrap_sandbox(
                root,
                &scratch,
                &argv,
                SandboxMode::ReadOnly,
                None,
                Some((&prepared.executable, control)),
            )?;
            command = Command::new(&wrapped[0]);
            command
                .current_dir(&scratch)
                .stdin(Stdio::null())
                .args(&wrapped[1..]);
        } else if let Some(fetch) = &prepared.fetch {
            // Only the fixed system HTTP client gets network access. No proposed
            // flags, workspace cwd, proxy settings or user configuration cross
            // this boundary. The reviewed URL is the only outbound request.
            command.current_dir(&scratch).args(if broker_reply {
                fetch.broker_args()
            } else {
                fetch.args()
            });
        } else {
            #[cfg(target_os = "macos")]
            if mode == SandboxMode::WorkspaceWrite {
                workspace_scratch_parent = Some(scratch_parent);
            }
            let validation = validate_project_reads(root, cancel, deadline);
            if cancel.is_canceled() {
                return Ok((unexecuted("canceled"), Vec::new()));
            }
            if Instant::now() >= deadline {
                return Ok((unexecuted("limit_reached"), Vec::new()));
            }
            validation?;
            let mut argv = prepared.argv.clone();
            argv[0] = prepared
                .invocation
                .to_str()
                .ok_or("Non-UTF8 command path")?
                .into();
            let wrapped = wrap_sandbox(
                root,
                &scratch,
                &argv,
                mode,
                broker.map(|(socket, _)| socket),
                None,
            )?;
            command = Command::new(&wrapped[0]);
            command
                .current_dir(root)
                .stdin(Stdio::null())
                .args(&wrapped[1..]);
        }
        command.env_clear().envs([
            ("PATH", COMMAND_PATH),
            ("HOME", scratch_str),
            ("TMPDIR", scratch_str),
            ("TMP", scratch_str),
            ("TEMP", scratch_str),
            ("LANG", "en_US.UTF-8"),
            ("PYTHONDONTWRITEBYTECODE", "1"),
            ("PYTHONNOUSERSITE", "1"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ]);
        if let Some((path, _)) = broker {
            command.env("COGNIX_HTTP_SOCKET", path);
        }
        if renderer_control.is_some() {
            command.env("LIGHTPANDA_DISABLE_TELEMETRY", "true");
        }
        if let Some(developer_dir) = prepared.developer_dir {
            command.env("DEVELOPER_DIR", developer_dir);
        }
        temporary = Some(temp);
    } else {
        command.args(&prepared.argv[1..]);
    }
    #[cfg(target_os = "macos")]
    let job = if let Some(scratch_parent) = workspace_scratch_parent {
        match workspace::Job::prepare(&command, &scratch_parent, cancel, deadline).map_err(|e| {
            format!("Cannot prepare workspace command containment; command not run: {e}")
        })? {
            Some(job) => Some(job),
            None => {
                return Ok((
                    unexecuted(if cancel.is_canceled() {
                        "canceled"
                    } else {
                        "limit_reached"
                    }),
                    Vec::new(),
                ));
            }
        }
    } else {
        None
    };
    // Refuse to launch if the submitted path no longer resolves to the approved executable.
    let executable_check = prepared.check_executable();
    if cancel.is_canceled() {
        return Ok((unexecuted("canceled"), Vec::new()));
    }
    if Instant::now() >= deadline {
        return Ok((unexecuted("limit_reached"), Vec::new()));
    }
    executable_check?;
    #[cfg(target_os = "macos")]
    let (mut reader, mut child) = if let Some((reader, mut job)) = job {
        job.start()
            .map_err(|e| format!("Command launch failed: {e}"))?;
        (reader, RunningCommand::Workspace(job))
    } else {
        spawn_local(command)?
    };
    #[cfg(not(target_os = "macos"))]
    let (mut reader, mut child) = spawn_local(command)?;
    #[cfg(test)]
    boundary("spawned");
    // A signal handler only sets an atomic flag: spawn ownership, commit and ledger
    // updates cannot be unwound by SIGINT, even at the return from spawn/rename.
    let pid = child.id();
    let fd = reader.as_raw_fd();
    // SAFETY: fd belongs to reader and remains open throughout the loop.
    let nonblocking = unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) };
    let mut output = Vec::new();
    // Only a direct, model-facing HTML GET uses the larger transport budget.
    // Keep the normal raw output cap for every other command and media type.
    let mut get_html = if prepared.fetch.is_some() && !broker_reply {
        None
    } else {
        Some(false)
    };
    let mut capture_limit = if get_html.is_none() {
        limit.max(MAX_BROKER_HEADERS)
    } else {
        limit
    };
    let mut state = None;
    let mut io_error = None;
    let mut eof = false;
    #[cfg(target_os = "macos")]
    let mut drain_after_cleanup = false;
    if nonblocking < 0 {
        io_error = Some(std::io::Error::last_os_error().to_string());
    }
    while io_error.is_none() {
        if cancel.is_canceled() {
            state = Some("canceled");
            break;
        }
        if Instant::now() >= deadline {
            state = Some("limit_reached");
            break;
        }
        let mut buf = [0u8; 4096];
        match reader.read(&mut buf) {
            Ok(0) => eof = true,
            Ok(n) => {
                let remaining = capture_limit.saturating_sub(output.len());
                let received = output.len().saturating_add(n);
                output.extend_from_slice(&buf[..n.min(remaining)]);
                let mut header_end = 0;
                if get_html.is_none() {
                    let prefix = &output[..output.len().min(MAX_BROKER_HEADERS)];
                    let head = response_head(prefix);
                    if head.is_none() && prefix.len() == MAX_BROKER_HEADERS {
                        output.truncate(MAX_BROKER_HEADERS);
                        get_html = Some(false);
                        state = Some("limit_reached");
                        break;
                    }
                    header_end = head.as_ref().map_or(0, |head| head.body_start);
                    get_html = head.map(|head| head.is_successful_html());
                    match get_html {
                        Some(true) => {
                            capture_limit = MAX_BROKER_OUTPUT;
                            if n > remaining {
                                output.extend_from_slice(&buf[remaining..n]);
                            }
                        }
                        Some(false) => capture_limit = limit,
                        None => {}
                    }
                }
                if received > capture_limit {
                    // Keep a complete, bounded header for status and redirect
                    // validation. The raw display still uses the caller's cap.
                    output.truncate(capture_limit.max(header_end));
                    state = Some("limit_reached");
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => {
                io_error = Some(e.to_string());
                break;
            }
        }
        match child.exited() {
            Ok(true) => {
                // A descendant can hold the output pipe after the leader exits.
                if let Some((_, network_lifetime)) = broker {
                    network_lifetime.cancel();
                }
                #[cfg(target_os = "macos")]
                if matches!(child, RunningCommand::Workspace(_)) {
                    drain_after_cleanup = !eof;
                    break;
                }
                if eof {
                    break;
                }
            }
            Ok(_) => {}
            Err(e) => {
                io_error = Some(e.to_string());
                break;
            }
        }
        if eof {
            std::thread::sleep(Duration::from_millis(10));
        } else {
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized pollfd with a live descriptor.
            unsafe {
                libc::poll(&mut poll, 1, 10);
            }
        }
    }
    // Always reap; no cancellation check may bypass cleanup or lose launch evidence.
    if let Some((_, network_lifetime)) = broker {
        network_lifetime.cancel();
    }
    #[cfg(test)]
    boundary("cleanup");
    let (exit, cleanup_error) = match &mut child {
        RunningCommand::Local(child) => {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            (child.wait().map(Some), None)
        }
        #[cfg(target_os = "macos")]
        RunningCommand::Workspace(job) => {
            let cleanup = job.stop().err();
            (job.exit_status(), cleanup)
        }
    };
    // With the workspace coalition stopped, only buffered bytes remain. Drain
    // them without waiting for EOF, and still apply the combined output cap.
    #[cfg(target_os = "macos")]
    if drain_after_cleanup && cleanup_error.is_none() {
        let remaining = limit - output.len();
        match reader
            .take(remaining.saturating_add(1) as u64)
            .read_to_end(&mut output)
        {
            Err(error) if error.kind() != std::io::ErrorKind::WouldBlock => {
                io_error = Some(error.to_string());
            }
            _ => {}
        }
        if output.len() > limit {
            output.truncate(limit);
            state = Some("limit_reached");
        }
    }
    let exit = match exit {
        Ok(exit) => exit,
        Err(e) => {
            io_error = Some(format!(
                "Launched command process {pid} could not be reaped: {e}"
            ));
            None
        }
    };
    #[cfg(test)]
    boundary("reaped");
    if cancel.is_canceled() {
        state = Some("canceled");
    }
    if get_html.is_none() && output.len() > limit {
        output.truncate(limit);
        if state.is_none() {
            state = Some("limit_reached");
        }
    }
    if let Some(error) = cleanup_error {
        state = Some("cleanup_failed");
        io_error = Some(error.to_string());
        cancel.cancel();
    }
    let code = exit.map(|e| e.code().unwrap_or_else(|| -e.signal().unwrap_or(1)));
    let mut result = json!({"status":state.unwrap_or(if io_error.is_some(){"failed"}else if exit.is_some_and(|e|e.success()){"passed"}else{"failed"}),"executed":true,"pid":pid,"exit_code":code,"limit":if state==Some("limit_reached"){Some("time or output")}else{None}});
    if prepared.fetch.is_none()
        && prepared.policy != ExecutionPolicy::Sandbox(SandboxMode::ReadOnly)
        && !prepared.low_risk()
    {
        result["workspace_mutations_possible"] = json!(true);
    }
    if let Some(error) = io_error {
        result["error"] = json!(error);
    }
    drop(temporary);
    Ok((result, output))
}

#[cfg(all(test, target_os = "macos"))]
mod descriptor_tests {
    use super::*;

    #[test]
    fn renderer_sandbox_blocks_direct_tcp_and_other_unix_sockets() {
        use std::{net::TcpListener, os::unix::net::UnixListener};

        let scratch = tempfile::tempdir_in("/private/tmp").unwrap();
        let project = tempfile::tempdir().unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let control = RendererControl {
            socket: &scratch.path().join("cdp"),
            message_limit: 0,
            proxy_port: proxy.local_addr().unwrap().port(),
            proxy_url: "",
            ca: None,
        };
        let ipv6 = TcpListener::bind(("::1", control.proxy_port)).unwrap();
        ipv6.set_nonblocking(true).unwrap();
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        tcp.set_nonblocking(true).unwrap();
        let other_socket = scratch.path().join("other");
        let unix = UnixListener::bind(&other_socket).unwrap();
        unix.set_nonblocking(true).unwrap();
        let address = format!("https://{}/", tcp.local_addr().unwrap());
        let ipv6_address = format!("https://{}/", ipv6.local_addr().unwrap());
        let proxy_address = format!("http://{}/", proxy.local_addr().unwrap());
        for (url, socket, expected) in [
            (&address[..], None, 7),
            (&ipv6_address[..], None, 7),
            ("http://localhost/", Some(&other_socket), 7),
            (&proxy_address[..], None, 28),
        ] {
            let mut argv = vec![
                CURL.into(),
                "--disable".into(),
                "--noproxy".into(),
                "*".into(),
                "--max-time".into(),
                "0.2".into(),
                "--silent".into(),
                "--show-error".into(),
            ];
            if let Some(socket) = socket {
                argv.extend(["--unix-socket".into(), socket.to_str().unwrap().into()]);
            }
            argv.push(url.into());
            let wrapped = wrap_sandbox(
                project.path(),
                scratch.path(),
                &argv,
                SandboxMode::ReadOnly,
                None,
                Some((Path::new(CURL), &control)),
            )
            .unwrap();
            let output = Command::new(&wrapped[0])
                .args(&wrapped[1..])
                .env_clear()
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(expected),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(proxy.accept().is_ok());
        assert_eq!(
            ipv6.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(
            tcp.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(
            unix.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn descriptor_sanitization_fails_closed_and_preserves_spawn_errors() {
        // An undersized list must abort spawn; it cannot silently omit handles.
        let mut small = descriptor_buffer().unwrap();
        small.truncate(1);
        let mut command = Command::new("/usr/bin/true");
        unsafe {
            command.pre_exec(move || sanitize_descriptors(&mut small));
        }
        assert_eq!(
            command.spawn().unwrap_err().raw_os_error(),
            Some(libc::E2BIG)
        );

        // A failed exec after sanitization still reaches the parent's spawn pipe.
        let root = tempfile::tempdir().unwrap();
        let mut descriptors = descriptor_buffer().unwrap();
        let mut command = Command::new(root.path().join("missing-executable"));
        unsafe {
            command.pre_exec(move || sanitize_descriptors(&mut descriptors));
        }
        assert_eq!(
            command.spawn().unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
    }
}
