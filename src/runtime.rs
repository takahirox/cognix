use crate::{
    Cancellation,
    action::{ActionPlan, PrepareError, finish_result, unexecuted, was_refused},
    commands::{self, Effect, ExecutionPolicy, PreparedCommand},
    network::{Broker, Fetch, MAX_BROKER_BODY, Request},
    review::{Decision, Reviewer},
    schema,
    web_search::{self, Engine},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    ffi::CString,
    fs::{File, Metadata},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;

// Internal milestone-2 preparation only; deliberately absent from tool dispatch.
#[allow(dead_code)]
#[path = "patch.rs"]
pub(crate) mod patch;

pub use crate::action::{Approval, ApprovalMode, SandboxMode};
#[cfg(test)]
type CommitHook = Box<dyn FnMut(&str)>;
type CancellableApproval = Box<dyn FnMut(&str, &str, &Cancellation) -> bool>;
pub struct Runtime {
    pub root: PathBuf,
    root_fd: File,
    pub approve: Approval,
    cancellable_approval: Option<CancellableApproval>,
    pub approval_mode: ApprovalMode,
    pub sandbox_mode: SandboxMode,
    pub reviewer: Option<Reviewer>,
    pub denied_network_origins: Vec<String>,
    pub loopback: Option<commands::LoopbackPolicy>,
    pub local_dev: Option<commands::LocalDevPolicy>,
    pub ollama_port: u16,
    brave_api_key: Option<String>,
    overridden_brave_api_key: Option<String>,
    exa_api_key: Option<String>,
    overridden_exa_api_key: Option<String>,
    #[cfg(test)]
    exa_fixture_endpoint: Option<String>,
    #[cfg(test)]
    brave_fixture_endpoint: Option<String>,
    human_decisions: Vec<Value>,
    task_history: Option<TaskHistory>,
    denied_requests: HashMap<String, u16>,
    pub cancel: Cancellation,
    /// Nonempty lists restrict proposals to exact argv matches.
    pub allowed_commands: Vec<Vec<String>>,
    pub timeout: Duration,
    pub output_limit: usize,
    seen: HashMap<String, String>,
    patch_reads: HashMap<String, patch::ReadEvidence>,
    pub modified: BTreeSet<String>,
    pub events: Vec<Value>,
    #[cfg(test)]
    pub hook: Option<CommitHook>,
}

#[derive(Default)]
struct TaskHistory {
    start: usize,
    stop_on_denial: bool,
    recovering: bool,
    // Keep the identity at preparation time even if an alias is later retargeted.
    commands: HashMap<usize, commands::ReplayIdentity>,
    edits: HashMap<usize, EditEffect>,
    // Indices into the original ledger, independent of the model's context.
    local_refusals: Vec<usize>,
}

// Compare alternative spans against the file as previewed, even after a write.
// The bounded source snapshot stays private to this task.
struct EditEffect {
    before: String,
    after_sha256: String,
}

impl EditEffect {
    fn matches(&self, args: &Value) -> bool {
        let (Some(old), Some(new)) = (args["old_text"].as_str(), args["new_text"].as_str()) else {
            return false;
        };
        replacement(&self.before, old, new)
            .is_ok_and(|after| hash(after.as_bytes()) == self.after_sha256)
    }
}

fn replacement(text: &str, old: &str, new: &str) -> Result<String, String> {
    let mut after = text.to_owned();
    if old.is_empty() && text.is_empty() {
        after.push_str(new);
    } else {
        let mismatch = "old_text must match exactly once (use empty text only for an empty file)";
        let first = old.chars().next().ok_or(mismatch)?;
        let start = text.find(old).ok_or(mismatch)?;
        if text[start + first.len_utf8()..].contains(old) {
            return Err(mismatch.into());
        }
        after.replace_range(start..start + old.len(), new);
    }
    if after.len() > schema::PATCH_FILE_BYTES {
        return Err("Patched file exceeds 64 KiB".into());
    }
    Ok(after)
}

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn cstring(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(err)
}
fn entry_mode(parent: &File, name: &CString) -> std::io::Result<libc::mode_t> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: live descriptor, NUL-terminated name and valid stat output storage.
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        Ok(unsafe { st.assume_init() }.st_mode & libc::S_IFMT)
    } else {
        Err(std::io::Error::last_os_error())
    }
}
fn openat(parent: &File, name: &str, flags: i32, mode: u32) -> Result<File, PrepareError> {
    let name = cstring(name)?;
    // SAFETY: live parent descriptor and NUL-terminated name; returned fd is owned once.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        // O_DIRECTORY with O_NOFOLLOW can report ENOTDIR for a symlink.
        // Inspect the rejected component only to classify the failure.
        if error.raw_os_error() == Some(libc::ELOOP)
            || (error.raw_os_error() == Some(libc::ENOTDIR)
                && matches!(entry_mode(parent, &name), Ok(libc::S_IFLNK)))
        {
            return Err(PrepareError::Refused(
                "Patch paths cannot follow symlinks".into(),
            ));
        }
        Err(error.to_string().into())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}
fn identity(a: &Metadata, b: &Metadata) -> bool {
    a.ino() == b.ino() && a.dev() == b.dev()
}
const STALE_PATCH: &str =
    "File changed after preview. Prepare a new patch against the current file";

struct PatchSource {
    file: File,
    bytes: Vec<u8>,
    info: Metadata,
}

struct PreparedPatch {
    path: String,
    parent: File,
    target: CString,
    before: Option<PatchSource>,
    after: String,
}

enum PreparedAction {
    Patch(PreparedPatch),
    Command(PreparedCommand),
    Search(Engine, PreparedCommand),
}

impl PreparedAction {
    fn fetch(&self) -> Option<&Fetch> {
        match self {
            Self::Command(command) | Self::Search(_, command) => command.fetch.as_ref(),
            Self::Patch(_) => None,
        }
    }
}

struct BrokerJob {
    stop_on_denial: bool,
    broker: Broker,
    worker: Option<JoinHandle<Result<Value, String>>>,
    cancel: Cancellation,
    network_lifetime: Cancellation,
    deadline: Instant,
    requests: Vec<Value>,
}

impl BrokerJob {
    fn active(&self) -> bool {
        !self.network_lifetime.is_canceled() && Instant::now() < self.deadline
    }

    fn finish(mut self) -> Result<Value, String> {
        let mut result = self
            .worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| "Command worker failed")??;
        // Summarize all over-budget requests in one entry to bound the report.
        if let Some((status, error)) = self.broker.request_limit_rejection() {
            self.requests
                .push(json!({"status":"failed","http_status":status,"error":error}));
        }
        result["network_requests"] = json!(std::mem::take(&mut self.requests));
        Ok(result)
    }
}

impl Drop for BrokerJob {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.cancel.cancel();
            let _ = worker.join();
        }
    }
}

enum PatchPublication {
    Applied,
    RecoveryRequired,
}

