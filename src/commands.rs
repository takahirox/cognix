//! Exact argv policy and macOS Seatbelt isolation. Never retry unsandboxed.
use crate::{
    Cancellation,
    action::{ActionPlan, PrepareError, SandboxMode, unexecuted},
    documentation,
    network::{
        BrokerResponse, CURL, Fetch, MAX_BROKER_HEADERS, MAX_BROKER_OUTPUT, final_response,
        response_head,
    },
    schema,
};
use serde_json::{Value, json};
use std::{
    ffi::CString,
    fs,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::MetadataExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

mod local_dev;
mod loopback;
#[cfg(target_os = "macos")]
pub(crate) mod proxy;
#[cfg(test)]
mod runtime_read_tests;
#[cfg(target_os = "macos")]
mod workspace;
pub(crate) use local_dev::HttpCheck;
pub use local_dev::LocalDevPolicy;
pub use loopback::LoopbackPolicy;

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

const COMMAND_LINE_TOOLS: &str = "/Library/Developer/CommandLineTools";

pub fn parse_command(text: &str) -> Result<Vec<String>, String> {
    parse_command_at(Path::new("."), text).map(|(argv, _)| argv)
}

pub(crate) fn parse_command_at(
    root: &Path,
    text: &str,
) -> Result<(Vec<String>, Executable), String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| format!("--allow-command needs JSON argv: {e}"))?;
    let argv = schema::argv(&v)?;
    let fetch = Fetch::from_argv(&argv)?;
    let executable = resolve_command(root, &argv[0], fetch.as_ref())
        .map_err(|e| format!("--allow-command: {e}"))?;
    Ok((argv, executable))
}

// Keep the invocation spelling for virtual environments and multi-call tools.
// The canonical target and file identity bind policy, review and launch.
#[derive(PartialEq, Eq)]
pub(crate) struct Executable {
    invocation: PathBuf,
    path: PathBuf,
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

// Only brokered requests use the fixed system client, even if PATH shadows curl.
fn resolve_command(
    root: &Path,
    program: &str,
    fetch: Option<&Fetch>,
) -> Result<Executable, String> {
    resolve_executable(root, if fetch.is_some() { CURL } else { program })
}

pub(crate) fn resolve_executable(root: &Path, program: &str) -> Result<Executable, String> {
    let candidate = |invocation: PathBuf| {
        let path = invocation.canonicalize().ok()?;
        let metadata = path.symlink_metadata().ok()?;
        let name = CString::new(invocation.as_os_str().as_bytes()).ok()?;
        // Check the effective user's access, including ACLs, before choosing a PATH entry.
        // SAFETY: name is a live, NUL-terminated path for the duration of the call.
        if !metadata.is_file()
            || unsafe {
                libc::faccessat(libc::AT_FDCWD, name.as_ptr(), libc::X_OK, libc::AT_EACCESS)
            } != 0
        {
            return None;
        }
        Some(Executable {
            invocation,
            path,
            dev: metadata.dev(),
            ino: metadata.ino(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        })
    };
    if program.contains('/') {
        return candidate(root.join(program)).ok_or_else(|| {
            format!("Command not found or not executable at {program:?}. Check the path and execute permission.")
        });
    }
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path).find_map(|dir| candidate(root.join(dir).join(program)))
        })
        .ok_or_else(|| {
            format!("Command not found on PATH: {program:?}. Install it or supply a project-relative or absolute executable path.")
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecutionPolicy {
    Sandbox(SandboxMode),
    FullAccess,
}

pub(crate) struct ReplayIdentity {
    top_level_file: (u64, u64),
    program: usize,
    file: (u64, u64),
    shell: Option<ShellOptions>,
    simple: Vec<String>,
    operand: Option<FileOperand>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileCommand {
    Script,
    Cat,
    Grep,
}

pub(crate) struct ResolvedOperand {
    pub path: String,
    pub file: (u64, u64),
}

struct ShellOptions {
    flags: Vec<(u8, u8)>,
    command: Option<usize>,
}

#[derive(PartialEq, Eq)]
enum Wrapper {
    Shell,
    Env,
}

impl Executable {
    // For review and refusal checks only. PATH shims may have a different
    // target name, and an alias must not hide a sensitive executable.
    fn wrapper(&self, args: &[String]) -> Option<Wrapper> {
        let classify = |path: &Path| match path.file_name()?.to_str()? {
            "sh" | "bash" | "zsh" => Some(Wrapper::Shell),
            "env" => Some(Wrapper::Env),
            _ => None,
        };
        let wrapper = classify(&self.path).or_else(|| classify(&self.invocation))?;
        for path in [&self.invocation, &self.path] {
            let words = std::iter::once(path.to_str()?).chain(args.iter().map(String::as_str));
            if sensitive_command(words) {
                return None;
            }
        }
        Some(wrapper)
    }
}

// A single literal shell command can share a replay key with direct argv.
// Leave compound scripts, substitutions and positional arguments opaque.
fn simple_shell_words(args: &[String], shell: &ShellOptions) -> Option<Vec<String>> {
    let [script] = &args[shell.command?..] else {
        return None;
    };
    if script.trim().contains([
        '\n', ';', '&', '|', '<', '>', '(', ')', '$', '`', '*', '?', '[', '{', '~', '#', '\\',
    ]) {
        return None;
    }
    shlex::split(script)
}

fn command_key(executable: &Path, args: &[String]) -> Vec<String> {
    let mut key = vec![executable.to_string_lossy().into_owned()];
    if executable == Path::new("/bin/rm") {
        let args = match args {
            [end, path] if end == "--" && !path.starts_with('-') => &args[1..],
            _ => args,
        };
        key.extend(
            args.iter()
                .map(|s| s.strip_prefix("./").unwrap_or(s).to_owned()),
        );
    } else {
        key.extend_from_slice(args);
    }
    key
}

// Review obvious destructive operations without trying to determine what
// their operands, expansions or child processes will affect.
fn sensitive_command<'a>(mut words: impl Iterator<Item = &'a str>) -> bool {
    let program = words
        .next()
        .and_then(|s| Path::new(s).file_name()?.to_str());
    matches!(
        program,
        Some("rm" | "rmdir" | "unlink" | "truncate" | "dd" | "chmod" | "chown" | "sudo")
    ) || program == Some("git") && matches!(words.next(), Some("reset" | "clean"))
}

struct FileOperand {
    command: FileCommand,
    options: usize,
    index: usize,
    resolved: Option<ResolvedOperand>,
}

impl FileOperand {
    // Only consume flags that leave the next operand as a script path.
    // Shell -c/-s and Python -c/-m, for example, change how it is interpreted.
    fn short_options(args: &[String], prefixes: &[char], allowed: &[u8]) -> usize {
        args.iter()
            .take_while(|arg| {
                arg.strip_prefix(prefixes).is_some_and(|flags| {
                    !flags.is_empty() && flags.bytes().all(|flag| allowed.contains(&flag))
                })
            })
            .count()
    }

    // Independent switches commute. Stable sorting preserves the order of
    // opposing signs on the same switch, e.g. -e +e versus +e -e.
    fn shell_options(args: &[String]) -> ShellOptions {
        let n = Self::short_options(args, &['-', '+'], b"ceflnuvx");
        let mut flags: Vec<_> = args[..n]
            .iter()
            .flat_map(|arg| arg.bytes().skip(1).map(|flag| (arg.as_bytes()[0], flag)))
            .collect();
        flags.sort_by_key(|&(_, flag)| flag);
        flags.dedup();
        let terminated = matches!(&args[n..], [end, _, ..] if end == "--" || end == "-");
        let command = flags
            .contains(&(b'-', b'c'))
            .then_some(n + usize::from(terminated));
        ShellOptions { flags, command }
    }

    // Homebrew's python3 symlink resolves to a versioned binary.
    fn is_python(name: &str) -> bool {
        matches!(name, "python" | "python3")
            || name
                .strip_prefix("python3.")
                .is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()))
    }

    // Parse only the known forms. A terminator is meaningful only before
    // the first operand, never among arguments passed to a script.
    fn parse(
        executable: &Path,
        is_shell: bool,
        args: &[String],
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
    ) -> Option<Self> {
        let name = executable.file_name()?.to_str()?;
        let (command, options) = match executable.to_str()? {
            _ if is_shell => (
                FileCommand::Script,
                Self::short_options(args, &['-', '+'], b"efnuvx"),
            ),
            "/bin/cat" => (FileCommand::Cat, 0),
            "/usr/bin/grep" => (FileCommand::Grep, usize::from(args.first()? == "-n")),
            _ if Self::is_python(name) => (
                FileCommand::Script,
                Self::short_options(args, &['-'], b"BEIOsSu"),
            ),
            _ if matches!(name, "node" | "nodejs") => {
                let options = args
                    .iter()
                    .take_while(|arg| arg.starts_with("--openssl-config="))
                    .count();
                if args.get(options)? == "inspect" {
                    return None;
                }
                (FileCommand::Script, options)
            }
            _ => return None,
        };
        let terminated = args.get(options)? == "--";
        let start = options + usize::from(terminated);
        let index = match (command, &args[start..]) {
            (FileCommand::Script, [script, ..]) if terminated || !script.starts_with('+') => start,
            (FileCommand::Cat, [_]) => start,
            (FileCommand::Grep, [pattern, _]) if terminated || !pattern.starts_with('-') => {
                start + 1
            }
            _ => return None,
        };
        let file = &args[index];
        (file != "-" && (terminated || !file.starts_with('-'))).then(|| Self {
            command,
            options,
            index,
            resolved: resolve(file),
        })
    }
}

