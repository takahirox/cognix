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

mod effects;
mod local_dev;
mod loopback;
mod routine;
#[cfg(test)]
mod runtime_read_tests;
#[cfg(target_os = "macos")]
mod workspace;
pub(crate) use effects::{CommandEffects, Effect};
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

// Executable resolution and Seatbelt reads are independent policies, even
// where the same installation supplies both programs and libraries.
const TRUSTED_EXECUTABLE_DIRS: &[&str] = &[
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
const HOMEBREW_ETC: &str = "/opt/homebrew/etc";

struct RuntimeReads {
    directories: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

impl RuntimeReads {
    fn new(mode: SandboxMode, homebrew_etc: &Path) -> Self {
        let workspace = mode == SandboxMode::WorkspaceWrite;
        let directories = RUNTIME_DIRS
            .iter()
            .copied()
            .chain(workspace.then_some(SYSTEM_RUBY_GEMS))
            .filter_map(|dir| fs::canonicalize(dir).ok())
            .collect();
        let files = if workspace {
            openssl_configs(homebrew_etc)
        } else {
            Vec::new()
        };
        Self { directories, files }
    }

    fn contains(&self, file: &Path) -> bool {
        self.directories.iter().any(|dir| file.starts_with(dir))
            || self.files.iter().any(|path| path == file)
    }
}

// Check saved credentials against the widest sandbox read policy.
pub(crate) fn runtime_can_read(file: &Path) -> bool {
    RuntimeReads::new(SandboxMode::WorkspaceWrite, Path::new(HOMEBREW_ETC)).contains(file)
}

// Homebrew Node loads this file before running JavaScript. Grant only an
// installed regular file, never a directory or an alias to unrelated data.
fn openssl_configs(etc: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if etc.canonicalize().ok().as_deref() != Some(etc) {
        return files;
    }
    let Ok(entries) = fs::read_dir(etc) else {
        return files;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let versioned = name.strip_prefix("openssl@").is_some_and(|version| {
            version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        });
        if !(name == "openssl" || versioned) || !entry.file_type().is_ok_and(|ty| ty.is_dir()) {
            continue;
        }
        let file = entry.path().join("openssl.cnf");
        // Keep the literal and the canonical path checked for saved keys identical.
        if file
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1)
            && file.canonicalize().as_ref().ok() == Some(&file)
        {
            files.push(file);
        }
    }
    files
}

pub fn parse_command(text: &str) -> Result<Vec<String>, String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| format!("--allow-command needs JSON argv: {e}"))?;
    let argv = schema::argv(&v)?;
    resolve_executable(&argv[0]).map_err(|e| format!("--allow-command: {e}"))?;
    Ok(argv)
}

fn resolve_executable(program: &str) -> Result<(PathBuf, PathBuf, fs::Metadata), PrepareError> {
    let path = Path::new(program);
    let candidates = if path.is_absolute() {
        vec![path.to_owned()]
    } else if program.is_empty() || program.contains('/') || matches!(program, "." | "..") {
        return Err(PrepareError::Refused(
            "Use a bare command name or an absolute executable path".into(),
        ));
    } else {
        COMMAND_PATH
            .split(':')
            .map(|dir| Path::new(dir).join(path))
            .collect()
    };
    let mut untrusted = false;
    for invocation in candidates {
        let Ok(canonical) = invocation.canonicalize() else {
            continue;
        };
        let Ok(metadata) = canonical.symlink_metadata() else {
            continue;
        };
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        if trusted_executable_path(&canonical) {
            return Ok((invocation, canonical, metadata));
        }
        untrusted = true;
    }
    if untrusted {
        return Err(PrepareError::Refused(
            "Executable must resolve to a file in a documented system runtime directory".into(),
        ));
    }
    let missing = if path.is_absolute() {
        "Command not found or not executable at the given absolute path"
    } else {
        "Command not found in /usr/bin, /bin or /opt/homebrew/bin. Use an installed command or an eligible absolute path"
    };
    Err(missing.into())
}

