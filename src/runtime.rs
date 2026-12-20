use crate::{
    Cancellation,
    action::{ActionPlan, PrepareError, finish_result, unexecuted, was_refused},
    commands::{self, ExecutionPolicy, PreparedCommand},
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

#[path = "download.rs"]
mod download;
#[cfg(target_os = "macos")]
#[path = "outbound.rs"]
mod outbound;
pub use download::DownloadLimits;
#[cfg(target_os = "macos")]
pub(crate) use outbound::Connections;

#[path = "patch.rs"]
pub(crate) mod patch;

pub use crate::action::{Approval, ApprovalMode, SandboxMode};
#[cfg(test)]
type CommitHook = Box<dyn FnMut(&str)>;
type CancellableApproval = Box<dyn FnMut(&str, &str, &Cancellation) -> bool>;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum PatchMode {
    #[default]
    V1,
    V2,
}

pub struct Runtime {
    patch_mode: PatchMode,
    pub full_patch_plan: bool,
    pub root: PathBuf,
    root_fd: File,
    pub approve: Approval,
    cancellable_approval: Option<CancellableApproval>,
    pub approval_mode: ApprovalMode,
    pub sandbox_mode: SandboxMode,
    pub reviewer: Option<Reviewer>,
    pub download: DownloadLimits,
    pub download_progress: fn(u64, Option<u64>),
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
    #[cfg(target_os = "macos")]
    outbound: outbound::Permissions,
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
    #[cfg(test)]
    fail_patch_step: Option<&'static str>,
}

#[derive(Default)]
struct TaskHistory {
    start: usize,
    stop_on_denial: bool,
    protect_completed_patches: bool,
    // Keep the identity at preparation time even if an alias is later retargeted.
    commands: HashMap<usize, commands::ReplayIdentity>,
    edits: HashMap<usize, EditEffect>,
    batches: HashMap<usize, Vec<patch::Effect>>,
    committed_directories: Vec<String>,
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
                "Project paths cannot follow symlinks".into(),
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

impl PatchSource {
    fn matches(&self, before: &Self) -> bool {
        self.bytes == before.bytes
            && patch::Fingerprint::new(&self.info) == patch::Fingerprint::new(&before.info)
    }

    // Keep the pre-rename descriptor open so a replacement cannot reuse its inode.
    fn matches_renamed_entry(&self, parent: &File, name: &str) -> bool {
        Runtime::read(parent, name).is_ok_and(|current| {
            current.bytes == self.bytes
                && patch::Fingerprint::new(&current.info)
                    .matches_after_rename(&patch::Fingerprint::new(&self.info))
        })
    }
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
    Batch(Box<patch::PatchPlan>),
    ReadSource(String),
    Command(PreparedCommand),
    Search(Engine, PreparedCommand),
    Download(PreparedCommand, download::Destination),
}

impl PreparedAction {
    fn fetch(&self) -> Option<&Fetch> {
        match self {
            Self::Command(command) | Self::Search(_, command) | Self::Download(command, _) => {
                command.fetch.as_ref()
            }
            Self::Patch(_) | Self::Batch(_) | Self::ReadSource(_) => None,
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
    Canceled,
    RecoveryRequired,
}

enum RenameMode {
    Exchange,
    Exclusive,
}

fn rename_entry(
    parent: &File,
    from: &CString,
    to: &CString,
    mode: RenameMode,
) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let (rename, flag) = (
        libc::renameatx_np,
        match mode {
            RenameMode::Exchange => libc::RENAME_SWAP,
            RenameMode::Exclusive => libc::RENAME_EXCL,
        },
    );
    #[cfg(target_os = "linux")]
    let (rename, flag) = (
        libc::renameat2,
        match mode {
            RenameMode::Exchange => libc::RENAME_EXCHANGE,
            RenameMode::Exclusive => libc::RENAME_NOREPLACE,
        },
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let fd = parent.as_raw_fd();
        // SAFETY: both names are NUL-terminated and relative to a live directory fd.
        if unsafe { rename(fd, from.as_ptr(), fd, to.as_ptr(), flag) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("Atomic patch rename is unavailable for {to:?}"),
    ))
}

// Own both the inode and its staging name so cleanup can check identity.
struct StagedFile<'a> {
    parent: &'a File,
    name: CString,
    file: File,
    preserve: bool,
}
impl<'a> StagedFile<'a> {
    fn staging_name(kind: &str) -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        format!(
            ".cognix-{kind}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    fn create(parent: &'a File, kind: &str) -> Result<(String, Self), String> {
        let staging = Self::staging_name(kind);
        let file = openat(
            parent,
            &staging,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(err)?;
        let temporary = Self {
            parent,
            name: cstring(&staging)?,
            file,
            preserve: false,
        };
        Ok((staging, temporary))
    }

    fn publish_new(&self, target: &CString) -> Result<(), String> {
        let fd = self.parent.as_raw_fd();
        // linkat enforces destination absence, including dangling links.
        if unsafe { libc::linkat(fd, self.name.as_ptr(), fd, target.as_ptr(), 0) } < 0 {
            return Err(err(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    fn owns_name(&self) -> bool {
        self.file_at(&self.name)
    }

    fn file_at(&self, name: &CString) -> bool {
        self.checked_file_at(name).unwrap_or(false)
    }

    fn checked_file_at(&self, name: &CString) -> std::io::Result<bool> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        let info = self.file.metadata()?;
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
            return Err(std::io::Error::last_os_error());
        }
        let st = unsafe { st.assume_init() };
        // dev_t is signed on macOS and u64 on Linux.
        #[allow(clippy::unnecessary_cast)]
        let device = st.st_dev as u64;
        Ok(device == info.dev() && st.st_ino == info.ino())
    }

    fn cleanup(&mut self) -> std::io::Result<()> {
        self.cleanup_checked(None, || true)
    }

    fn cleanup_checked(
        &mut self,
        patch_bytes: Option<&[u8]>,
        parent_unchanged: impl FnOnce() -> bool,
    ) -> std::io::Result<()> {
        if self.preserve {
            return Ok(());
        }
        // Never retry in Drop after reporting a name for manual recovery.
        self.preserve = true;
        match self.checked_file_at(&self.name) {
            Ok(true) => {}
            Ok(false) => return Err(std::io::Error::other("Staging name was replaced")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
        if let Some(expected) = patch_bytes {
            // An editor can rewrite the same inode. Read the pinned descriptor
            // even when publication has linked it under a second name.
            use std::os::unix::fs::FileExt;
            let mut bytes = vec![0; expected.len()];
            self.file.read_exact_at(&mut bytes, 0)?;
            if bytes != expected || self.file.metadata()?.len() != expected.len() as u64 {
                return Err(std::io::Error::other("Staging contents changed"));
            }
            // The pinned directory may have moved during the content checks.
            // Check the entry itself last, after reopening the parent path.
            if !parent_unchanged() {
                return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
            }
            if !self.checked_file_at(&self.name)? {
                return Err(std::io::Error::other("Staging name was replaced"));
            }
        }
        // SAFETY: the checked name is relative to the live parent descriptor.
        if unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.name.as_ptr(), 0) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        Ok(())
    }

    fn exchange(&self, target: &CString) -> std::io::Result<()> {
        rename_entry(self.parent, &self.name, target, RenameMode::Exchange)
    }
}
impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        let _ = self.cleanup();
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
            patch_mode: PatchMode::V1,
            full_patch_plan: false,
            root,
            root_fd,
            approve,
            cancellable_approval: None,
            approval_mode: ApprovalMode::default(),
            sandbox_mode: SandboxMode::default(),
            reviewer: None,
            download: DownloadLimits::default(),
            download_progress: |_, _| {},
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
            #[cfg(target_os = "macos")]
            outbound: outbound::Permissions::default(),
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
            #[cfg(test)]
            fail_patch_step: None,
        })
    }

    /// Select the contract once, before any task or tool calls.
    pub fn with_patch_mode(mut self, mode: PatchMode) -> Self {
        assert!(self.events.is_empty() && self.task_history.is_none());
        self.patch_mode = mode;
        self
    }

    pub fn patch_mode(&self) -> PatchMode {
        self.patch_mode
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

    fn contains_search_key(&self, text: &str) -> bool {
        self.search_keys()
            .into_iter()
            .flatten()
            .any(|key| text.contains(key))
    }

    pub(crate) fn sensitive_query(&self, args: &Value) -> bool {
        args["query"]
            .as_str()
            .is_some_and(|query| self.contains_search_key(query))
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
    fn observe_patch_source(&mut self, path: &str) -> Result<Value, PrepareError> {
        self.seen.remove(path);
        self.patch_reads.remove(path);
        patch::validate_path(path).map_err(PrepareError::Patch)?;
        let parts = Self::parts(path)?;
        let (name, parent_parts) = parts.split_last().unwrap();
        let parent = self.directory(parent_parts)?;
        let source = Self::read(&parent, name)?;
        let text = std::str::from_utf8(&source.bytes).map_err(err)?;
        if text.contains('\0') {
            return Err("Binary files are unsupported".into());
        }
        // Redacting bytes would give the model a different source from the
        // one bound to the hash and to the subsequent approval preview.
        if self.contains_search_key(text) {
            return Err(PrepareError::Refused(
                "Patch source contains a configured search credential".into(),
            ));
        }
        let digest = hash(&source.bytes);
        let evidence = patch::ReadEvidence::new(&parent, name, &source.info, &digest);
        self.parent_unchanged(parent_parts, &parent)?;
        if !evidence.captured() {
            return Err("Source changed during observation".into());
        }
        self.patch_reads.insert(path.into(), evidence);
        self.seen.insert(path.into(), digest.clone());
        Ok(json!({"path":path,"sha256":digest,"content":text,"executed":true}))
    }
    fn parent_unchanged(&self, parts: &[&str], parent: &File) -> Result<(), String> {
        let root = self.root.symlink_metadata().map_err(err)?;
        if !root.is_dir() || !identity(&root, &self.root_fd.metadata().map_err(err)?) {
            return Err("Project root changed during session".into());
        }
        let fresh = self.directory(parts).map_err(err)?;
        if !identity(
            &fresh.metadata().map_err(err)?,
            &parent.metadata().map_err(err)?,
        ) {
            return Err("Parent directory changed during action".into());
        }
        Ok(())
    }
    fn patch_parent_unchanged(&self, path: &str, parent: &File) -> bool {
        let parts: Vec<_> = path.split('/').collect();
        self.parent_unchanged(&parts[..parts.len() - 1], parent)
            .is_ok()
    }
    fn destination_absent(parent: &File, name: &CString) -> Result<(), PrepareError> {
        match entry_mode(parent, name) {
            Ok(libc::S_IFLNK) => Err(PrepareError::Refused(
                "Project paths cannot follow symlinks".into(),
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
        if !current.matches(before) {
            return Err(STALE_PATCH.into());
        }
        Ok(())
    }
    fn publish_update(
        &mut self,
        temporary: &mut StagedFile<'_>,
        path: &str,
        target: &CString,
        before: &PatchSource,
        staging_matches: impl FnOnce(&PatchSource) -> bool,
        metadata_matches: impl Fn(&PatchSource) -> bool,
    ) -> Result<PatchPublication, String> {
        let staging = temporary.name.to_str().map_err(err)?;
        // Refuse an observed save before exchanging names. Keep checking the
        // displaced entry below for races after this final read.
        let target_name = target.to_str().map_err(err)?;
        #[cfg(test)]
        if let Some(h) = &mut self.hook {
            h("before_exchange");
        }
        let at_exchange = Self::read(temporary.parent, target_name).map_err(|_| STALE_PATCH)?;
        if !at_exchange.matches(before) || !metadata_matches(&at_exchange) {
            return Err(STALE_PATCH.into());
        }
        #[cfg(test)]
        if let Some(h) = &mut self.hook {
            h("after_exchange_check");
        }
        // The staging name or its contents can change during source inspection.
        // Reopen it and check both the approved replacement and our pinned inode.
        let staged = Self::read(temporary.parent, staging).map_err(|_| STALE_PATCH)?;
        let staged_fingerprint = patch::Fingerprint::new(&staged.info);
        if !staging_matches(&staged)
            || !metadata_matches(&staged)
            || !self.patch_parent_unchanged(path, temporary.parent)
            || patch::Fingerprint::new(&temporary.file.metadata().map_err(err)?)
                != staged_fingerprint
            || !temporary.owns_name()
        {
            return Err(STALE_PATCH.into());
        }
        if self.cancel.is_canceled() {
            return Ok(PatchPublication::Canceled);
        }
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
        let staged_unchanged = |temporary: &StagedFile<'_>| {
            temporary.file.metadata().is_ok_and(|info| {
                patch::Fingerprint::new(&info).matches_after_rename(&staged_fingerprint)
            })
        };
        let displaced = Self::read(temporary.parent, staging).ok().filter(|source| {
            source.bytes == before.bytes
                && patch::Fingerprint::new(&source.info)
                    .matches_after_rename(&patch::Fingerprint::new(&before.info))
                && metadata_matches(source)
                && temporary.file_at(target)
                && staged_unchanged(temporary)
        });
        if !self.patch_parent_unchanged(path, temporary.parent) {
            // Neither cleanup nor a reverse exchange is safe in a detached directory.
            temporary.preserve = true;
            return Ok(PatchPublication::RecoveryRequired);
        }
        if let Some(displaced) = displaced {
            // The preview keeps the original inode open, so it cannot be recycled.
            // Cleanup now owns the verified original instead of the published file.
            temporary.file = displaced.file;
            return Ok(PatchPublication::Applied);
        }

        // Verify both sides before and after attempting the reverse exchange.
        if at_exchange.matches_renamed_entry(temporary.parent, staging)
            && temporary.file_at(target)
            && staged_unchanged(temporary)
            && self.patch_parent_unchanged(path, temporary.parent)
            && temporary.exchange(target).is_ok()
            && temporary.owns_name()
            && staged_unchanged(temporary)
            && at_exchange.matches_renamed_entry(temporary.parent, target_name)
        {
            return Err(STALE_PATCH.into());
        }
        temporary.preserve = true;
        Ok(PatchPublication::RecoveryRequired)
    }
    fn record_file_change(&mut self, path: &str) {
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
        self.parent_unchanged(parent_parts, &parent)?;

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
        self.parent_unchanged(parent_parts, &parent)?;
        Self::check_patch_target(&parent, name, &target, before.as_ref())?;

        let (staging, mut temporary) = StagedFile::create(&parent, "patch")?;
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
        self.parent_unchanged(parent_parts, &parent)?;
        let staged_info = temporary.file.metadata().map_err(err)?;
        if !temporary.owns_name() || staged_info.nlink() != 1 {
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
            self.publish_update(
                &mut temporary,
                &normalized,
                &target,
                before,
                |staged| {
                    staged.bytes == after.as_bytes()
                        && patch::Fingerprint::new(&staged.info)
                            == patch::Fingerprint::new(&staged_info)
                },
                |_| true,
            )?
        } else {
            temporary.publish_new(&target)?;
            PatchPublication::Applied
        };
        if let PatchPublication::Canceled = publication {
            return Ok(json!({"status":"canceled","path":normalized,"executed":false}));
        }
        // Own the evidence before cleanup or reporting cancellation.
        self.record_file_change(&normalized);
        if let PatchPublication::RecoveryRequired = publication {
            // Both names were affected by the exchange and require inspection.
            let recovery_path = Path::new(&normalized).with_file_name(&staging);
            let recovery_path = recovery_path.to_str().unwrap();
            self.record_file_change(recovery_path);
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
        if self.patch_mode == PatchMode::V2 {
            match name {
                "apply_patch" => {
                    let (batch, plan) = self.plan_batch(args).map_err(PrepareError::Patch)?;
                    if let Some(task) = &mut self.task_history {
                        task.batches.insert(self.events.len(), batch.effects());
                    }
                    return Ok((PreparedAction::Batch(Box::new(batch)), plan));
                }
                "read_patch_source" => {
                    let path = args["path"]
                        .as_str()
                        .filter(|_| args.as_object().is_some_and(|o| o.len() == 1))
                        .ok_or("Expected only a string path")?;
                    patch::validate_path(path).map_err(PrepareError::Patch)?;
                    return Ok((
                        PreparedAction::ReadSource(path.into()),
                        ActionPlan {
                            kind: "read",
                            path: Some(path.into()),
                            evidence: json!({"path":path}),
                            preview: format!("Read patch source {path:?}"),
                        },
                    ));
                }
                _ => {}
            }
        }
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
                "Choose either --allow-local-dev for direct local TCP or --allow-loopback for the Unix socket relay".into(),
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
                self.denied_requests.values().copied(),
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
                    self.denied_requests.values().copied(),
                )
                .map_err(PrepareError::Refused)?;
            prepared.enable_loopback(grant)?;
        }
        if args.get("tcp_relay").is_some() || args.get("network_scope").is_some() {
            if let Some(conflict) = prepared.proxy_conflict() {
                let options = ["tcp_relay", "network_scope"]
                    .into_iter()
                    .filter(|key| args.get(key).is_some())
                    .collect::<Vec<_>>()
                    .join(" and ");
                return Err(PrepareError::Refused(format!(
                    "Cannot enforce {options} with {conflict}. Omit {options} or use a sandboxed proxy command, including --allow-local-dev."
                )));
            }
            #[cfg(target_os = "macos")]
            if let Some(target) = args["tcp_relay"].as_str() {
                commands::proxy::Destination::parse(target, None)
                    .map_err(|reason| format!("Invalid tcp_relay. {reason}"))?;
            }
        }
        if let Some(fetch) = &prepared.fetch {
            // All fixed GETs share the same URL refusal boundary.
            self.check_network_request(fetch)
                .map_err(PrepareError::Refused)?;
            if prepared.download_path().is_some() {
                return self.prepare_download(prepared);
            }
        } else if self.task_history.is_some() {
            let identity = prepared.replay_identity(|path| self.resolve_command_file(path));
            prepared.check_sensitive_command(&identity);
            if policy == ExecutionPolicy::Sandbox(SandboxMode::WorkspaceWrite) {
                prepared.denied_writes = self
                    .denied_patch_paths()
                    .map(|path| self.root.join(path))
                    .collect();
            }
            if let Some(reason) = self.replay_blocker(name, args, Some((&prepared, &identity))) {
                return Err(PrepareError::Refused(reason.into()));
            }
            if let Some(task) = &mut self.task_history {
                task.commands.insert(self.events.len(), identity);
            }
        }
        let mut plan = prepared.plan();
        if prepared.proxy_conflict().is_none() {
            #[cfg(target_os = "macos")]
            self.outbound.describe_session(&mut plan);
            if let Some(target) = args["tcp_relay"].as_str() {
                plan.preview.push_str(&format!(
                    "\nTCP relay to {target} requires destination approval on connection."
                ));
            }
            if args["network_scope"] == "session" {
                plan.preview.push_str("\nDestination decisions will request access for all sandboxed proxy commands in this session.");
            }
        }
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
        #[cfg(target_os = "macos")]
        if self.outbound.denied(fetch) {
            return Err("TCP access to this destination was refused in this session".into());
        }
        if self.denied_requests.contains_key(&fetch.request_id()) {
            return Err("This HTTP(S) request was previously refused in this session".into());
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
        let active = job.active();
        if !approved || !active {
            event["executed"] = json!(false);
            if active {
                event["status"] = json!("denied");
                event["error"] =
                    json!("GET not approved for an active command. Do not retry a refusal.");
                if job.stop_on_denial {
                    job.cancel.cancel();
                }
            } else {
                event["status"] = json!("stopped");
                event["error"] = json!("GET stopped because the command is no longer active.");
            }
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
            PreparedAction::Batch(batch) => Ok(self.commit_batch(&batch)),
            PreparedAction::ReadSource(path) => Ok(self
                .observe_patch_source(&path)
                .unwrap_or_else(|e| e.result("read_patch_source", &self.cancel))),
            PreparedAction::Download(command, destination) => {
                Ok(self.commit_download(command, destination, download::available_bytes))
            }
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
        match (self.approval_mode, action) {
            (_, PreparedAction::Batch(_)) => true,
            (_, PreparedAction::ReadSource(_)) => false,
            (ApprovalMode::FullAccess, _) => false,
            (mode, PreparedAction::Command(command)) => {
                command.needs_approval(mode == ApprovalMode::Auto)
            }
            _ => true,
        }
    }

    fn action_evidence(&self, name: &str, args: &Value, plan: &ActionPlan) -> Value {
        let definition = schema::tools_for(self.patch_mode)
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
            "approval_required_because": if plan.evidence["download"].is_object() { "This GET sends request data and creates a new project file with untrusted contents" }
                else if plan.kind == "patch" { "This action changes a project file through the bounded patch executor" }
                else if plan.kind == "network" { "Public TCP permits arbitrary traffic including CONNECT tunnels, multiple requests and uploads. Review the parent command and grant lifetime." }
                else if plan.evidence["requested_network"]["transport"] == "direct" { "This command and its children receive direct local TCP access under the specified listener and client rules for this command only. Public TCP requires separate destination approval" }
                else if plan.evidence["requested_network"]["protocol"] == "tcp" { "This command and its children can exchange raw TCP traffic through the specified loopback relay for this command only" }
                else if !plan.evidence["requested_network"].is_null() { "This HTTP(S) request transmits request data to a new destination for this action" }
                else if plan.evidence["http_get_broker"] == true { "This command requests the private GET broker. Each destination requires separate approval" }
                else { "The command matches a destructive or sensitive operation requiring review" }})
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
        if !allowed && plan.kind != "network" {
            self.record_refusal(fetch);
        }
        allowed
    }

    fn record_refusal(&mut self, fetch: Option<&Fetch>) {
        // Both GET paths share the canonical URL. Exa requests also bind the query body.
        if let Some(fetch) = fetch {
            #[cfg(target_os = "macos")]
            self.outbound.block_tunnels(fetch);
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

    // Only approval refusals have validated plans. Never interpret paths from
    // malformed or unstarted tool calls as sandbox rules.
    fn denied_patch_paths(&self) -> impl Iterator<Item = &str> {
        self.task_history.iter().flat_map(|task| {
            task.local_refusals.iter().flat_map(|i| {
                let single = self
                    .events
                    .get(*i)
                    .filter(|event| event["tool"] == "apply_patch")
                    .and_then(|event| event["result"]["path"].as_str());
                single.into_iter().chain(
                    task.batches
                        .get(i)
                        .into_iter()
                        .flatten()
                        .flat_map(patch::Effect::paths),
                )
            })
        })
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
                            if plan.kind != "network" {
                                self.record_refusal(fetch);
                            }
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

    pub(crate) fn protect_completed_patches(&mut self) {
        if let Some(history) = &mut self.task_history {
            // An edit can still match its original span after being applied.
            history.protect_completed_patches = true;
        }
    }

    pub(crate) fn end_task(&mut self) {
        self.task_history = None;
    }

    // The agent rejects duplicate call IDs before dispatch. For fresh commands
    // only refusals carry over, regardless of exit status or context compaction.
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
        let mut intent = None;
        for (index, event) in self.events.iter().enumerate().skip(task.start).rev() {
            if event["tool"] != name {
                continue;
            }
            let result = &event["result"];
            let reason = if result["status"] == "denied" {
                "This action was already denied in this task"
            } else if name == "apply_patch"
                && (task.protect_completed_patches || self.patch_mode == PatchMode::V2)
                && result["executed"] == true
            {
                "This patch already ran. Check the recorded result before continuing"
            } else if command.is_some()
                && self.approval_mode == ApprovalMode::Auto
                && result["executed"] == true
                && was_refused(result)
            {
                #[cfg(target_os = "macos")]
                if outbound::changed_refused_relay(&event["arguments"], args, result) {
                    continue;
                }
                // The parent can ignore a refused network request and exit successfully.
                "This command had a refused network request. Continue independent work"
            } else {
                continue;
            };
            let previous = &event["arguments"];
            if let Some(effects) = task.batches.get(&index) {
                let next = intent
                    .get_or_insert_with(|| patch::PatchIntent::parse(args.to_string().as_bytes()));
                if next.as_ref().is_ok_and(|intent| {
                    effects.iter().enumerate().any(|(i, effect)| {
                        effect.replayed(
                            self,
                            intent,
                            result["status"] == "denied",
                            &result["changes"][i],
                        )
                    })
                }) {
                    return Some(reason);
                }
                continue;
            }
            let same = match command {
                Some((command, identity)) => command.matches_replay(
                    identity,
                    previous,
                    task.commands.get(&index),
                    |left, right| self.same_project_file(left, right) == Some(true),
                ),
                None => self.same_action(name, previous, args, task.edits.get(&index)),
            };
            if same {
                return Some(reason);
            }
        }
        None
    }

    // For replay comparison only. Patch validation still requires relative
    // paths with no parent traversal, and commands keep their literal argv.
    fn replay_parts<'a>(&self, path: &'a str) -> Option<Vec<&'a str>> {
        if matches!(path.rsplit('/').next(), Some("" | "." | "..")) {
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
        let resolved = self.root.join(path).canonicalize().ok()?;
        let path = resolved.to_str()?;
        self.replay_parts(path)?;
        let metadata = resolved.symlink_metadata().ok()?;
        Some(commands::ResolvedOperand {
            path: path.to_owned(),
            file: (metadata.dev(), metadata.ino()),
        })
    }

    fn same_project_file(&self, left: &str, right: &str) -> Option<bool> {
        let left = self.replay_parts(left)?;
        let right = self.replay_parts(right)?;
        if left == right {
            return Some(true);
        }
        if self.patch_mode == PatchMode::V2 {
            return patch::same_planned_path(&self.root_fd, &left, &right);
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

    async fn commit_reviewed(
        &mut self,
        action: PreparedAction,
        plan: &ActionPlan,
        args: &Value,
        history: &[Value],
    ) -> Result<Value, String> {
        match action {
            PreparedAction::Command(command) if command.broker => {
                self.serve_broker(command, plan, args, history).await
            }
            #[cfg(target_os = "macos")]
            PreparedAction::Command(command) if command.proxy_conflict().is_none() => {
                self.serve_proxy(command, plan, args, history).await
            }
            _ => self.commit(action),
        }
    }

    async fn execute_reviewed(&mut self, name: &str, args: &Value, history: &[Value]) -> Value {
        let (action, plan) = match self.prepare(name, args) {
            Ok(prepared) => prepared,
            Err(error) => return error.result(name, &self.cancel),
        };
        if !self.needs_approval(&action) {
            let result = self.commit_reviewed(action, &plan, args, history).await;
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
            self.commit_reviewed(action, &plan, args, history).await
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
                "{name} denied before execution. {reason}. Do not reproduce this outcome through another tool or workaround. Continue independent work unless told to stop. If unsure, stop this operation and ask the user."
            ));
        }
        // Preparation can reject a credential-bearing relay before parsing it.
        // Only retain validated destinations in the ledger and agent report.
        if name == "run_command" {
            if let Some(relay) = args.get_mut("tcp_relay") {
                #[cfg(target_os = "macos")]
                let valid = relay
                    .as_str()
                    .is_some_and(|s| commands::proxy::Destination::parse(s, None).is_ok());
                #[cfg(not(target_os = "macos"))]
                let valid = false;
                if !valid {
                    *relay = json!("[REDACTED]");
                }
            }
            self.redact_command_output(&mut result);
        } else if name == "web_search" && result["provider"].is_null() {
            result["provider"] = json!(self.search_engine(&args).name());
            if self.sensitive_query(&args) {
                args["query"] = json!("[REDACTED]");
            }
        }
        if name == "apply_patch" && self.patch_mode == PatchMode::V2 {
            patch::complete_report(&args, &mut result);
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
        if self.needs_approval(&action) {
            let digest = hash(
                self.action_evidence(name, args, &plan)
                    .to_string()
                    .as_bytes(),
            );
            let fallback =
                (self.approval_mode == ApprovalMode::Auto).then_some("Reviewer unavailable");
            let cancel = self.cancel.clone();
            let allowed = self.confirm(&plan, &digest, fallback, action.fetch(), &cancel);
            if cancel.is_canceled() {
                return Ok(plan.stopped("canceled"));
            }
            if !allowed {
                return Ok(plan.stopped("denied"));
            }
        }
        match action {
            #[cfg(target_os = "macos")]
            PreparedAction::Command(command) if command.proxy_conflict().is_none() => {
                self.serve_proxy_sync(command, &plan, args)
            }
            PreparedAction::Command(command) if command.broker => {
                self.serve_broker_sync(command, &plan, args)
            }
            _ => self.commit(action),
        }
    }
}