// Own both the inode and its staging name so cleanup can check identity.
struct PatchTemporary<'a> {
    parent: &'a File,
    name: CString,
    file: File,
    preserve: bool,
}
impl PatchTemporary<'_> {
    fn owns_name(&self) -> bool {
        self.file_at(&self.name)
    }

    fn file_at(&self, name: &CString) -> bool {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        let Ok(info) = self.file.metadata() else {
            return false;
        };
        // SAFETY: live descriptors/name and valid stat output storage.
        if unsafe {
            libc::fstatat(
                self.parent.as_raw_fd(),
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } < 0
        {
            return false;
        }
        let st = unsafe { st.assume_init() };
        // dev_t is signed on macOS and u64 on Linux.
        #[allow(clippy::unnecessary_cast)]
        let device = st.st_dev as u64;
        device == info.dev() && st.st_ino == info.ino()
    }

    fn exchange(&self, target: &CString) -> std::io::Result<()> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let fd = self.parent.as_raw_fd();
            #[cfg(target_os = "macos")]
            let (rename, flag) = (libc::renameatx_np, libc::RENAME_SWAP);
            #[cfg(target_os = "linux")]
            let (rename, flag) = (libc::renameat2, libc::RENAME_EXCHANGE);
            // SAFETY: both names are NUL-terminated and relative to a live directory fd.
            let result = unsafe { rename(fd, self.name.as_ptr(), fd, target.as_ptr(), flag) };
            if result == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("Atomic patch update is unavailable for {target:?}"),
        ))
    }
}
impl Drop for PatchTemporary<'_> {
    fn drop(&mut self) {
        if !self.preserve && self.owns_name() {
            unsafe {
                libc::unlinkat(self.parent.as_raw_fd(), self.name.as_ptr(), 0);
            }
        }
    }
}