fn trusted_executable_path(canonical: &Path) -> bool {
    TRUSTED_EXECUTABLE_DIRS
        .iter()
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .any(|dir| canonical.starts_with(dir))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecutionPolicy {
    Sandbox(SandboxMode),
    FullAccess,
}

pub(crate) struct ReplayIdentity {
    program: usize,
    file: (u64, u64),
    shell: Option<ShellOptions>,
    script: Option<ShellReplay>,
    operand: Option<FileOperand>,
    pub effects: CommandEffects,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileCommand {
    Script,
    Cat,
    Grep,
    ObjectBuild,
}

pub(crate) struct ResolvedOperand {
    pub path: String,
    pub existing: (u64, u64),
    pub missing: PathBuf,
}

impl ResolvedOperand {
    pub fn matches(&self, other: &Self) -> bool {
        // A rename can preserve the inode, and a patch can replace it.
        self.path == other.path
            || (self.existing == other.existing && self.missing == other.missing)
    }
}

struct ShellOptions {
    flags: Vec<(u8, u8)>,
    command: Option<usize>,
}

struct ShellReplay {
    key: String,
    redirects: Vec<(String, Option<ResolvedOperand>)>,
}

impl ShellReplay {
    fn new(script: &str, resolve: &impl Fn(&str) -> Option<ResolvedOperand>) -> Self {
        let (key, paths) = shell_replay_key(script);
        let redirects = paths
            .into_iter()
            .map(|path| {
                let target = resolve(&path);
                (path, target)
            })
            .collect();
        Self { key, redirects }
    }

    fn matches(&self, other: &Self, same_file: impl Fn(&str, &str) -> bool) -> bool {
        self.key == other.key
            && self.redirects.len() == other.redirects.len()
            && self
                .redirects
                .iter()
                .zip(&other.redirects)
                .all(|((left, a), (right, b))| {
                    left == right
                        || a.as_ref()
                            .zip(b.as_ref())
                            .is_some_and(|(a, b)| a.matches(b))
                        || same_file(left, right)
                })
    }
}

// Only literal redirection operands are paths. Keep all other words and
// operators in place, including quotes around data and dynamic expressions.
fn shell_replay_key(script: &str) -> (String, Vec<String>) {
    // Here-document bodies can contain significant unquoted whitespace.
    if script.contains("<<") {
        return (script.trim_end_matches('\n').to_owned(), Vec::new());
    }
    let mut key = String::new();
    let mut redirects = Vec::new();
    let mut redirect = false;
    let mut finish_redirect = |key: &mut String, start: usize| {
        let word = &key[start..];
        if word.is_empty() || word.contains(['$', '`', '*', '?', '[', '~', '{']) {
            return;
        }
        if let Some([path]) = shlex::split(word).as_deref() {
            redirects.push(path.clone());
            key.truncate(start);
            key.push('\0'); // Impossible in argv, preserves the operand position.
        }
    };
    let mut chars = script.chars().peekable();
    let mut quote = None;
    let mut pending = None;
    let mut word_start = 0;
    while let Some(c) = chars.next() {
        if quote.is_none() {
            if redirect
                && matches!(
                    c,
                    ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | '(' | ')'
                )
            {
                finish_redirect(&mut key, word_start);
                redirect = false;
            }
            match c {
                ' ' | '\t' => {
                    pending.get_or_insert(' ');
                    continue;
                }
                '\n' | ';' => {
                    pending = Some(';');
                    continue;
                }
                '&' | '|' => {
                    pending = None;
                    key.push(c);
                    let paired = chars.next_if(|&next| next == c || (c == '|' && next == '&'));
                    key.extend(paired);
                    word_start = key.len();
                    // A pipeline or conditional may continue on the next
                    // line. Keep a separate redirection distinct from &>.
                    let continuation = c == '|' || paired.is_some();
                    while chars
                        .next_if(|&ch| matches!(ch, ' ' | '\t') || continuation && ch == '\n')
                        .is_some()
                    {
                        if !continuation && chars.peek() == Some(&'>') {
                            pending = Some(' ');
                        }
                    }
                    continue;
                }
                '<' | '>' => {
                    // Only an adjacent unquoted number selects a descriptor.
                    // Keep "echo 2 >out" distinct from "echo 2>out".
                    let word = &key[word_start..];
                    if pending == Some(' ') && !word.bytes().all(|b| b.is_ascii_digit()) {
                        pending = None;
                    }
                    while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
                }
                _ => {}
            }
        }
        if let Some(separator) = pending.take() {
            if !key.is_empty() {
                key.push(separator);
            }
            word_start = key.len();
        }
        key.push(c);
        if quote.is_none() && matches!(c, '<' | '>') {
            word_start = key.len();
            redirect = true;
        }
        if c == '\\' && quote != Some('\'') {
            key.extend(chars.next());
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
        }
    }
    if redirect {
        finish_redirect(&mut key, word_start);
    }
    (key, redirects)
}

struct FileOperand {
    command: FileCommand,
    options: usize,
    index: usize,
    resolved: Option<ResolvedOperand>,
    output: Option<ResolvedOperand>,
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
    fn shell_options(executable: &Path, args: &[String]) -> Option<ShellOptions> {
        if !matches!(
            executable.to_str(),
            Some("/bin/sh" | "/bin/bash" | "/bin/zsh")
        ) {
            return None;
        }
        let n = Self::short_options(args, &['-', '+'], b"cefnuvx");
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
        Some(ShellOptions { flags, command })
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
        args: &[String],
        resolve: &impl Fn(&str) -> Option<ResolvedOperand>,
    ) -> Option<Self> {
        let name = executable.file_name()?.to_str()?;
        let (command, options) = match executable.to_str()? {
            "/bin/sh" | "/bin/bash" | "/bin/zsh" => (
                FileCommand::Script,
                Self::short_options(args, &['-', '+'], b"efnuvx"),
            ),
            "/bin/cat" => (FileCommand::Cat, 0),
            "/usr/bin/grep" => (FileCommand::Grep, usize::from(args.first()? == "-n")),
            "/usr/bin/clang" if args.first()? == "-c" => (FileCommand::ObjectBuild, 1),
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
            (FileCommand::ObjectBuild, [source, flag, output])
                if !terminated
                    && flag == "-o"
                    && !source.starts_with('@')
                    && !output.starts_with('@') =>
            {
                start
            }
            _ => return None,
        };
        let file = &args[index];
        (file != "-" && (terminated || !file.starts_with('-'))).then(|| Self {
            command,
            options,
            index,
            resolved: resolve(file),
            output: if command == FileCommand::ObjectBuild {
                resolve(&args[index + 2])
            } else {
                None
            },
        })
    }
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
    pub(crate) routine_approved: bool,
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
            routine_approved: false,
            loopback: None,
            local_dev: None,
        })
    }

    pub(crate) fn enable_broker(&mut self) -> Result<(), String> {
        if self.policy == ExecutionPolicy::FullAccess
            || self.fetch.is_some()
            || self.loopback.is_some()
            || self.local_dev.is_some()
        {
            return Err("http_get requires an ordinary sandboxed command".into());
        }
        self.broker = true;
        Ok(())
    }

    pub(crate) fn enable_local_dev(
        &mut self,
        rule: &LocalDevPolicy,
        timeout: Duration,
    ) -> Result<(), String> {
        if self.policy != ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite)
            || !rule.matches(&self.argv)
            || self.broker
            || self.fetch.is_some()
            || self.loopback.is_some()
        {
            return Err("Direct TCP requires the exact workspace-write command without a GET broker or relay".into());
        }
        self.local_dev = Some((Box::new(rule.clone()), timeout));
        Ok(())
    }

    pub(crate) fn enable_loopback(&mut self, policy: &LoopbackPolicy) -> Result<(), String> {
        if self.policy != ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite)
            || self.local_dev.is_some()
            || !policy.matches(&self.argv)
            || self.broker
            || self.fetch.is_some()
        {
            return Err(
                "Loopback requires the exact workspace-write command without a GET broker".into(),
            );
        }
        self.loopback = Some(policy.clone());
        Ok(())
    }

    fn resolve(
        root: &Path,
        policy: ExecutionPolicy,
        program: &str,
        fetch: bool,
    ) -> Result<(PathBuf, PathBuf, fs::Metadata), PrepareError> {
        if let ExecutionPolicy::Sandbox(_) = policy {
            return resolve_executable(if fetch { CURL } else { program });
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
            _ if self.fetch.as_ref().is_some_and(Fetch::is_exa_search) => {
                "Exa Lite search POST. Redirects are disabled."
            }
            _ if self.fetch.is_some() => "Brokered HTTP(S) GET. Redirects are disabled.",
            ExecutionPolicy::Sandbox(SandboxMode::ReadOnly) => {
                "Read-only project; no network; scratch writes only."
            }
            _ if self.local_dev.is_some() => {
                "Writes to the live project and private scratch. No .git access. Children inherit the sandbox and direct local TCP permission and are stopped with the command."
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
            evidence: json!({"executable":self.executable,"invocation":self.invocation,
                "project_root":self.root, "working_directory":if self.fetch.is_some() { json!("private scratch") } else { json!(self.root) },
                "restrictions":restrictions,"requested_network":permissions,"http_get_broker":self.broker,
                "effective_argv":self.fetch.as_ref().map(Fetch::args),"developer_dir":self.developer_dir,
                "executable_identity":[self.metadata.dev(),self.metadata.ino(),self.metadata.ctime() as u64,self.metadata.ctime_nsec() as u64]}),
        }
    }

    // Only for replay comparisons. Approval, policy and execution always use
    // the submitted argv, including any wrappers.
    pub(crate) fn replay_identity(
        &self,
        compare_effects: bool,
        resolve: impl Fn(&str) -> Option<ResolvedOperand>,
    ) -> ReplayIdentity {
        let identify = |program: usize, executable: &Path, metadata: &fs::Metadata| {
            let args = &self.argv[program + 1..];
            let shell = FileOperand::shell_options(executable, args);
            let script = shell
                .as_ref()
                .and_then(|s| args.get(s.command?))
                .map(|script| ShellReplay::new(script, &resolve));
            ReplayIdentity {
                program,
                file: (metadata.dev(), metadata.ino()),
                shell,
                script,
                operand: FileOperand::parse(executable, args, &resolve),
                effects: CommandEffects::default(),
            }
        };
        let mut identity = identify(0, &self.executable, &self.metadata);
        let mut is_env = self.executable == Path::new("/usr/bin/env");
        while is_env {
            let mut next = identity.program + 1;
            if self.argv.get(next).is_some_and(|arg| arg == "--") {
                next += 1;
            }
            let Some(program) = self.argv.get(next) else {
                break;
            };
            // Options and variable assignments can change what runs.
            if program.starts_with('-') || program.contains('=') {
                break;
            }
            let Ok((_, path, metadata)) = Self::resolve(&self.root, self.policy, program, false)
            else {
                break;
            };
            identity = identify(next, &path, &metadata);
            is_env = path == Path::new("/usr/bin/env");
        }
        if compare_effects {
            identity.effects = self.command_effects(&identity, resolve);
        }
        identity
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
        // Broker access changes the approval scope, but the same command
        // can repeat its workspace effects with or without that access.
        if argv == &self.argv {
            return true;
        }
        let Some(prior) = prior else {
            return false;
        };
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
                    let ([Value::String(left), left_args @ ..], [right, right_args @ ..]) =
                        (&old[i..], &new[j..])
                    else {
                        return old[i..] == new[j..];
                    };
                    return left_args == right_args
                        && (left == right
                            || prior
                                .script
                                .as_ref()
                                .zip(current.script.as_ref())
                                .is_some_and(|(a, b)| a.matches(b, same_file)));
                }
                true
            }
            _ => false,
        };
        let (Some(a), Some(b)) = (&prior.operand, &current.operand) else {
            return false;
        };
        // Keep the original snapshots even if a patch replaced the input
        // or the previous command created its output.
        let matches_path = |i: usize,
                            j: usize,
                            left: &Option<ResolvedOperand>,
                            right: &Option<ResolvedOperand>| {
            old[i] == new[j]
                || left
                    .as_ref()
                    .zip(right.as_ref())
                    .is_some_and(|(l, r)| l.matches(r))
                || old[i].as_str().is_some_and(|path| same_file(path, &new[j]))
        };
        // Preserve options, patterns and all arguments passed to a script.
        if a.command != b.command
            || (!shell_options && old[..a.options] != new[..b.options])
            || (a.command == FileCommand::Grep && old[a.index - 1] != new[b.index - 1])
            || !matches_path(a.index, b.index, &a.resolved, &b.resolved)
        {
            return false;
        }
        if a.command == FileCommand::ObjectBuild {
            return matches_path(a.index + 2, b.index + 2, &a.output, &b.output);
        }
        old[a.index + 1..] == new[b.index + 1..]
    }

    // Only for replay checks. These reads still require normal approval.
    pub(crate) fn inspection_targets<'a>(&'a self, identity: &'a ReplayIdentity) -> &'a [String] {
        if identity.program != 0
            || self.policy != ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite)
            || self.broker
            || self.loopback.is_some()
            || self.local_dev.is_some()
        {
            return &[];
        }
        if matches!(
            self.executable.to_str(),
            Some("/bin/test" | "/usr/bin/cmp" | "/usr/bin/clang")
        ) && !self.creates_paths()
        {
            return self.routine().unwrap_or_default();
        }
        if let Some(operand) = &identity.operand {
            if matches!(operand.command, FileCommand::Cat | FileCommand::Grep) {
                let target = operand
                    .resolved
                    .as_ref()
                    .map_or(&self.argv[1 + operand.index], |file| &file.path);
                return std::slice::from_ref(target);
            }
        }
        &[]
    }

    pub(crate) fn low_risk(&self) -> bool {
        // Only fixed argument shapes for known system binaries. An absolute alias,
        // command option, filename or wrapper never qualifies for this exemption.
        !self.broker
            && self.loopback.is_none()
            && self.local_dev.is_none()
            && (matches!((self.executable.to_str(), self.argv.as_slice()),
            (Some("/bin/ls"), [name]) if name == "ls" || name == "/bin/ls")
                || matches!((self.executable.to_str(), self.argv.as_slice()),
            (Some("/bin/pwd"), [name]) if name == "pwd" || name == "/bin/pwd"))
    }

    fn check_executable(&self) -> Result<(), String> {
        if self.routine_approved && self.routine().is_none() {
            return Err("Routine command operands changed before launch. Check the project before continuing".into());
        }
        let changed = "Command executable changed after preview; command not run";
        let (invocation, resolved, current) =
            Self::resolve(&self.root, self.policy, &self.argv[0], self.fetch.is_some())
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
    wrap_sandbox(root, scratch, argv, SandboxMode::ReadOnly, None, None, None)
}