// The worker assigns these values after approval. Keep them in task history
// for output comparison without adding them to model-visible results.
pub(crate) struct SandboxEnvironment {
    pub scratch: PathBuf,
    pub assignments: Vec<(String, String)>,
    pub listener_requests: Vec<std::net::SocketAddr>,
}

pub(crate) struct PreparedCommand {
    argv: Vec<String>,
    pub(crate) executable: Executable,
    root: PathBuf,
    policy: ExecutionPolicy,
    pub(crate) sandbox: Arc<OnceLock<SandboxEnvironment>>,
    developer_dir: Option<&'static str>,
    pub fetch: Option<Fetch>,
    pub broker: bool,
    pub(crate) transcript: Option<Arc<crate::runtime::Transcript>>,
    #[cfg(target_os = "macos")]
    pub proxy: Option<proxy::Session>,
    review_required: bool,
    pub(crate) denied_writes: Vec<PathBuf>,
    loopback: Option<LoopbackPolicy>,
    local_dev: Option<(Box<LocalDevPolicy>, Duration)>,
}

impl PreparedCommand {
    pub(crate) fn new(
        root: &Path,
        argv: Vec<String>,
        policy: ExecutionPolicy,
    ) -> Result<Self, PrepareError> {
        let program = argv.first().ok_or("Command needs an executable")?;
        let fetch = match policy {
            ExecutionPolicy::Sandbox(_) => {
                sandbox_available()?;
                Fetch::from_argv(&argv)?
            }
            ExecutionPolicy::FullAccess => None,
        };
        let executable = resolve_command(root, program, fetch.as_ref())?;
        // Apple's tool shims can use the standalone toolchain without consulting
        // full Xcode's GUI services and preferences, which Seatbelt bars.
        let developer_dir = (policy == ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite)
            && fetch.is_none()
            && Path::new(COMMAND_LINE_TOOLS)
                .join("usr/bin/clang")
                .is_file())
        .then_some(COMMAND_LINE_TOOLS);
        for path in [root, &executable.invocation, &executable.path] {
            path.to_str().ok_or("Command paths must be UTF-8")?;
        }
        Ok(Self {
            argv,
            executable,
            root: root.to_owned(),
            policy,
            sandbox: Arc::default(),
            developer_dir,
            fetch,
            broker: false,
            transcript: None,
            #[cfg(target_os = "macos")]
            proxy: None,
            review_required: true,
            denied_writes: Vec::new(),
            loopback: None,
            local_dev: None,
        })
    }

    pub(crate) fn resumable(&self) -> bool {
        self.fetch.is_none()
            && !self.broker
            && !self
                .local_dev
                .as_ref()
                .is_some_and(|(rule, _)| rule.serving())
    }

    fn execution_scope(&self, result: &mut Value) {
        if let Some((rule, timeout)) = &self.local_dev {
            result["local_dev"] = rule.scope(*timeout);
        }
        if let Some(policy) = &self.loopback {
            result["loopback"] = policy.scope();
        }
        if self.fetch.is_none()
            && self.policy != ExecutionPolicy::Sandbox(SandboxMode::ReadOnly)
            && !self.low_risk()
        {
            result["workspace_mutations_possible"] = json!(true);
        }
    }

    pub(crate) fn download_path(&self) -> Option<&str> {
        match self.argv.as_slice() {
            [_, flag, path, _] if self.fetch.is_some() && flag == "-o" => Some(path),
            _ => None,
        }
    }

    pub(crate) fn proxy_conflict(&self) -> Option<&'static str> {
        if self.policy == ExecutionPolicy::FullAccess {
            Some("full access")
        } else if self.broker {
            Some("the http_get broker")
        } else if self.fetch.is_some() {
            Some("a fixed GET")
        } else if self.loopback.is_some() {
            Some("the --allow-loopback relay")
        } else {
            None
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn reserved_ports(&self) -> impl Iterator<Item = u16> + '_ {
        self.local_dev
            .iter()
            .flat_map(|(rule, _)| rule.port().into_iter().chain(rule.excluded.iter().copied()))
    }

    pub(crate) fn enable_broker(&mut self) -> Result<(), PrepareError> {
        if self.policy == ExecutionPolicy::FullAccess
            || self.fetch.is_some()
            || self.loopback.is_some()
            || self.local_dev.is_some()
        {
            return Err(PrepareError::Refused(
                "http_get requires an ordinary sandboxed command".into(),
            ));
        }
        self.broker = true;
        Ok(())
    }

    pub(crate) fn enable_local_dev(
        &mut self,
        rule: &LocalDevPolicy,
        timeout: Duration,
    ) -> Result<(), PrepareError> {
        if self.broker {
            return Err(PrepareError::Refused(
                "http_get conflicts with --allow-local-dev. Omit http_get to use the command proxy or request a separate fixed GET.".into(),
            ));
        }
        if self.policy != ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite)
            || !rule.matches(&self.argv)
            || self.fetch.is_some()
            || self.loopback.is_some()
        {
            return Err(PrepareError::Refused(
                "Use --allow-local-dev with an eligible workspace-write command without a fixed GET or --allow-loopback.".into(),
            ));
        }
        self.local_dev = Some((Box::new(rule.clone()), timeout));
        Ok(())
    }

    pub(crate) fn enable_loopback(&mut self, policy: &LoopbackPolicy) -> Result<(), PrepareError> {
        if self.policy != ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite)
            || self.local_dev.is_some()
            || !policy.matches(&self.argv)
            || self.broker
            || self.fetch.is_some()
        {
            return Err(PrepareError::Refused(
                "Loopback requires the exact workspace-write command without a GET broker".into(),
            ));
        }
        self.loopback = Some(policy.clone());
        Ok(())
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
        if self.executable.invocation != self.executable.path
            && self.executable.invocation.to_str() != Some(&self.argv[0])
        {
            preview.push_str(&format!(
                "Invocation path = {:?}\n",
                self.executable.invocation
            ));
        }
        if self.executable.path.to_str() != Some(&self.argv[0]) {
            preview.push_str(&format!(
                "Resolved executable = {:?}\n",
                self.executable.path
            ));
        }
        let restrictions = match self.policy {
            _ if self.fetch.as_ref().is_some_and(Fetch::is_exa_search) => {
                "Exa Lite search POST. Redirects are disabled."
            }
            _ if self.fetch.is_some() => "Brokered HTTP(S) GET. Redirects are disabled.",
            ExecutionPolicy::Sandbox(SandboxMode::ReadOnly) => {
                "Read-only project; no direct network; scratch writes only."
            }
            _ if self.local_dev.is_some() => {
                "Writes to the live project and private scratch. No .git access. Children inherit the sandbox and direct local TCP permission. Cleanup stops the command’s process group. Detached children may continue running."
            }
            ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite) => {
                "Writes to the live project and private scratch; no direct network or .git access. Child processes inherit the sandbox. Cleanup stops the command’s process group. Detached children may continue running."
            }
            ExecutionPolicy::FullAccess => {
                "Full access to files, network and inherited environment."
            }
        };
        preview.push_str(restrictions);
        if self.resumable() {
            preview.push_str("\nThe command and its grants may continue between calls until exit, stop or task end.");
        }
        if !self.denied_writes.is_empty() {
            preview.push_str(&format!(
                "\nCommand writes blocked at {:?}",
                self.denied_writes
            ));
        }
        if self.broker {
            preview.push_str(
                "\nProject requests to the private HTTP(S) GET broker require separate approval.",
            );
        }
        let permissions = self
            .fetch
            .as_ref()
            .map(Fetch::scope)
            .or_else(|| self.loopback.as_ref().map(LoopbackPolicy::scope))
            .or_else(|| {
                self.local_dev
                    .as_ref()
                    .map(|(rule, timeout)| rule.scope(*timeout))
            });
        if self.loopback.is_some() {
            preview.push_str("\nRaw TCP relay for this command and children only. Other local programs can reach a listener. Connect permits data exchange with the service on that port.");
        }
        if let Some(scope) = &permissions {
            preview.push_str(&format!("\nRequested network destination = {scope}"));
        }
        ActionPlan {
            kind: "command",
            path: None,
            preview,
            evidence: json!({"executable":self.executable.path,"invocation":self.executable.invocation,
                "project_root":self.root, "working_directory":if self.fetch.is_some() { json!("private scratch") } else { json!(self.root) },
                "resumable":self.resumable(),"restrictions":restrictions,"denied_writes":self.denied_writes,"requested_network":permissions,"http_get_broker":self.broker,
                "effective_argv":self.fetch.as_ref().map(Fetch::args),"developer_dir":self.developer_dir,
                "executable_identity":[self.executable.dev,self.executable.ino,self.executable.ctime,self.executable.ctime_nsec]}),
        }
    }

    // Capture the path passed to Command and the file it resolved to. A
    // multi-call executable can behave differently under another name.
    pub(crate) fn invocation_identity(&self) -> Value {
        let path: PathBuf = self.executable.invocation.components().collect();
        json!([path, self.executable.dev, self.executable.ino])
    }

    // The normalized key can trigger review or block a replay. It never
    // substitutes for the original argv in policy, approval or execution.
    pub(crate) fn prepare_replay_identity(
        &mut self,
        resolve: impl Fn(&str) -> Option<ResolvedOperand>,
    ) -> ReplayIdentity {
        let identify = |program: usize, resolved: &Executable, is_shell: bool| {
            let args = &self.argv[program + 1..];
            let shell = is_shell.then(|| FileOperand::shell_options(args));
            // Review the unquoted invocation even when a symlink gives the
            // canonical replay key a different program name.
            let words = shell
                .as_ref()
                .and_then(|options| simple_shell_words(args, options))
                .unwrap_or_default();
            let simple = words
                .split_first()
                .and_then(|(name, rest)| {
                    let executable = resolve_executable(&self.root, name).ok()?;
                    Some(command_key(&executable.path, rest))
                })
                .unwrap_or_else(|| command_key(&resolved.path, args));
            let identity = ReplayIdentity {
                top_level_file: (self.executable.dev, self.executable.ino),
                program,
                file: (resolved.dev, resolved.ino),
                shell,
                simple,
                operand: FileOperand::parse(&resolved.path, is_shell, args, &resolve),
            };
            (identity, words)
        };
        let mut alias = None;
        let mut program = 0;
        let mut resolved = &self.executable;
        let mut inner;
        let mut wrapper = resolved.wrapper(&self.argv[1..]);
        while wrapper == Some(Wrapper::Env) {
            let mut next = program + 1;
            if self.argv.get(next).is_some_and(|arg| arg == "--") {
                next += 1;
            }
            let Some(name) = self.argv.get(next) else {
                break;
            };
            // Options and variable assignments can change what runs.
            if name.starts_with('-') || name.contains('=') {
                break;
            }
            let Ok(executable) = resolve_executable(&self.root, name) else {
                break;
            };
            // An invocation named env may be a PATH shim or just an alias for
            // another program. Look through it for sensitive command review,
            // but only unwrap a resolved env for refusal matching.
            if !resolved.path.ends_with("env") {
                alias.get_or_insert_with(|| identify(program, resolved, false).0);
            }
            program = next;
            inner = executable;
            resolved = &inner;
            wrapper = resolved.wrapper(&self.argv[program + 1..]);
        }
        let (identity, words) = identify(program, resolved, wrapper == Some(Wrapper::Shell));
        self.check_sensitive_command(&identity, &words);
        alias.unwrap_or(identity)
    }

    pub(crate) fn matches_replay(
        &self,
        current: &ReplayIdentity,
        previous: &Value,
        prior: Option<&ReplayIdentity>,
        same_file: impl Fn(&str, &str) -> bool,
    ) -> bool {
        let Some(argv) = previous["argv"].as_array() else {
            return false;
        };
        // Changing broker access does not undo a command refusal.
        if argv == &self.argv {
            return true;
        }
        let Some(prior) = prior else {
            return false;
        };
        // A wrapper name can be an alias for an unrelated executable. Always
        // compare the original file and arguments before the inferred command.
        if prior.top_level_file == current.top_level_file && argv[1..] == self.argv[1..] {
            return true;
        }
        if prior.simple == current.simple {
            return true;
        }
        if argv[prior.program] != self.argv[current.program] && prior.file != current.file {
            return false;
        }
        let old = &argv[prior.program + 1..];
        let new = &self.argv[current.program + 1..];
        if old == new {
            return true;
        }
        let shell_options = match (&prior.shell, &current.shell) {
            (Some(a), Some(b)) if a.flags == b.flags => {
                if let (Some(i), Some(j)) = (a.command, b.command) {
                    return old[i..] == new[j..];
                }
                true
            }
            _ => false,
        };
        let (Some(a), Some(b)) = (&prior.operand, &current.operand) else {
            return false;
        };
        // Only the optional terminator and file spelling may differ.
        if a.command != b.command
            || (!shell_options && old[..a.options] != new[..b.options])
            || (a.command == FileCommand::Grep && old[a.index - 1] != new[b.index - 1])
            || old[a.index + 1..] != new[b.index + 1..]
        {
            return false;
        }
        if let (Some(left), Some(right)) = (&a.resolved, &b.resolved) {
            // A rename can preserve the inode, and a patch can replace it.
            if left.file == right.file || left.path == right.path {
                return true;
            }
        }
        // Retain literal and normalized spelling checks without following
        // the previous command's symlinks again.
        old[a.index] == new[b.index]
            || old[a.index]
                .as_str()
                .is_some_and(|path| same_file(path, &new[b.index]))
    }

    pub(crate) fn needs_approval(&self, auto: bool) -> bool {
        if !auto {
            return !self.low_risk();
        }
        self.review_required
            || self.fetch.is_some()
            || self.broker
            || self.loopback.is_some()
            || self
                .local_dev
                .as_ref()
                .is_some_and(|(rule, _)| !rule.is_session())
    }

    fn check_sensitive_command(&mut self, identity: &ReplayIdentity, shell_words: &[String]) {
        // A literal leading program can still require review when the script
        // is too complex for a simple replay key, e.g. "rm -f *.o".
        let script = identity
            .shell
            .as_ref()
            .and_then(|shell| self.argv.get(identity.program + 1 + shell.command?));
        // A PATH shim can have a different name from the command it implements.
        self.review_required =
            sensitive_command(self.argv[identity.program..].iter().map(String::as_str))
                || sensitive_command(shell_words.iter().map(String::as_str))
                || sensitive_command(identity.simple.iter().map(String::as_str))
                || script.is_some_and(|s| sensitive_command(s.split_ascii_whitespace()));
    }

    fn low_risk(&self) -> bool {
        // Only fixed argument shapes for known system binaries. An absolute alias,
        // command option, filename or wrapper never qualifies for this exemption.
        !self.broker
            && self.loopback.is_none()
            && self.local_dev.is_none()
            && (matches!((self.executable.path.to_str(), self.argv.as_slice()),
            (Some("/bin/ls"), [name]) if name == "ls" || name == "/bin/ls")
                || matches!((self.executable.path.to_str(), self.argv.as_slice()),
            (Some("/bin/pwd"), [name]) if name == "pwd" || name == "/bin/pwd"))
    }

    fn check_executable(&self) -> Result<(), String> {
        let changed = "Command executable changed after preview; command not run";
        if resolve_command(&self.root, &self.argv[0], self.fetch.as_ref()).map_err(|_| changed)?
            != self.executable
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
    wrap_sandbox(root, scratch, argv, SandboxMode::ReadOnly, None, None, None)
}