impl Runtime {
    pub fn new(root: &Path, approve: Approval, cancel: Cancellation) -> Result<Self, String> {
        let root = root.canonicalize().map_err(err)?;
        root.to_str().ok_or("Project root must have a UTF-8 path")?;
        use std::os::unix::fs::OpenOptionsExt;
        let root_fd = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&root)
            .map_err(err)?;
        Ok(Self {
            root,
            root_fd,
            approve,
            cancellable_approval: None,
            approval_mode: ApprovalMode::default(),
            sandbox_mode: SandboxMode::default(),
            reviewer: None,
            denied_network_origins: vec![],
            loopback: None,
            local_dev: None,
            ollama_port: 11434,
            brave_api_key: None,
            overridden_brave_api_key: None,
            exa_api_key: None,
            overridden_exa_api_key: None,
            #[cfg(test)]
            exa_fixture_endpoint: None,
            #[cfg(test)]
            brave_fixture_endpoint: None,
            human_decisions: vec![],
            task_history: None,
            denied_requests: HashMap::new(),
            cancel,
            allowed_commands: vec![],
            timeout: Duration::from_secs(30),
            output_limit: 16384,
            seen: HashMap::new(),
            patch_reads: HashMap::new(),
            modified: BTreeSet::new(),
            events: vec![],
            #[cfg(test)]
            hook: None,
        })
    }

    /// Use a confirmation callback that can stop waiting when its action ends.
    pub fn with_cancellable_approval(mut self, approve: CancellableApproval) -> Self {
        self.cancellable_approval = Some(approve);
        self
    }

    pub fn set_brave_api_key(&mut self, key: Option<String>) {
        self.set_brave_api_keys(key, None);
    }

    pub fn set_brave_api_keys(&mut self, active: Option<String>, overridden: Option<String>) {
        self.brave_api_key = active.filter(|key| !key.is_empty());
        self.overridden_brave_api_key = overridden.filter(|key| !key.is_empty());
    }

    pub fn set_exa_api_keys(&mut self, active: Option<String>, overridden: Option<String>) {
        self.exa_api_key = active.filter(|key| !key.is_empty());
        self.overridden_exa_api_key = overridden.filter(|key| !key.is_empty());
    }

    fn search_keys(&self) -> [Option<&str>; 4] {
        [
            self.brave_api_key.as_deref(),
            self.overridden_brave_api_key.as_deref(),
            self.exa_api_key.as_deref(),
            self.overridden_exa_api_key.as_deref(),
        ]
    }

    fn search_key(&self, engine: Engine) -> Result<&str, &'static str> {
        engine.validate_key(match engine {
            Engine::Brave => self.brave_api_key.as_deref(),
            Engine::Exa => self.exa_api_key.as_deref(),
        })
    }

    pub(crate) fn search_providers(&self) -> &'static [&'static str] {
        match (self.search_key(Engine::Exa), self.search_key(Engine::Brave)) {
            (Ok(_), Ok(_)) => &["exa", "brave", "both"],
            (Ok(_), _) => &["exa"],
            (_, Ok(_)) => &["brave"],
            _ => &[],
        }
    }

    pub fn search_unavailability(&self) -> Option<&'static str> {
        if !self.search_providers().is_empty() {
            None
        } else if self.exa_api_key.is_some() {
            self.search_key(Engine::Exa).err()
        } else if self.brave_api_key.is_some() {
            self.search_key(Engine::Brave).err()
        } else {
            Some(
                "Web search is disabled. Set brave_api_key or exa_api_key, or use BRAVE_SEARCH_API_KEY or EXA_API_KEY",
            )
        }
    }

    pub(crate) fn sensitive_query(&self, args: &Value) -> bool {
        args["query"].as_str().is_some_and(|query| {
            self.search_keys()
                .into_iter()
                .flatten()
                .any(|key| query.contains(key))
        })
    }

    fn search_engine(&self, args: &Value) -> Engine {
        match args["provider"].as_str() {
            Some("brave") => Engine::Brave,
            Some("exa" | "both") => Engine::Exa,
            _ if self.search_key(Engine::Exa).is_ok() => Engine::Exa,
            _ => Engine::Brave,
        }
    }

    // Only a completed outbound attempt can lead to another request. In particular,
    // a refusal or policy failure during preparation never authorizes fallback.
    fn second_search(&self, name: &str, args: &Value, first: &Value) -> Option<Value> {
        if name != "web_search"
            || self.cancel.is_canceled()
            || first["executed"] != true
            || !self.search_providers().contains(&"both")
        {
            return None;
        }
        let both = args["provider"] == "both";
        if !both && args.get("provider").is_some() {
            return None;
        }
        match first["status"].as_str() {
            Some("failed" | "limit_reached") => (),
            Some("ok") if both || first["results"].as_array().is_some_and(Vec::is_empty) => (),
            _ => return None,
        }
        Some(json!({"query":args["query"],"provider":"brave"}))
    }

    fn parts(path: &str) -> Result<Vec<&str>, PrepareError> {
        if Path::new(path).is_absolute() {
            return Err(PrepareError::Refused("Use a relative project path".into()));
        }
        if path.is_empty() || path.contains('\0') {
            return Err("Use a relative project path".into());
        }
        if path
            .split('/')
            .any(|p| p == ".." || p.eq_ignore_ascii_case(".git"))
        {
            return Err(PrepareError::Refused(
                "Parent traversal and .git access are denied".into(),
            ));
        }
        let parts: Vec<_> = path
            .split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect();
        if parts.is_empty() || matches!(path.rsplit('/').next(), Some("" | ".")) {
            return Err("Expected a file path".into());
        }
        Ok(parts)
    }
    fn directory(&self, parts: &[&str]) -> Result<File, PrepareError> {
        let mut fd = self.root_fd.try_clone().map_err(err)?;
        for part in parts {
            fd = openat(&fd, part, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        }
        Ok(fd)
    }
    fn read(parent: &File, name: &str) -> Result<PatchSource, PrepareError> {
        let file = openat(parent, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
        let info = file.metadata().map_err(err)?;
        if !info.is_file() || info.nlink() != 1 {
            return Err(PrepareError::Refused(
                "Only regular files with one hard link are supported".into(),
            ));
        }
        if info.len() > schema::PATCH_FILE_BYTES as u64 {
            return Err("File exceeds 64 KiB".into());
        }
        let mut raw = Vec::new();
        (&file)
            .take(schema::PATCH_FILE_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .map_err(err)?;
        if raw.len() > schema::PATCH_FILE_BYTES {
            return Err("File exceeds 64 KiB".into());
        }
        if patch::Fingerprint::new(&file.metadata().map_err(err)?) != patch::Fingerprint::new(&info)
        {
            return Err("File changed while reading".into());
        }
        Ok(PatchSource {
            file,
            bytes: raw,
            info,
        })
    }
    #[cfg(test)]
    fn observe_patch_source(&mut self, path: &str) -> Result<String, PrepareError> {
        let parts = Self::parts(path)?;
        let (name, parent_parts) = parts.split_last().unwrap();
        let parent = self.directory(parent_parts)?;
        let source = Self::read(&parent, name)?;
        let text = std::str::from_utf8(&source.bytes).map_err(err)?;
        if text.contains('\0') {
            return Err("Binary files are unsupported".into());
        }
        let digest = hash(&source.bytes);
        self.patch_reads.insert(
            parts.join("/"),
            patch::ReadEvidence::new(&parent, name, &source.info, &digest),
        );
        self.seen.insert(parts.join("/"), digest.clone());
        Ok(digest)
    }
    fn patch_parent_unchanged(&self, parts: &[&str], parent: &File) -> Result<(), String> {
        let root = self.root.symlink_metadata().map_err(err)?;
        if !root.is_dir() || !identity(&root, &self.root_fd.metadata().map_err(err)?) {
            return Err("Project root changed during session".into());
        }
        let fresh = self.directory(parts).map_err(err)?;
        if !identity(
            &fresh.metadata().map_err(err)?,
            &parent.metadata().map_err(err)?,
        ) {
            return Err("Parent directory changed during patch".into());
        }
        Ok(())
    }
    fn destination_absent(parent: &File, name: &CString) -> Result<(), PrepareError> {
        match entry_mode(parent, name) {
            Ok(libc::S_IFLNK) => Err(PrepareError::Refused(
                "Patch paths cannot follow symlinks".into(),
            )),
            Ok(_) => Err("Destination already exists; creation never overwrites".into()),
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
            Err(error) => Err(error.to_string().into()),
        }
    }
    fn check_patch_target(
        parent: &File,
        name: &str,
        target: &CString,
        before: Option<&PatchSource>,
    ) -> Result<(), String> {
        let Some(before) = before else {
            return Self::destination_absent(parent, target).map_err(err);
        };
        let current = Self::read(parent, name).map_err(|_| STALE_PATCH)?;
        if current.bytes != before.bytes
            || patch::Fingerprint::new(&current.info) != patch::Fingerprint::new(&before.info)
        {
            return Err(STALE_PATCH.into());
        }
        Ok(())
    }
    fn publish_update(
        &mut self,
        temporary: &mut PatchTemporary<'_>,
        staging: &str,
        target: &CString,
        before: &PatchSource,
    ) -> Result<PatchPublication, String> {
        let staged_info = temporary.file.metadata().map_err(err)?;
        // Keep the entry found at the target by the syscall until it has been verified.
        temporary.exchange(target).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                STALE_PATCH.into()
            } else {
                err(error)
            }
        })?;
        #[cfg(test)]
        if let Some(h) = &mut self.hook {
            h("after_exchange");
        }
        let staged_fingerprint = patch::Fingerprint::new(&staged_info);
        let staged_unchanged = |temporary: &PatchTemporary<'_>| {
            temporary.file.metadata().is_ok_and(|info| {
                patch::Fingerprint::new(&info).matches_after_rename(&staged_fingerprint)
            })
        };
        let displaced = Self::read(temporary.parent, staging).ok().filter(|source| {
            source.bytes == before.bytes
                && patch::Fingerprint::new(&source.info)
                    .matches_after_rename(&patch::Fingerprint::new(&before.info))
                && temporary.file_at(target)
                && staged_unchanged(temporary)
        });
        if let Some(displaced) = displaced {
            // The preview keeps the original inode open, so it cannot be recycled.
            // Cleanup now owns the verified original instead of the published file.
            temporary.file = displaced.file;
            return Ok(PatchPublication::Applied);
        }

        // Restore only while the target still looks like our output. Even if a
        // second save races the swap back, exchange retains it at the staging name.
        if temporary.file_at(target)
            && staged_unchanged(temporary)
            && temporary.exchange(target).is_ok()
            && temporary.owns_name()
            && staged_unchanged(temporary)
        {
            return Err(STALE_PATCH.into());
        }
        temporary.preserve = true;
        Ok(PatchPublication::RecoveryRequired)
    }
    fn record_patch_effect(&mut self, path: &str) {
        self.modified.insert(path.to_owned());
        self.seen.remove(path);
        self.patch_reads.remove(path);
    }
    fn prepare_patch(
        &mut self,
        args: &Value,
    ) -> Result<(PreparedAction, ActionPlan), PrepareError> {
        let parts = Self::parts(args["path"].as_str().unwrap())?;
        let normalized = parts.join("/");
        let (name, parent_parts) = parts.split_last().unwrap();
        let parent = self.directory(parent_parts)?;
        let target = cstring(name)?;
        let new = args["new_text"].as_str().unwrap();
        self.patch_parent_unchanged(parent_parts, &parent)?;

        let (before, after, plan) = if let Some(old) = args["old_text"].as_str() {
            if old == new {
                return Err("Patch must change the file content".into());
            }
            let snapshot = Self::read(&parent, name)?;
            let text = std::str::from_utf8(&snapshot.bytes).map_err(err)?;
            if text.contains('\0') {
                return Err("Binary files are unsupported".into());
            }
            let after = replacement(text, old, new)?;
            let mut plan = ActionPlan::patch(&normalized, text, &after, old, new);
            plan.evidence["mode"] = json!(snapshot.info.mode() & 0o777);
            let after_sha256 = hash(after.as_bytes());
            if let Some(task) = &mut self.task_history {
                task.edits.insert(
                    self.events.len(),
                    EditEffect {
                        before: text.to_owned(),
                        after_sha256: after_sha256.clone(),
                    },
                );
            }
            plan.evidence["after_sha256"] = json!(after_sha256);
            (Some(snapshot), after, plan)
        } else {
            Self::destination_absent(&parent, &target)?;
            (None, new.to_owned(), ActionPlan::creation(&normalized, new))
        };
        Ok((
            PreparedAction::Patch(PreparedPatch {
                path: normalized,
                parent,
                target,
                before,
                after,
            }),
            plan,
        ))
    }

    fn commit_patch(&mut self, patch: PreparedPatch) -> Result<Value, String> {
        let PreparedPatch {
            path: normalized,
            parent,
            target,
            before,
            after,
        } = patch;
        let parts = Self::parts(&normalized).map_err(err)?;
        let (name, parent_parts) = parts.split_last().unwrap();
        self.patch_parent_unchanged(parent_parts, &parent)?;
        Self::check_patch_target(&parent, name, &target, before.as_ref())?;

        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let staging = format!(
            ".cognix-patch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let file = openat(
            &parent,
            &staging,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(err)?;
        let mut temporary = PatchTemporary {
            parent: &parent,
            name: cstring(&staging)?,
            file,
            preserve: false,
        };
        temporary.file.write_all(after.as_bytes()).map_err(err)?;
        if let Some(source) = &before {
            temporary
                .file
                .set_permissions(std::fs::Permissions::from_mode(source.info.mode() & 0o777))
                .map_err(err)?;
        }
        temporary.file.sync_all().map_err(err)?;
        #[cfg(test)]
        if let Some(h) = &mut self.hook {
            h("before_commit");
        }
        if self.cancel.is_canceled() {
            return Ok(json!({"status":"canceled","path":normalized,"executed":false}));
        }
        self.patch_parent_unchanged(parent_parts, &parent)?;
        if !temporary.owns_name() || temporary.file.metadata().map_err(err)?.nlink() != 1 {
            return Err("Patch staging file changed before commit".into());
        }
        Self::check_patch_target(&parent, name, &target, before.as_ref())?;
        if self.cancel.is_canceled() {
            return Ok(json!({"status":"canceled","path":normalized,"executed":false}));
        }
        #[cfg(test)]
        if let Some(h) = &mut self.hook {
            h("before_publish");
        }

        let publication = if let Some(before) = &before {
            self.publish_update(&mut temporary, &staging, &target, before)?
        } else {
            let fd = parent.as_raw_fd();
            // linkat enforces destination absence, including dangling links.
            if unsafe { libc::linkat(fd, temporary.name.as_ptr(), fd, target.as_ptr(), 0) } < 0 {
                return Err(err(std::io::Error::last_os_error()));
            }
            PatchPublication::Applied
        };
        // Own the evidence before cleanup or reporting cancellation.
        self.record_patch_effect(&normalized);
        if let PatchPublication::RecoveryRequired = publication {
            // Both names were affected by the exchange and require inspection.
            let recovery_path = Path::new(&normalized).with_file_name(&staging);
            let recovery_path = recovery_path.to_str().unwrap();
            self.record_patch_effect(recovery_path);
            return Ok(json!({
                "status": "partial",
                "executed": true,
                "path": normalized,
                "recovery_path": recovery_path,
                "error": "File changed after preview and the patch could not be fully rolled back. Inspect the target and recovery paths before retrying."
            }));
        }
        let digest = hash(after.as_bytes());
        drop(temporary);
        #[cfg(test)]
        if let Some(h) = &mut self.hook {
            h("after_commit");
        }
        Ok(json!({"path":normalized,"sha256":digest,"bytes":after.len(),"executed":true}))
    }
    fn prepare(
        &mut self,
        name: &str,
        args: &Value,
    ) -> Result<(PreparedAction, ActionPlan), PrepareError> {
        schema::validate(name, args)?;
        if name == "apply_patch" {
            return self.prepare_patch(args);
        }
        if name == "web_search" {
            if let Some(reason) = self.search_unavailability() {
                return Err(reason.into());
            }
            let engine = self.search_engine(args);
            self.search_key(engine)?;
            if args["provider"] == "both" {
                self.search_key(Engine::Brave)?;
            }
            if self.sensitive_query(args) {
                return Err(PrepareError::Refused(
                    "Refusing to search for a configured credential".into(),
                ));
            }
            let query = args["query"].as_str().unwrap();
            #[cfg(test)]
            let endpoint = match engine {
                Engine::Brave => self.brave_fixture_endpoint.as_deref(),
                Engine::Exa => self.exa_fixture_endpoint.as_deref(),
            };
            #[cfg(not(test))]
            let endpoint = None;
            let fetch = engine.request(endpoint, query)?;
            self.check_network_request(&fetch)
                .map_err(PrepareError::Refused)?;
            let mut prepared = PreparedCommand::new(
                &self.root,
                vec!["curl".into(), fetch.url().into()],
                ExecutionPolicy::Sandbox(self.sandbox_mode),
            )?;
            let effective_argv = fetch.broker_args(true);
            prepared.fetch = Some(fetch);
            let mut plan = prepared.plan();
            plan.kind = "web search";
            plan.preview = format!(
                "{} search query (public information only) = {query:?}\n{}",
                engine.name(),
                plan.preview
            );
            plan.evidence["provider"] = json!(engine.name());
            plan.evidence["effective_argv"] = json!(effective_argv);
            plan.evidence["response_limit_bytes"] = json!(MAX_BROKER_BODY);
            return Ok((PreparedAction::Search(engine, prepared), plan));
        }
        let argv = schema::argv(&args["argv"])?;
        let policy = if self.approval_mode == ApprovalMode::FullAccess {
            ExecutionPolicy::FullAccess
        } else {
            if !self.allowed_commands.is_empty() && !self.allowed_commands.contains(&argv) {
                return Err(PrepareError::Refused(
                    "Command is outside the exact --allow-command policy".into(),
                ));
            }
            ExecutionPolicy::Sandbox(self.sandbox_mode)
        };
        if self.loopback.is_some() && self.local_dev.is_some() {
            return Err(PrepareError::Refused(
                "Direct TCP and the loopback relay cannot be combined".into(),
            ));
        }
        let local_dev = self.local_dev.as_ref().filter(|rule| rule.matches(&argv));
        let grant = self.loopback.as_ref().filter(|rule| rule.matches(&argv));
        let mut prepared = PreparedCommand::new(&self.root, argv, policy)?;
        if args["http_get"] == true {
            prepared.enable_broker()?;
        }
        if let Some(rule) = local_dev {
            rule.check(
                &self.denied_network_origins,
                self.ollama_port,
                self.refused_ports(),
            )
            .map_err(PrepareError::Refused)?;
            if let Some(probe) = rule.probe()? {
                self.check_network_request(&probe)
                    .map_err(PrepareError::Refused)?;
            }
            prepared.enable_local_dev(rule, self.timeout)?;
        }
        if let Some(grant) = grant {
            grant
                .check(
                    &self.denied_network_origins,
                    self.ollama_port,
                    self.refused_ports(),
                )
                .map_err(PrepareError::Refused)?;
            prepared.enable_loopback(grant)?;
        }
        if let Some(fetch) = &prepared.fetch {
            self.check_network_request(fetch)
                .map_err(PrepareError::Refused)?;
        }
        prepared.routine_approved =
            self.approval_mode == ApprovalMode::Auto && prepared.routine().is_some();
        if let Some(task) = &self.task_history {
            // Only auto mode records local refusals. Snapshot reviewable
            // operands before the reviewer can observe or change an alias.
            let compare_effects = self.approval_mode == ApprovalMode::Auto
                && (!prepared.routine_approved || !task.local_refusals.is_empty());
            let identity =
                prepared.replay_identity(compare_effects, |path| self.resolve_command_file(path));
            if let Some(reason) = self.replay_blocker(name, args, Some((&prepared, &identity))) {
                return Err(PrepareError::Refused(reason.into()));
            }
            if let Some(task) = &mut self.task_history {
                task.commands.insert(self.events.len(), identity);
            }
        }
        let plan = prepared.plan();
        Ok((PreparedAction::Command(prepared), plan))
    }

    fn check_network_request(&self, fetch: &Fetch) -> Result<(), String> {
        let origin = fetch.origin();
        if self
            .denied_network_origins
            .iter()
            .any(|denied| denied == &origin)
        {
            return Err(format!("Network destination {origin} is explicitly denied"));
        }
        if self.denied_requests.contains_key(&fetch.request_id()) {
            return Err("This HTTP(S) request was previously refused in this session".into());
        }
        if self.refused_commands().any(|effects| {
            effects.unresolved_shell
                || effects
                    .requests
                    .iter()
                    .any(|url| url.request_id() == fetch.request_id())
                || effects.registry_ping && fetch.registry_ping()
        }) {
            return Err("This network operation was already denied in this task".into());
        }
        Ok(())
    }

    fn check_command_root(&self) -> Result<(), String> {
        if !identity(
            &self.root.symlink_metadata().map_err(err)?,
            &self.root_fd.metadata().map_err(err)?,
        ) {
            return Err("Project root changed during session".into());
        }
        Ok(())
    }

    fn start_broker(&self, command: PreparedCommand) -> Result<BrokerJob, String> {
        self.check_command_root()?;
        let broker =
            Broker::new().map_err(|error| format!("Cannot start HTTP(S) GET broker: {error}"))?;
        let socket = broker.socket().to_owned();
        if socket.starts_with(&self.root) {
            return Err("HTTP(S) GET broker socket would be inside the project".into());
        }
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or("Command timeout is too large")?;
        let cancel = self.cancel.child();
        let process_cancel = cancel.clone();
        let network_lifetime = cancel.child();
        let requests = network_lifetime.clone();
        let limit = self.output_limit;
        let worker = thread::Builder::new()
            .spawn(move || {
                let result = commands::run_command(
                    command,
                    &process_cancel,
                    deadline.saturating_duration_since(Instant::now()),
                    limit,
                    Some((&socket, &requests)),
                );
                requests.cancel();
                result
            })
            .map_err(err)?;
        Ok(BrokerJob {
            stop_on_denial: self
                .task_history
                .as_ref()
                .is_some_and(|task| task.stop_on_denial),
            broker,
            worker: Some(worker),
            cancel,
            network_lifetime,
            deadline,
            requests: Vec::new(),
        })
    }

    fn prepare_broker_get(
        &self,
        fetch: &Fetch,
        parent: &ActionPlan,
    ) -> Result<(PreparedCommand, ActionPlan), PrepareError> {
        let scope = fetch.scope();
        self.check_network_request(fetch)
            .map_err(PrepareError::Refused)?;
        let prepared = PreparedCommand::new(
            &self.root,
            vec!["curl".into(), fetch.url().into()],
            ExecutionPolicy::Sandbox(self.sandbox_mode),
        )?;
        let mut plan = prepared.plan();
        plan.preview = format!(
            "Requested network destination = {scope}\nParent command\n{}",
            parent.preview
        );
        plan.evidence["parent_command"] = parent.evidence.clone();
        plan.evidence["effective_argv"] = json!(fetch.broker_args(false));
        plan.evidence["response_limit_bytes"] = json!(MAX_BROKER_BODY);
        Ok((prepared, plan))
    }

    fn serve_broker_get(
        job: &mut BrokerJob,
        request: Request,
        fetch: PreparedCommand,
        mut event: Value,
        approved: bool,
    ) {
        if !approved || !job.active() {
            event["status"] = json!(if job.active() { "denied" } else { "stopped" });
            event["executed"] = json!(false);
            if job.stop_on_denial {
                job.cancel.cancel();
            }
            event["error"] =
                json!("GET not approved for an active command. Do not retry a refusal.");
            request.respond(
                403,
                b"Network request was not approved for an active action",
                None,
            );
        } else {
            let outcome = commands::capture_response(
                fetch,
                &job.network_lifetime,
                job.deadline.saturating_duration_since(Instant::now()),
                None,
            );
            event["executed"] = json!(
                outcome
                    .as_ref()
                    .is_ok_and(|(result, _)| result["executed"] == true)
            );
            match outcome {
                Ok((_, Some(reply))) => {
                    event["status"] = json!(if reply.status >= 400 {
                        "failed"
                    } else {
                        "completed"
                    });
                    event["http_status"] = json!(reply.status);
                    if let Some(location) = &reply.location {
                        event["redirect_location"] = json!(location.url());
                    }
                    request.respond(reply.status, &reply.body, reply.location.as_ref());
                }
                other => {
                    let error = other.err().unwrap_or_else(|| {
                        "Upstream GET failed or exceeded its action limits".into()
                    });
                    event["status"] = json!("failed");
                    event["error"] = json!(error);
                    request.respond(502, error.as_bytes(), None);
                }
            }
        }
        job.requests.push(event);
    }

    fn next_broker_get(
        &self,
        job: &mut BrokerJob,
        parent: &ActionPlan,
    ) -> Option<(Request, PreparedCommand, ActionPlan)> {
        let (request, fetch) = job.broker.next()?;
        match self.prepare_broker_get(&fetch, parent) {
            Ok((prepared, plan)) => Some((request, prepared, plan)),
            Err(error) => {
                let mut event = error.result("run_command", &job.cancel);
                if job.stop_on_denial && was_refused(&event) {
                    job.cancel.cancel();
                }
                event["scope"] = fetch.scope();
                request.respond(403, event["error"].as_str().unwrap().as_bytes(), None);
                job.requests.push(event);
                None
            }
        }
    }

    fn commit(&mut self, action: PreparedAction) -> Result<Value, String> {
        if self.cancel.is_canceled() {
            return Ok(unexecuted("canceled"));
        }
        match action {
            PreparedAction::Patch(patch) => self.commit_patch(patch),
            PreparedAction::Command(command) => {
                self.check_command_root()?;
                commands::run_prepared(command, &self.cancel, self.timeout, self.output_limit)
            }
            PreparedAction::Search(engine, command) => {
                self.check_command_root()?;
                let header = engine.header(
                    command.fetch.as_ref().ok_or("Missing approved search")?,
                    Some(self.search_key(engine)?),
                )?;
                let (mut outcome, reply) =
                    commands::capture_response(command, &self.cancel, self.timeout, Some(header))?;
                if let Some(reply) = reply {
                    if self.cancel.is_canceled() {
                        outcome["status"] = json!("canceled");
                        return Ok(outcome);
                    }
                    let result = engine.result(reply, &self.search_keys());
                    if self.cancel.is_canceled() {
                        outcome["status"] = json!("canceled");
                        return Ok(outcome);
                    }
                    return Ok(result);
                }
                if matches!(outcome["status"].as_str(), Some("failed" | "limit_reached")) {
                    if let Some(denied) = outcome["http_status"]
                        .as_u64()
                        .and_then(web_search::refusal)
                    {
                        return Ok(denied);
                    }
                }
                if outcome["error"].is_null() && outcome["status"] != "canceled" {
                    outcome["error"] = json!(
                        "Could not complete search request. Check the endpoint and action limits."
                    );
                }
                Ok(outcome)
            }
        }
    }

    fn needs_approval(&self, action: &PreparedAction) -> bool {
        self.approval_mode != ApprovalMode::FullAccess
            && !matches!(action, PreparedAction::Command(command) if command.low_risk() || command.routine_approved)
    }

    fn action_evidence(&self, name: &str, args: &Value, plan: &ActionPlan) -> Value {
        let definition = schema::tools()
            .as_array()
            .unwrap()
            .iter()
            .find(|def| def["function"]["name"] == name)
            .unwrap()["function"]["description"]
            .clone();
        json!({"tool":name,"description":definition,"validated_arguments":args,
            "project_root":self.root,"prepared":plan.evidence,
            "effective_policy":{"approval_mode":self.approval_mode,"command_sandbox":self.sandbox_mode,
                "exact_argv_restricted":!self.allowed_commands.is_empty(),"command_timeout_ms":self.timeout.as_millis(),
                "output_limit_bytes":self.output_limit,
                "additional_network_permission":plan.evidence["requested_network"]},
            "approval_required_because": if plan.path.is_some() { "This action changes a project file through the bounded patch executor" }
                else if plan.evidence["requested_network"]["transport"] == "direct" { "This command and its children receive direct local TCP access under the specified listener and client rules for this command only" }
                else if plan.evidence["requested_network"]["protocol"] == "tcp" { "This command and its children can exchange raw TCP traffic through the specified loopback relay for this command only" }
                else if !plan.evidence["requested_network"].is_null() { "This HTTP(S) request transmits request data to a new destination for this action" }
                else if plan.evidence["http_get_broker"] == true { "This command requests the private GET broker. Each destination requires separate approval" }
                else { "The command or its arguments may have effects beyond routine local operations" }})
    }

    fn review_context(&self, reviewer: &Reviewer, action: Value, history: &[Value]) -> Value {
        let user: Vec<_> = history
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| &message["content"])
            .collect();
        let mut evidence = json!({"prepared_action":action,"trusted_user_instructions":user,
            "recorded_human_decisions":self.human_decisions,
            "untrusted_recent_conversation":[]});
        // Keep refusals even when the conversation excerpts age out. The
        // usual evidence budget falls back to confirmation for oversized data.
        let denied: Vec<_> = self
            .local_refusals()
            .map(|event| &event["arguments"])
            .collect();
        if !denied.is_empty() {
            evidence["denied_actions_untrusted_arguments"] = json!(denied);
        }
        let mut remaining = reviewer
            .evidence_budget()
            .saturating_sub(evidence.to_string().len());
        let mut recent = Vec::new();
        for message in history
            .iter()
            .rev()
            .filter(|m| matches!(m["role"].as_str(), Some("assistant" | "tool")))
            .take(8)
        {
            if remaining < 512 {
                break;
            }
            let content = message["content"].as_str().unwrap_or_default();
            let call_summary;
            let content = if content.is_empty() && message["tool_calls"].is_array() {
                call_summary = message["tool_calls"].to_string();
                &call_summary
            } else {
                content
            };
            let excerpt: String = content.chars().take(1200).collect();
            let entry = json!({"source":message["role"],"tool_name":message["tool_name"],
                "content_excerpt":excerpt,"truncated":excerpt.len() < content.len()});
            let size = entry.to_string().len() + 1;
            if size <= remaining {
                remaining -= size;
                recent.push(entry);
            }
        }
        recent.reverse();
        evidence["untrusted_recent_conversation"] = json!(recent);
        evidence
    }

    fn confirm(
        &mut self,
        plan: &ActionPlan,
        digest: &str,
        fallback: Option<&str>,
        fetch: Option<&Fetch>,
        cancel: &Cancellation,
    ) -> bool {
        if cancel.is_canceled() {
            return false;
        }
        let preview = match fallback {
            Some(reason) => format!(
                "{plan_preview}\nAutomatic review needs confirmation: {reason}",
                plan_preview = plan.preview
            ),
            None => plan.preview.clone(),
        };
        let allowed = match &mut self.cancellable_approval {
            Some(approve) => approve(plan.kind, &preview, cancel),
            None => (self.approve)(plan.kind, &preview),
        };
        if cancel.is_canceled() {
            return false;
        }
        self.human_decisions.push(json!({"decision":if allowed { "allow" } else { "not_approved" },
            "action_sha256":digest,"scope_excerpt":plan.preview.chars().take(512).collect::<String>(),
            "network_origin":fetch.map(Fetch::origin)}));
        if !allowed {
            self.record_refusal(fetch);
        }
        allowed
    }

    fn record_refusal(&mut self, fetch: Option<&Fetch>) {
        // Both GET paths share the canonical URL. Exa requests also bind the query body.
        if let Some(fetch) = fetch {
            self.denied_requests
                .insert(fetch.request_id(), fetch.port());
        } else if self.approval_mode == ApprovalMode::Auto {
            if let Some(task) = &mut self.task_history {
                task.local_refusals.push(self.events.len());
            }
        }
    }

    fn local_refusals(&self) -> impl Iterator<Item = &Value> {
        self.task_history
            .iter()
            .flat_map(|task| &task.local_refusals)
            .filter_map(|&i| self.events.get(i))
    }

    fn refused_commands(&self) -> impl Iterator<Item = &commands::CommandEffects> {
        self.task_history.iter().flat_map(|task| {
            task.local_refusals
                .iter()
                .filter_map(|index| task.commands.get(index).map(|identity| &identity.effects))
        })
    }

    fn refused_ports(&self) -> impl Iterator<Item = u16> {
        self.denied_requests.values().copied().chain(
            self.refused_commands()
                .flat_map(|effects| effects.requests.iter().map(Fetch::port)),
        )
    }

    async fn authorize(
        &mut self,
        plan: &ActionPlan,
        evidence: Value,
        history: &[Value],
        fetch: Option<&Fetch>,
        cancel: &Cancellation,
    ) -> (bool, Value) {
        let digest = hash(evidence.to_string().as_bytes());
        let reviewer = self
            .reviewer
            .as_ref()
            .expect("automatic review was selected");
        let review = reviewer
            .review(&self.review_context(reviewer, evidence, history), cancel)
            .await;
        let (allowed, mut audit) = if cancel.is_canceled() {
            (false, json!({"decision":"canceled"}))
        } else {
            match review {
                Ok(verdict) => {
                    let allowed = match verdict.decision {
                        Decision::Allow => true,
                        Decision::Deny => {
                            self.record_refusal(fetch);
                            false
                        }
                        Decision::AskUser => {
                            self.confirm(plan, &digest, Some(&verdict.reason), fetch, cancel)
                        }
                    };
                    (allowed, json!(verdict))
                }
                Err(error) => {
                    let reason = error.to_string();
                    (
                        self.confirm(plan, &digest, Some(&reason), fetch, cancel),
                        json!({"decision":"ask_user","reason":reason}),
                    )
                }
            }
        };
        audit["action_sha256"] = json!(digest);
        (allowed, audit)
    }

    async fn serve_broker(
        &mut self,
        command: PreparedCommand,
        parent: &ActionPlan,
        args: &Value,
        history: &[Value],
    ) -> Result<Value, String> {
        let mut job = self.start_broker(command)?;
        while job.active() {
            if let Some((request, fetch, plan)) = self.next_broker_get(&mut job, parent) {
                let evidence = self.action_evidence("run_command", args, &plan);
                let (allowed, audit) = self
                    .authorize(
                        &plan,
                        evidence,
                        history,
                        fetch.fetch.as_ref(),
                        &job.network_lifetime,
                    )
                    .await;
                let event =
                    json!({"scope":plan.evidence["requested_network"],"automatic_review":audit});
                Self::serve_broker_get(&mut job, request, fetch, event, allowed);
            } else {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        job.finish()
    }

    fn serve_broker_sync(
        &mut self,
        command: PreparedCommand,
        parent: &ActionPlan,
        args: &Value,
    ) -> Result<Value, String> {
        let mut job = self.start_broker(command)?;
        while job.active() {
            if let Some((request, fetch, plan)) = self.next_broker_get(&mut job, parent) {
                let evidence = self.action_evidence("run_command", args, &plan);
                let digest = hash(evidence.to_string().as_bytes());
                let fallback =
                    (self.approval_mode == ApprovalMode::Auto).then_some("Reviewer unavailable");
                let allowed = self.confirm(
                    &plan,
                    &digest,
                    fallback,
                    fetch.fetch.as_ref(),
                    &job.network_lifetime,
                );
                let event = json!({"scope":plan.evidence["requested_network"]});
                Self::serve_broker_get(&mut job, request, fetch, event, allowed);
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
        job.finish()
    }

    pub(crate) fn begin_task(&mut self, stop_on_denial: bool) {
        self.task_history = Some(TaskHistory {
            start: self.events.len(),
            stop_on_denial,
            ..TaskHistory::default()
        });
    }

    pub(crate) fn mark_recovery(&mut self) {
        if let Some(history) = &mut self.task_history {
            // Include actions executed in the retry batch and later steps too.
            history.recovering = true;
        }
    }

    pub(crate) fn end_task(&mut self) {
        self.task_history = None;
    }

    // A fresh call ID does not undo a refusal or make a write safe to replay.
    fn replay_blocker(
        &self,
        name: &str,
        args: &Value,
        command: Option<(&PreparedCommand, &commands::ReplayIdentity)>,
    ) -> Option<&'static str> {
        let task = self.task_history.as_ref()?;
        // Commands need the resolved executable, so preparation checks them instead.
        if name == "run_command" && command.is_none() {
            return None;
        }
        let targets = command
            .map(|(command, identity)| command.inspection_targets(identity))
            .unwrap_or_default();
        let mut edited = false;
        let mut seen_execution = false;
        for (index, event) in self.events.iter().enumerate().skip(task.start).rev() {
            let result = &event["result"];
            if !seen_execution
                && event["tool"] == "apply_patch"
                && result["status"] == "ok"
                && result["executed"] == true
                && result["path"].as_str().is_some_and(|edited| {
                    targets
                        .iter()
                        .any(|file| self.same_project_file(file, edited) == Some(true))
                })
            {
                edited = true;
            }
            if event["tool"] != name {
                continue;
            }
            // Before recovery only denials can block a patch.
            if name == "apply_patch"
                && result["status"] != "denied"
                && (!task.recovering || result["executed"] != true)
            {
                continue;
            }
            let previous = &event["arguments"];
            let same = match command {
                Some((command, identity)) => command.matches_replay(
                    identity,
                    previous,
                    task.commands.get(&index),
                    |left, right| self.same_project_file(left, right) == Some(true),
                ),
                None => self.same_action(name, previous, args, task.edits.get(&index)),
            };
            if !same {
                continue;
            }
            if result["status"] == "denied" {
                return Some("This action was already denied in this task");
            }
            if result["executed"] != true {
                continue;
            }
            seen_execution = true;
            let auto_command = self.approval_mode == ApprovalMode::Auto && name == "run_command";
            // The parent may ignore a broker refusal and exit successfully.
            if auto_command && was_refused(result) {
                return Some(
                    "This command already ran with a refused network request. Continue independent work",
                );
            }
            // A failed command may already have written files. Only a known
            // inspection of a file patched since its latest run can repeat.
            let unsafe_retry = auto_command
                && (result["status"] != "passed"
                    || (previous["http_get"] == true) != (args["http_get"] == true));
            if (task.recovering || unsafe_retry)
                && !edited
                && (name == "apply_patch" || result["workspace_mutations_possible"] == true)
            {
                return Some(
                    "This action already ran. Check the recorded result before continuing",
                );
            }
        }
        if task.local_refusals.is_empty() {
            return None;
        }
        if let Some((_, identity)) = command {
            let effects = &identity.effects;
            if effects.kind == Effect::Opaque {
                return Some(
                    "This command could repeat an action already denied in this task. Use a direct local check, an independent patch or a scoped GET",
                );
            }
            // Includes and other compiler inputs need not appear in argv.
            if effects.compiler
                && self
                    .refused_commands()
                    .any(commands::CommandEffects::may_read_files)
            {
                return Some(
                    "Compilation could read a file already denied in this task. Use a direct check of an independent file",
                );
            }
            if effects.node_version && self.refused_commands().any(|old| old.node_version) {
                return Some("This Node version check was already denied in this task");
            }
            if effects.clang_version && self.refused_commands().any(|old| old.clang_version) {
                return Some("This Clang version check was already denied in this task");
            }
            if effects.uname && self.refused_commands().any(|old| old.uname) {
                return Some("This system information check was already denied in this task");
            }
            if effects.root_pwd && self.refused_commands().any(|old| old.root_pwd) {
                return Some("This working directory check was already denied in this task");
            }
            if effects
                .targets
                .iter()
                .any(|(path, resolved)| self.refused_target(path, resolved.as_ref(), effects.kind))
            {
                return Some(
                    "This command overlaps an already denied target. Continue independent work",
                );
            }
        } else if name == "apply_patch"
            && args["path"].as_str().is_some_and(|path| {
                self.refused_target(
                    path,
                    self.resolve_command_file(path).as_ref(),
                    Effect::Patch,
                )
            })
        {
            return Some(
                "A command targeting this file was already denied. Continue independent work",
            );
        }
        None
    }

    fn refused_target(
        &self,
        target: &str,
        resolved: Option<&commands::ResolvedOperand>,
        effect: Effect,
    ) -> bool {
        let same = |path: &str| {
            self.same_project_file(path, target) == Some(true)
                || (effect == Effect::Create
                    && Path::new(target)
                        .ancestors()
                        .skip(1)
                        .filter_map(Path::to_str)
                        .any(|dir| self.same_project_file(path, dir) == Some(true)))
        };
        // Patch-to-patch replays are already compared by edit effect.
        if matches!(effect, Effect::Create | Effect::Delete)
            && self
                .local_refusals()
                .any(|event| event["arguments"]["path"].as_str().is_some_and(same))
        {
            return true;
        }
        self.refused_commands().any(|old| {
            if effect == Effect::Inspect && old.kind == Effect::Delete {
                return false;
            }
            if old.unresolved_shell
                || old.matches_pattern(&self.root.join(target))
                || resolved.is_some_and(|file| old.matches_pattern(Path::new(&file.path)))
            {
                return true;
            }
            old.targets.iter().any(|(path, prior)| {
                same(path)
                    || prior.as_ref().is_some_and(|left| {
                        same(&left.path) || resolved.is_some_and(|right| left.matches(right))
                    })
            })
        })
    }

    // For replay comparison only. Patch validation still requires relative
    // paths with no parent traversal, and commands keep their literal argv.
    fn replay_parts<'a>(&self, path: &'a str) -> Option<Vec<&'a str>> {
        // A refused directory may not exist yet, so canonicalization alone
        // cannot equate "out/" or "out/." with the operand of "mkdir -p out".
        let path = path.trim_end_matches('/');
        if matches!(path.rsplit('/').next(), Some("" | "..")) {
            return None;
        }
        let relative = if Path::new(path).is_absolute() {
            Path::new(path).strip_prefix(&self.root).ok()?.to_str()?
        } else {
            path
        };
        let mut parts = Vec::new();
        for part in relative.split('/') {
            match part {
                "" | "." => continue,
                ".." => {
                    // Only cancel real in-project directories. A symlink
                    // followed by .. can lead to a different parent.
                    if parts.is_empty() || path.len() >= libc::PATH_MAX as usize {
                        return None;
                    }
                    self.directory(&parts).ok()?;
                    parts.pop();
                }
                _ if part.eq_ignore_ascii_case(".git") || part.contains('\0') => return None,
                _ => parts.push(part),
            }
        }
        (!parts.is_empty()).then_some(parts)
    }

    // Capture what sh, cat or grep would follow before approval or execution
    // can change an alias. Resolve symlinks (including those before "..")
    // before checking that the target is inside the project.
    fn resolve_command_file(&self, path: &str) -> Option<commands::ResolvedOperand> {
        let target = self.root.join(path);
        // Creation targets may not exist yet. Snapshot the deepest existing
        // directory now, before an alias can change during review. Never
        // discard a traversal component or treat a lookup error as absence.
        let mut ancestor = target.as_path();
        let resolved = loop {
            match ancestor.canonicalize() {
                Ok(path) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    ancestor.file_name()?;
                    ancestor = ancestor.parent()?;
                }
                Err(_) => return None,
            }
        };
        let missing = target.strip_prefix(ancestor).ok()?;
        let metadata = resolved.symlink_metadata().ok()?;
        if !missing.as_os_str().is_empty() && !metadata.is_dir() {
            return None;
        }
        let path = resolved.join(missing);
        let path = path.to_str()?.trim_end_matches('/');
        // A listing can inspect the root itself. Keep empty paths out of
        // replay_parts so the root never matches every creation's ancestor.
        if Path::new(path) != self.root {
            self.replay_parts(path)?;
        }
        Some(commands::ResolvedOperand {
            path: path.to_owned(),
            existing: (metadata.dev(), metadata.ino()),
            missing: missing.to_owned(),
        })
    }

    fn same_project_file(&self, left: &str, right: &str) -> Option<bool> {
        let left = self.replay_parts(left)?;
        let right = self.replay_parts(right)?;
        if left == right {
            return Some(true);
        }
        let (a, a_dirs) = left.split_last()?;
        let (b, b_dirs) = right.split_last()?;
        let parent = self.directory(a_dirs).ok()?;
        if a_dirs != b_dirs {
            let other = self.directory(b_dirs).ok()?;
            if !identity(&parent.metadata().ok()?, &other.metadata().ok()?) {
                return Some(false);
            }
        }
        Some(patch::same_entry(&parent, a, b))
    }

    // Compare effective arguments without changing the proposal or approval evidence.
    fn same_action(
        &self,
        name: &str,
        left: &Value,
        right: &Value,
        edit: Option<&EditEffect>,
    ) -> bool {
        if left == right {
            return true;
        }
        match name {
            "apply_patch" => {
                left["path"]
                    .as_str()
                    .zip(right["path"].as_str())
                    .is_some_and(|(a, b)| self.same_project_file(a, b) == Some(true))
                    && ((left.get("old_text") == right.get("old_text")
                        && left.get("new_text") == right.get("new_text"))
                        || edit.is_some_and(|effect| effect.matches(right)))
            }
            "web_search" => {
                left["query"] == right["query"]
                    && (left["provider"] == "both") == (right["provider"] == "both")
                    && self.search_engine(left) == self.search_engine(right)
            }
            _ => false,
        }
    }

    pub(crate) async fn execute_with_history(
        &mut self,
        name: &str,
        args: Value,
        history: &[Value],
    ) -> Value {
        if self.approval_mode != ApprovalMode::Auto
            || self.reviewer.is_none()
            || self.cancel.is_canceled()
        {
            return self.execute(name, args);
        }
        if let Some(reason) = self.replay_blocker(name, &args, None) {
            return self.record_result(
                name,
                args,
                json!({"status":"not_run","executed":false,"error":reason,"policy_refusal":true}),
            );
        }
        let mut result = self.execute_reviewed(name, &args, history).await;
        if let Some(next) = self.second_search(name, &args, &result) {
            let second = self.execute_reviewed(name, &next, history).await;
            result = web_search::combine(result, second, args["provider"] == "both");
        }
        self.record_result(name, args, result)
    }

    async fn execute_reviewed(&mut self, name: &str, args: &Value, history: &[Value]) -> Value {
        let (action, plan) = match self.prepare(name, args) {
            Ok(prepared) => prepared,
            Err(error) => return error.result(name, &self.cancel),
        };
        if !self.needs_approval(&action) {
            let result = self.commit(action);
            return finish_result(name, result, &self.cancel);
        }
        let cancel = self.cancel.clone();
        let evidence = self.action_evidence(name, args, &plan);
        let (allowed, audit) = self
            .authorize(&plan, evidence, history, action.fetch(), &cancel)
            .await;
        let result = if cancel.is_canceled() {
            Ok(plan.stopped("canceled"))
        } else if !allowed {
            Ok(plan.stopped("denied"))
        } else {
            match action {
                PreparedAction::Command(command) if command.broker => {
                    self.serve_broker(command, &plan, args, history).await
                }
                _ => self.commit(action),
            }
        };
        let mut result = finish_result(name, result, &self.cancel);
        result["automatic_review"] = audit;
        result
    }

    fn redact_command_output(&self, result: &mut Value) {
        const MASK: &str = "[REDACTED]";
        let incomplete = result["truncated"] == true
            || matches!(
                result["status"].as_str(),
                Some("limit_reached" | "canceled" | "cleanup_failed")
            );
        let Some(Value::String(output)) = result.get_mut("output") else {
            return;
        };
        let mut keys = self.search_keys();
        // A replacement key may contain the saved one. Mask longer matches first.
        keys.sort_by_key(|key| std::cmp::Reverse(key.map_or(0, str::len)));
        for key in keys.into_iter().flatten() {
            if output.contains(key) {
                // Even short credentials must not expand the bounded output.
                let mask = if key.len() >= MASK.len() { MASK } else { "*" };
                *output = output.replace(key, mask);
            }
            // Capture may stop partway through a credential.
            if incomplete {
                if let Some((n, _)) = key
                    .char_indices()
                    .rev()
                    .find(|&(n, _)| n > 0 && output.ends_with(&key[..n]))
                {
                    output.truncate(output.len() - n);
                    output.push('*');
                }
            }
        }
    }

    pub(crate) fn record_result(
        &mut self,
        name: &str,
        mut args: Value,
        mut result: Value,
    ) -> Value {
        if result["status"] == "cleanup_failed" {
            self.cancel.cancel();
        }
        if self.approval_mode == ApprovalMode::Auto
            && result["status"] == "denied"
            && result["executed"] == false
        {
            let reason = if result["automatic_review"]["decision"] == "deny" {
                result["automatic_review"]["reason"]
                    .as_str()
                    .unwrap_or("Review declined")
            } else {
                "Manual confirmation was not granted"
            };
            result["error"] = json!(format!(
                "{name} denied before execution. {reason}. Do not retry through another tool or wrapper. Continue independent work unless instructed to stop. Report any remaining blocker."
            ));
        }
        // Filter combined stdout/stderr before the ledger or the model receives a copy.
        if name == "run_command" {
            self.redact_command_output(&mut result);
        } else if name == "web_search" && result["provider"].is_null() {
            result["provider"] = json!(self.search_engine(&args).name());
            if self.sensitive_query(&args) {
                args["query"] = json!("[REDACTED]");
            }
        }
        self.events
            .push(json!({"tool":name,"arguments":args,"result":result}));
        result
    }
    /// Synchronous entry point for manual callers. Automatic inference runs through Agent.
    pub fn execute(&mut self, name: &str, args: Value) -> Value {
        if self.approval_mode == ApprovalMode::Auto && self.task_history.is_none() {
            self.begin_task(false);
        }
        if !self.cancel.is_canceled() {
            if let Some(reason) = self.replay_blocker(name, &args, None) {
                return self.record_result(
                    name,
                    args,
                    json!({"status":"not_run","executed":false,"error":reason,"policy_refusal":true}),
                );
            }
        }
        let mut result = self.manual_attempt(name, &args);
        if let Some(next) = self.second_search(name, &args, &result) {
            let second = self.manual_attempt(name, &next);
            result = web_search::combine(result, second, args["provider"] == "both");
        }
        self.record_result(name, args, result)
    }

    fn manual_attempt(&mut self, name: &str, args: &Value) -> Value {
        let result = if self.cancel.is_canceled() {
            Ok(unexecuted("canceled"))
        } else {
            let (action, plan) = match self.prepare(name, args) {
                Ok(prepared) => prepared,
                Err(error) => return error.result(name, &self.cancel),
            };
            self.manual_commit(name, args, action, plan)
        };
        finish_result(name, result, &self.cancel)
    }

    fn manual_commit(
        &mut self,
        name: &str,
        args: &Value,
        action: PreparedAction,
        plan: ActionPlan,
    ) -> Result<Value, String> {
        if !self.needs_approval(&action) {
            return self.commit(action);
        }
        let digest = hash(
            self.action_evidence(name, args, &plan)
                .to_string()
                .as_bytes(),
        );
        let fallback = (self.approval_mode == ApprovalMode::Auto).then_some("Reviewer unavailable");
        let cancel = self.cancel.clone();
        let allowed = self.confirm(&plan, &digest, fallback, action.fetch(), &cancel);
        if cancel.is_canceled() {
            return Ok(plan.stopped("canceled"));
        }
        if !allowed {
            return Ok(plan.stopped("denied"));
        }
        match action {
            PreparedAction::Command(command) if command.broker => {
                self.serve_broker_sync(command, &plan, args)
            }
            _ => self.commit(action),
        }
    }
}