fn quote(path: &Path) -> String {
    serde_json::to_string(path.to_str().expect("validated sandbox path")).unwrap()
}

fn sandbox_profile(
    root: &Path,
    scratch: &Path,
    mode: SandboxMode,
    homebrew_etc: &Path,
    extensions: &str,
) -> Result<String, String> {
    for path in [root, scratch] {
        path.to_str().ok_or("Sandbox paths must be UTF-8")?;
    }
    let runtime = RuntimeReads::new(mode, homebrew_etc);
    let reads = [root, scratch]
        .into_iter()
        .chain(runtime.directories.iter().map(PathBuf::as_path))
        .filter(|p| p.to_str().is_some())
        .map(|p| format!("(subpath {})", quote(p)))
        .chain(
            runtime
                .files
                .iter()
                .map(|p| format!("(literal {})", quote(p))),
        )
        .collect::<Vec<_>>()
        .join(" ");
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
    Ok(format!(
        r#"(version 1) (deny default) (allow process-exec) (allow sysctl-read) (allow file-read-metadata)
           (allow file-read* {reads} (literal "/") (literal "/dev/null") (literal "/dev/urandom") (literal "/dev/random") (subpath "/private/var/db/dyld"))
           (allow file-write* (subpath {}) (literal "/dev/null")) {workspace}
           {extensions}
           (deny file-read* file-write* (regex #"/[.][gG][iI][tT](/|$)"))"#,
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
    direct: Option<&str>,
) -> Result<Vec<String>, String> {
    sandbox_available()?;
    let broker = socket.map_or_else(String::new, |path| {
        format!(
            "(allow network-outbound (remote unix-socket (path {})))",
            quote(path)
        )
    });
    let relay = loopback.map(loopback::Paths::profile).unwrap_or_default();
    let direct = direct.unwrap_or_default();
    // LibreSSL treats an inaccessible optional config as fatal. Make it appear
    // absent for workspace builds and the broker's sandboxed curl client.
    let tls_config = if mode == SandboxMode::WorkspaceWrite || socket.is_some() {
        r#"(deny file-read-data (literal "/private/etc/ssl/openssl.cnf") (with errno ENOENT))"#
    } else {
        ""
    };
    let profile = sandbox_profile(
        root,
        scratch,
        mode,
        Path::new(HOMEBREW_ETC),
        &format!("{broker} {relay} {direct} {tls_config}"),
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
    let captured = capture(&prepared, cancel, timeout, limit, broker, false, None);
    let (mut result, output) = match captured {
        Err(error) if prepared.local_dev.is_some() => {
            let mut result = unexecuted("not_run");
            result["error"] = json!(error.chars().take(1000).collect::<String>());
            (result, Vec::new())
        }
        other => other?,
    };
    if let Some((rule, _)) = &prepared.local_dev {
        result["local_dev"] = rule.scope(timeout);
    }
    if result["executed"] == true {
        if let Some(policy) = &prepared.loopback {
            result["loopback"] = policy.scope();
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
    #[cfg(target_os = "macos")]
    let direct = local_dev.as_ref().map(local_dev::Session::profile);
    #[cfg(not(target_os = "macos"))]
    let direct: Option<String> = None;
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
            if let Err(error @ PrepareError::Refused(_)) = validation {
                return Ok((error.result("run_command", cancel), Vec::new()));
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
                paths.as_ref(),
                direct.as_deref(),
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
        #[cfg(target_os = "macos")]
        if let Some(session) = &local_dev {
            session.configure(&mut command);
            // Preserve the exact local-dev command's existing startup environment.
            command.env("OPENSSL_CONF", "/dev/null");
        }
        if let Some(paths) = &paths {
            paths.configure(&mut command);
        }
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
    let mut relay = paths
        .as_ref()
        .map(loopback::Paths::start)
        .transpose()
        .map_err(|e| format!("Cannot start approved loopback relay; command not run: {e}"))?;
    #[cfg(target_os = "macos")]
    if let Some(session) = &mut local_dev {
        let (_, job) = job.as_ref().ok_or("Direct TCP requires a workspace job")?;
        session.attach(job);
    }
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
        if Instant::now() >= deadline {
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
                // A descendant can hold the output pipe after the leader exits.
                if let Some((_, network_lifetime)) = broker {
                    network_lifetime.cancel();
                }
                #[cfg(target_os = "macos")]
                if let RunningCommand::Workspace(job) = &mut child {
                    // A clean exit can precede the probe reading the final bytes.
                    // Keep polling under the same deadline, cancellation and output cap.
                    if local_dev
                        .as_ref()
                        .is_some_and(local_dev::Session::request_started)
                        && matches!(job.exit_status(), Ok(Some(status)) if status.success())
                    {
                        finishing_http = true;
                        continue;
                    }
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
            let cleanup = job
                .stop(verification.is_some())
                .map(|sent| host_stopped_leader = sent)
                .err();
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
    #[cfg(target_os = "macos")]
    if local_dev.as_ref().is_some_and(local_dev::Session::serving) {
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

#[test]
fn shell_replay_ignores_formatting_but_preserves_data() {
    let script = "printf 'x  y' >> runs; exit 1";
    assert_eq!(
        shell_replay_key(script),
        shell_replay_key("  printf\t'x  y'  >> runs\n exit 1\n")
    );
    assert_eq!(
        shell_replay_key(script),
        shell_replay_key("printf 'x  y'>>runs; exit 1")
    );
    assert_eq!(
        shell_replay_key("cat < in 2>> err"),
        shell_replay_key("cat<in 2>>err")
    );
    assert_eq!(
        shell_replay_key("echo 2 | cat &&\n true || exit 1 & wait"),
        shell_replay_key("echo 2|cat&&true||exit 1&wait")
    );
    for (left, right) in [
        ("echo 'x && y'", "echo 'x&&y'"),
        ("echo \"x | y\"", "echo \"x|y\""),
        ("echo x\\& y", "echo x\\&y"),
        ("echo x & >out", "echo x &>out"),
        (script, "printf 'x y' >> runs; exit 1"),
        ("echo 2 >out", "echo 2>out"),
        ("echo '>> text'", "echo '>>text'"),
        ("printf runs >> out", "printf ./runs >> out"),
        ("echo x >one 2>two", "echo x >two 2>one"),
        ("echo x >'$out'", "echo x >$out"),
        ("echo \\> text", "echo \\>text"),
        ("printf \"a\nb\"", "printf \"a;b\""),
        ("printf x\\ ", "printf x"),
        ("cat <<EOF\na  b\nEOF", "cat <<EOF\na b\nEOF"),
    ] {
        assert_ne!(shell_replay_key(left), shell_replay_key(right));
    }
}

#[test]
fn replay_preserves_opposing_shell_switches() {
    let flags = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
        FileOperand::shell_options(Path::new("/bin/sh"), &args)
            .unwrap()
            .flags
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
        FileOperand::parse(Path::new(program), &args, &|_| None)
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