fn quote(path: &Path) -> String {
    serde_json::to_string(path.to_str().expect("validated sandbox path")).unwrap()
}

// Seatbelt checks resolved paths, so one literal covers the config and
// symlinks to it. A hard link has a separate path that this rule cannot
// cover. Check the target again for every launch, even outside the project.
fn config_read_denial(path: &Path) -> Result<String, String> {
    let inspect_error = |e| format!("Cannot check Cognix configuration before command launch: {e}");
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(inspect_error(e)),
    };
    let metadata = target.symlink_metadata().map_err(inspect_error)?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(
            "Cognix configuration must be a regular file with one hard link; command not run"
                .into(),
        );
    }
    target.to_str().ok_or("Sandbox paths must be UTF-8")?;
    Ok(format!("(deny file-read* (literal {}))", quote(&target)))
}

const GIT_FILTER: &str = r#"(regex #"/[.][gG][iI][tT](/|$)")"#;

fn sandbox_profile(
    root: &Path,
    scratch: &Path,
    mode: SandboxMode,
    config: Option<&Path>,
    extensions: &str,
) -> Result<String, String> {
    for path in [root, scratch] {
        path.to_str().ok_or("Sandbox paths must be UTF-8")?;
    }
    let config = config
        .map(config_read_denial)
        .transpose()?
        .unwrap_or_default();
    let workspace = match mode {
        SandboxMode::ReadOnly => String::new(),
        SandboxMode::WorkspaceWrite => format!(
            "(allow process-fork) (allow signal (target same-sandbox)) \
             (deny syscall-unix (syscall-number SYS_setsid SYS_setpgid) (with errno EPERM)) \
             (allow file-write* (subpath {})) (deny file-write* (literal {})) (deny file-link)",
            quote(root),
            quote(root)
        ),
    };
    // Keep the explicit metadata grant so directory listings can stat .git
    // even though the file-read* denial below protects its contents.
    Ok(format!(
        r#"(version 1) (deny default) (allow process-exec) (allow sysctl-read) (allow file-read-metadata)
           (allow file-read*)
           (allow file-write* (subpath {}) (literal "/dev/null")) {workspace}
           {extensions}
           {config}
           (deny file-read* file-write* {GIT_FILTER})"#,
        quote(scratch)
    ))
}

fn wrap_sandbox(
    root: &Path,
    scratch: &Path,
    argv: &[String],
    mode: SandboxMode,
    socket: Option<&Path>,
    loopback: Option<&loopback::Paths>,
    restrictions: Option<&str>,
) -> Result<Vec<String>, String> {
    sandbox_available()?;
    let broker = socket.map_or_else(String::new, |path| {
        format!(
            "(allow network-outbound (remote unix-socket (path {})))",
            quote(path)
        )
    });
    let relay = loopback.map(loopback::Paths::profile).unwrap_or_default();
    let restrictions = restrictions.unwrap_or_default();
    let profile = sandbox_profile(
        root,
        scratch,
        mode,
        crate::cli::config_path().as_deref(),
        &format!("{broker} {relay} {restrictions}"),
    )?;
    let mut out = vec!["/usr/bin/sandbox-exec".into(), "-p".into(), profile];
    out.extend_from_slice(argv);
    Ok(out)
}

fn validate_project_reads(
    root: &Path,
    cancel: &Cancellation,
    deadline: Instant,
) -> Result<(), PrepareError> {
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
                return Err(PrepareError::Refused("Project contains a file with multiple hard links; command not run. Use an ordinary copy of the file instead".into()));
            }
            if info.is_dir() {
                directories.push(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn descriptor_buffer(pid: i32) -> std::io::Result<Vec<libc::proc_fdinfo>> {
    // Allocate before fork. The kernel includes spare entries in its size estimate;
    // if other threads outgrow it before fork, the child fails closed below.
    let bytes =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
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
// Some(true) means a successful exit, None means still running.
fn command_exit(pid: i32) -> std::io::Result<Option<bool>> {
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
            Ok(None)
        } else {
            Err(error)
        };
    }
    Ok((info.si_pid != 0).then_some(info.si_code == libc::CLD_EXITED && info.si_status == 0))
}

#[derive(Clone, Copy)]
struct Group(i32);

impl Group {
    #[cfg(target_os = "macos")]
    fn contains(self, pid: i32) -> bool {
        pid > 1 && unsafe { libc::getpgid(pid) } == self.0
    }

    #[cfg(target_os = "macos")]
    fn owns_peer(self, socket: &impl AsRawFd) -> bool {
        unsafe extern "C" {
            fn cognix_peer_pid(fd: i32) -> i32;
        }
        self.contains(unsafe { cognix_peer_pid(socket.as_raw_fd()) })
    }

    #[cfg(not(target_os = "macos"))]
    fn owns_peer(self, _: &impl AsRawFd) -> bool {
        false
    }
}

enum RunningCommand {
    Local(Child),
    #[cfg(target_os = "macos")]
    Workspace(workspace::Job),
}

impl RunningCommand {
    fn spawn(command: Command, _prepared: &PreparedCommand) -> Result<(fs::File, Self), String> {
        #[cfg(target_os = "macos")]
        if _prepared.policy == ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite)
            && _prepared.fetch.is_none()
        {
            let (reader, job) = workspace::Job::spawn(command)?;
            return Ok((reader, Self::Workspace(job)));
        }
        let (reader, child) = spawn_captured(command)?;
        Ok((reader, Self::Local(child)))
    }

    fn id(&self) -> i32 {
        match self {
            Self::Local(child) => child.id() as i32,
            #[cfg(target_os = "macos")]
            Self::Workspace(job) => job.id(),
        }
    }

    fn exited(&mut self) -> std::io::Result<bool> {
        #[cfg(target_os = "macos")]
        return command_exit(self.id()).map(|status| status.is_some());
        #[cfg(not(target_os = "macos"))]
        {
            let Self::Local(child) = self;
            child.try_wait().map(|status| status.is_some())
        }
    }
}

fn spawn_captured(mut command: Command) -> Result<(fs::File, Child), String> {
    // One pipe keeps stdout/stderr ordering and permits a single combined byte cap.
    let (reader, writer) = std::io::pipe().map_err(|e| e.to_string())?;
    command
        .stdout(writer.try_clone().map_err(|e| e.to_string())?)
        .stderr(writer);
    let child = spawn_isolated(command)?;
    Ok((OwnedFd::from(reader).into(), child))
}

fn spawn_isolated(mut command: Command) -> Result<Child, String> {
    #[cfg(target_os = "macos")]
    let mut descriptors = descriptor_buffer(std::process::id() as i32)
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
    command
        .spawn()
        .map_err(|e| format!("Command launch failed: {e}"))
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
    let captured = capture(&prepared, cancel, timeout, limit, broker, false, None);
    let (mut result, output) = match captured {
        Err(error) if prepared.local_dev.is_some() => {
            let mut result = unexecuted("not_run");
            result["error"] = json!(error.chars().take(1000).collect::<String>());
            (result, Vec::new())
        }
        other => other?,
    };
    if result["executed"] != true {
        if let Some((rule, _)) = &prepared.local_dev {
            result["local_dev"] = rule.scope(timeout);
        }
    } else {
        if prepared.transcript.is_some() {
            return Ok(result);
        }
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

pub(crate) fn capture_response(
    prepared: PreparedCommand,
    cancel: &Cancellation,
    timeout: Duration,
    header: Option<std::io::PipeReader>,
) -> Result<(Value, Option<BrokerResponse>), String> {
    let fetch = prepared
        .fetch
        .as_ref()
        .ok_or("Missing approved network request")?;
    let (mut result, bytes) = capture(
        &prepared,
        cancel,
        timeout,
        MAX_BROKER_OUTPUT,
        None,
        true,
        header,
    )?;
    if result["status"] == "passed" {
        match fetch.broker_response(&bytes) {
            Ok(reply) => return Ok((result, Some(reply))),
            Err(error) => {
                result["status"] = json!("failed");
                result["error"] = json!(error);
            }
        }
    }
    // Only recover the status from the bounded capture, never relay rejected headers or body.
    if let Some((status, _)) = final_response(&bytes) {
        result["http_status"] = json!(status);
    }
    Ok((result, None))
}

fn private_scratch(root: &Path) -> Result<(tempfile::TempDir, PathBuf), String> {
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
    Ok((temp, scratch))
}

fn sandbox_environment(command: &mut Command, scratch: &Path) -> Result<(), String> {
    let scratch_str = scratch.to_str().ok_or("Non-UTF8 scratch")?;
    command.env_clear().envs([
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
        // Each fresh HOME would otherwise prompt npm to check for updates.
        ("npm_config_update_notifier", "false"),
    ]);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    Ok(())
}

/// Only the fixed client runs here. It never receives a project path, a
/// writable project descriptor, or any command-supplied options.
pub(crate) fn start_download(
    prepared: &PreparedCommand,
) -> Result<(Child, tempfile::TempDir), String> {
    let fetch = prepared.fetch.as_ref().ok_or("Missing approved download")?;
    let (temp, scratch) = private_scratch(&prepared.root)?;
    let mut command = Command::new(&prepared.executable.invocation);
    sandbox_environment(&mut command, &scratch)?;
    command
        .current_dir(scratch)
        .args(fetch.download_args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    prepared.check_executable()?;
    Ok((spawn_isolated(command)?, temp))
}

fn capture(
    prepared: &PreparedCommand,
    cancel: &Cancellation,
    timeout: Duration,
    limit: usize,
    broker: Option<(&Path, &Cancellation)>,
    broker_reply: bool,
    header: Option<std::io::PipeReader>,
) -> Result<(Value, Vec<u8>), String> {
    let root = &prepared.root;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or("Command timeout is too large")?;
    if cancel.is_canceled() {
        return Ok((unexecuted("canceled"), Vec::new()));
    }
    let paths = prepared
        .loopback
        .as_ref()
        .map(|grant| loopback::Paths::new(grant, root))
        .transpose()
        .map_err(|e| format!("Cannot prepare loopback sockets: {e}"))?;
    #[cfg(target_os = "macos")]
    let mut local_dev = prepared
        .local_dev
        .as_ref()
        .map(|(rule, _)| local_dev::Session::prepare(rule, root, cancel))
        .transpose()?;
    let mut temporary = None;
    let mut sandbox = None;
    let mut command = Command::new(&prepared.executable.invocation);
    command.current_dir(root).stdin(Stdio::null());
    if let ExecutionPolicy::Sandbox(mode) = prepared.policy {
        let (temp, scratch) = private_scratch(root)?;
        if let Some(fetch) = &prepared.fetch {
            // Only the fixed system HTTP client gets network access. No proposed
            // flags, workspace cwd, proxy settings or user configuration cross
            // this boundary. The reviewed URL is the only outbound request.
            command.current_dir(&scratch).args(if broker_reply {
                fetch.broker_args(header.is_some())
            } else {
                fetch.args()
            });
            if let Some(reader) = header {
                command.stdin(reader);
            }
        } else {
            let validation = validate_project_reads(root, cancel, deadline);
            if cancel.is_canceled() {
                return Ok((unexecuted("canceled"), Vec::new()));
            }
            if Instant::now() >= deadline {
                return Ok((unexecuted("limit_reached"), Vec::new()));
            }
            if let Err(error @ PrepareError::Refused(_)) = validation {
                return Ok((error.result("run_command", cancel), Vec::new()));
            }
            validation?;
            let mut argv = prepared.argv.clone();
            argv[0] = prepared
                .executable
                .invocation
                .to_str()
                .ok_or("Non-UTF8 command path")?
                .into();
            let mut restrictions = String::new();
            #[cfg(target_os = "macos")]
            if let Some(session) = &local_dev {
                restrictions.push_str(&session.profile(root, &scratch)?);
            }
            #[cfg(target_os = "macos")]
            if let Some(proxy) = &prepared.proxy {
                restrictions.push_str(&proxy.profile());
            }
            // Enforce the literal patch refusal for the entire process tree.
            for path in &prepared.denied_writes {
                restrictions.push_str(&format!(" (deny file-write* (literal {}))", quote(path)));
            }
            let wrapped = wrap_sandbox(
                root,
                &scratch,
                &argv,
                mode,
                broker.map(|(socket, _)| socket),
                paths.as_ref(),
                Some(&restrictions),
            )?;
            command = Command::new(&wrapped[0]);
            command
                .current_dir(root)
                .stdin(Stdio::null())
                .args(&wrapped[1..]);
        }
        sandbox_environment(&mut command, &scratch)?;
        #[cfg(target_os = "macos")]
        if let Some(proxy) = &prepared.proxy {
            proxy.configure(&mut command);
        }
        if let Some((path, _)) = broker {
            command.env("COGNIX_HTTP_SOCKET", path);
        }
        #[cfg(target_os = "macos")]
        if let Some(session) = &local_dev {
            session.configure(&mut command);
            // Keep Homebrew Node independent of host OpenSSL configuration.
            command.env("OPENSSL_CONF", "/dev/null");
        }
        if let Some(paths) = &paths {
            paths.configure(&mut command);
        }
        // PYTHONPATH holds the local-dev helper directory shared with Node.
        // All proxy aliases carry the same URL, so one of them suffices.
        let assignments = command
            .get_envs()
            .filter_map(|(key, value)| {
                let name = key.to_str()?;
                match name {
                    "HTTPS_PROXY"
                    | "PYTHONPATH"
                    | "COGNIX_HTTP_SOCKET"
                    | "COGNIX_TCP_PORT"
                    | "COGNIX_LOOPBACK_LISTEN"
                    | "COGNIX_LOOPBACK_CONNECT" => {
                        Some((name.to_owned(), value?.to_str()?.to_owned()))
                    }
                    _ => None,
                }
            })
            .collect();
        sandbox = Some(SandboxEnvironment {
            scratch,
            assignments,
            listener_requests: Vec::new(),
        });
        if let Some(developer_dir) = prepared.developer_dir {
            command.env("DEVELOPER_DIR", developer_dir);
        }
        temporary = Some(temp);
    } else {
        command
            .env_remove("BRAVE_SEARCH_API_KEY")
            .env_remove("EXA_API_KEY")
            .args(&prepared.argv[1..]);
    }
    let mut relay = paths
        .as_ref()
        .map(loopback::Paths::start)
        .transpose()
        .map_err(|e| format!("Cannot start approved loopback relay; command not run: {e}"))?;
    // Refuse to launch if the submitted path no longer resolves to the approved executable.
    let executable_check = prepared.check_executable();
    if cancel.is_canceled() {
        return Ok((unexecuted("canceled"), Vec::new()));
    }
    if Instant::now() >= deadline {
        return Ok((unexecuted("limit_reached"), Vec::new()));
    }
    executable_check?;
    let (mut reader, mut child) = RunningCommand::spawn(command, prepared)?;
    #[cfg(test)]
    boundary("spawned");
    // A signal handler only sets an atomic flag: spawn ownership, commit and ledger
    // updates cannot be unwound by SIGINT, even at the return from spawn/rename.
    let pid = child.id();
    if let Some(relay) = &mut relay {
        relay.attach(Group(pid));
    }
    #[cfg(target_os = "macos")]
    {
        let group = match &child {
            RunningCommand::Local(_) => None,
            RunningCommand::Workspace(job) => {
                if let Some(session) = &mut local_dev {
                    session.attach(job);
                }
                Some(job.group())
            }
        };
        if let Some(proxy) = &prepared.proxy {
            proxy.attach(proxy::Owner { group, pid });
        }
    }
    let transcript = prepared.transcript.as_deref();
    if let Some(log) = transcript {
        let mut started = json!({"status":"running","executed":true,"pid":pid,"exit_code":null});
        prepared.execution_scope(&mut started);
        let _ = log.started.set(started);
    }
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
    #[cfg(target_os = "macos")]
    let mut verification = None;
    #[cfg(target_os = "macos")]
    let mut finishing_http = false;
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
        if transcript.map_or_else(
            || Instant::now() >= deadline,
            |log| log.approval_expired(timeout),
        ) {
            state = Some("limit_reached");
            break;
        }
        #[cfg(target_os = "macos")]
        if let Some(session) = &mut local_dev {
            match session.poll(finishing_http) {
                Ok(Some(response)) => {
                    verification = Some(response);
                    drain_after_cleanup = true;
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    io_error = Some(error);
                    drain_after_cleanup = true;
                    break;
                }
            }
        }
        if relay.as_ref().is_some_and(loopback::Relay::finished) {
            break;
        }
        let mut buf = [0u8; 4096];
        match reader.read(&mut buf) {
            Ok(0) => eof = true,
            Ok(n) if transcript.is_some() => {
                if let Err(error) = (&transcript.unwrap().file).write_all(&buf[..n]) {
                    io_error = Some(format!("Cannot save command output: {error}"));
                    break;
                }
            }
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
            #[cfg(target_os = "macos")]
            Ok(true) if finishing_http => {}
            Ok(true) => {
                #[cfg(target_os = "macos")]
                if let Some(proxy) = &prepared.proxy {
                    proxy.stop();
                }
                // A descendant can hold the output pipe after the leader exits.
                if let Some((_, network_lifetime)) = broker {
                    network_lifetime.cancel();
                }
                #[cfg(target_os = "macos")]
                if let RunningCommand::Workspace(_) = &child {
                    // A clean exit can precede the probe reading the final bytes.
                    // Keep polling under the same deadline, cancellation and output cap.
                    if local_dev
                        .as_ref()
                        .is_some_and(local_dev::Session::request_started)
                        && matches!(command_exit(pid), Ok(Some(true)))
                    {
                        finishing_http = true;
                        continue;
                    }
                    drain_after_cleanup = !eof;
                    break;
                }
                if eof || transcript.is_some() {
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
    #[cfg(target_os = "macos")]
    if let Some(proxy) = &prepared.proxy {
        proxy.stop();
    }
    if let Some(relay) = &mut relay {
        if let Err(error) = relay.stop() {
            io_error = Some(format!("Loopback relay failed: {error}"));
        }
    }
    // Always reap; no cancellation check may bypass cleanup or lose launch evidence.
    if let Some((_, network_lifetime)) = broker {
        network_lifetime.cancel();
    }
    #[cfg(test)]
    boundary("cleanup");
    #[cfg(target_os = "macos")]
    let mut host_stopped_leader = false;
    let (exit, cleanup_error) = match &mut child {
        RunningCommand::Local(child) => {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            (child.wait().map(Some), None)
        }
        #[cfg(target_os = "macos")]
        RunningCommand::Workspace(job) => {
            if let Some(session) = &mut local_dev {
                session.stop_probe();
                if let Some(env) = &mut sandbox {
                    session.record_ports(env);
                }
                if session.serving() && verification.is_none() && io_error.is_none() {
                    io_error = Some(
                        if state.is_some() {
                            "Server HTTP verification interrupted before completion"
                        } else {
                            "Server exited before HTTP verification completed"
                        }
                        .into(),
                    );
                }
            }
            match job.stop(verification.is_some()) {
                Ok((status, sent)) => {
                    host_stopped_leader = sent;
                    (Ok(Some(status)), None)
                }
                Err(error) => (Ok(None), Some(error)),
            }
        }
    };
    if let Some(env) = sandbox {
        let _ = prepared.sandbox.set(env);
    }
    // Drain buffered output without waiting for EOF. A detached descendant
    // may still have the pipe open. Bound the drain even for a continuous writer.
    if let Some(log) = transcript {
        if !eof && nonblocking >= 0 && cleanup_error.is_none() {
            if let Err(error) = std::io::copy(
                &mut Read::by_ref(&mut reader).take(1024 * 1024),
                &mut &log.file,
            ) {
                if error.kind() != std::io::ErrorKind::WouldBlock {
                    io_error = Some(error.to_string());
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    if transcript.is_none() && drain_after_cleanup && cleanup_error.is_none() {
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
    #[cfg(target_os = "macos")]
    if let Some(session) = local_dev.as_ref().filter(|s| s.serving()) {
        if let Some(endpoint) = session.http_endpoint() {
            result["http_endpoint"] = json!(endpoint);
        }
        result["server_stopped"] = json!(state != Some("cleanup_failed"));
    }
    #[cfg(target_os = "macos")]
    if let Some((status, matched)) = verification {
        result["http_status"] = json!(status);
        result["body_matched"] = json!(matched);
        if state.is_none() && io_error.is_none() {
            if status != 200 || !matched {
                result["status"] = json!("failed");
                io_error = Some(format!(
                    "Expected HTTP 200 and configured body text, got HTTP {status}, body matched: {matched}"
                ));
            } else if host_stopped_leader {
                result["status"] = json!("passed");
            }
        }
    }
    prepared.execution_scope(&mut result);
    if transcript.is_some() && state == Some("limit_reached") {
        result["limit"] = json!("destination approval time");
    }
    if let Some(error) = io_error {
        result["error"] = json!(error);
    }
    drop(temporary);
    Ok((result, output))
}

#[test]
fn replay_preserves_opposing_shell_switches() {
    let flags = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        FileOperand::shell_options(&args).flags
    };
    assert_eq!(flags(&["-eu", "+e", "-c"]), flags(&["-ce", "+e", "-u"]));
    assert_eq!(flags(&["-eu", "-e", "-c"]), flags(&["-ce", "-u"]));
    assert_ne!(flags(&["-e", "+e", "-c"]), flags(&["+e", "-e", "-c"]));
    assert_ne!(flags(&["-ec"]), flags(&["+e", "-c"]));
}

#[test]
fn replay_recognizes_only_interpreter_script_paths() {
    // Exercise the parser even on hosts without either interpreter installed.
    let operand = |program: &str, argv: &[&str]| {
        let args: Vec<_> = argv.iter().map(|s| s.to_string()).collect();
        FileOperand::parse(Path::new(program), false, &args, &|_| None)
            .map(|file| (file.options, args[file.index].clone()))
    };
    assert_eq!(
        operand(
            "node",
            &["--openssl-config=/dev/null", "--", "app.cjs", "./file"]
        ),
        Some((1, "app.cjs".into()))
    );
    assert_eq!(
        operand("python3.15", &["-IB", "app.py", "--", "./file"]),
        Some((1, "app.py".into()))
    );
    for (program, flag) in [
        ("node", "-e"),
        ("node", "--print"),
        ("node", "inspect"),
        ("python3", "-Ic"),
        ("python", "-m"),
        ("python3.15-config", "-I"),
    ] {
        assert_eq!(operand(program, &[flag, "file"]), None, "{program} {flag}");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod descriptor_tests {
    use super::*;

    #[test]
    fn descriptor_sanitization_fails_closed_and_preserves_spawn_errors() {
        // An undersized list must abort spawn; it cannot silently omit handles.
        let mut small = descriptor_buffer(std::process::id() as i32).unwrap();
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
        let mut descriptors = descriptor_buffer(std::process::id() as i32).unwrap();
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
