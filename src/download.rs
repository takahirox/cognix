//! Host-owned, create-only file sink for the reviewed workspace GET.
use super::{
    ActionPlan, PrepareError, PreparedAction, PreparedCommand, Runtime, SandboxMode, StagedFile,
    commands, cstring, err, openat, patch,
};
use crate::{
    Cancellation,
    network::{Fetch, MAX_BROKER_HEADERS, response_head},
};
use serde::{Deserialize, Serialize, de::Error};
use serde_json::{Value, json};
use std::{
    ffi::CString,
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
    process::Child,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    max_size_gb: Option<u64>,
    min_free_disk_gb: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(try_from = "toml::Table")]
pub struct DownloadLimits {
    max_size_bytes: Option<u64>,
    min_free_disk_bytes: u64,
}

const GB: u64 = 1_000_000_000;

impl Default for DownloadLimits {
    fn default() -> Self {
        Self {
            max_size_bytes: None,
            min_free_disk_bytes: 10 * GB,
        }
    }
}

impl TryFrom<toml::Table> for DownloadLimits {
    type Error = toml::de::Error;

    fn try_from(table: toml::Table) -> Result<Self, Self::Error> {
        // Require named settings. A derived struct alone also accepts positional arrays.
        let settings: Settings = table.try_into()?;
        let bytes = |gb: u64| {
            gb.checked_mul(GB)
                .ok_or_else(|| Self::Error::custom("download limit overflows bytes"))
        };
        Ok(Self {
            max_size_bytes: settings
                .max_size_gb
                .filter(|n| *n != 0)
                .map(bytes)
                .transpose()?,
            min_free_disk_bytes: bytes(settings.min_free_disk_gb.unwrap_or(10))?,
        })
    }
}

pub(super) fn available_bytes(file: &File) -> Result<u64, String> {
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the destination descriptor is live and stat is writable.
    if unsafe { libc::fstatvfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(format!(
            "Cannot determine destination free space: {}",
            io::Error::last_os_error()
        ));
    }
    let stat = unsafe { stat.assume_init() };
    // Use blocks available to this user, excluding privileged reserves.
    #[allow(clippy::unnecessary_cast)]
    (stat.f_bavail as u64)
        .checked_mul(stat.f_frsize as u64)
        .filter(|_| stat.f_frsize != 0)
        .ok_or_else(|| "Invalid destination free space reading".into())
}

impl DownloadLimits {
    fn check(&self, size: u64, required: u64, free: u64) -> Result<(), String> {
        if self.max_size_bytes.is_some_and(|max| size > max) {
            return Err("Download exceeds max_size_gb".into());
        }
        if free
            .checked_sub(required)
            .is_none_or(|left| left < self.min_free_disk_bytes)
        {
            return Err("Insufficient destination space to preserve min_free_disk_gb".into());
        }
        Ok(())
    }
}

pub(super) struct Destination {
    path: String,
    parent: File,
    name: CString,
}

impl Runtime {
    pub(super) fn prepare_download(
        &self,
        command: PreparedCommand,
    ) -> Result<(PreparedAction, ActionPlan), PrepareError> {
        if self.sandbox_mode != SandboxMode::WorkspaceWrite {
            return Err(PrepareError::Refused(
                "File downloads require workspace-write".into(),
            ));
        }
        let path = command.download_path().unwrap();
        let parts = Self::parts(path)?;
        if path == "-" || parts.join("/") != path || path.chars().any(char::is_control) {
            return Err(PrepareError::Refused(
                "Use an exact project-relative file path".into(),
            ));
        }
        let (name, dirs) = parts.split_last().unwrap();
        let mut parent = self.root_fd.try_clone().map_err(err)?;
        for dir in dirs {
            // Refuse filesystem aliases, including alternate spellings of .git.
            if !patch::exact_directory_name(&parent, dir) {
                return Err(PrepareError::Refused(
                    "Use an existing directory with exact spelling".into(),
                ));
            }
            parent = openat(&parent, dir, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        }
        self.parent_unchanged(dirs, &parent)?;
        let name = cstring(name)?;
        Self::destination_absent(&parent, &name)?;
        if self.local_refusals().any(|event| {
            event["tool"] == "apply_patch"
                && event["result"]["path"]
                    .as_str()
                    .is_some_and(|denied| self.same_project_file(path, denied) != Some(false))
        }) {
            return Err(PrepareError::Refused(
                "Download destination was denied for writes".into(),
            ));
        }
        let mut plan = command.plan();
        let max = self
            .download
            .max_size_bytes
            .map_or_else(|| "unlimited".into(), |n| format!("{n} bytes"));
        plan.preview.push_str(&format!(
            "\nCreate {path:?} in the project without overwriting. Maximum size = {max}. Keep {} bytes free.",
            self.download.min_free_disk_bytes));
        plan.path = Some(path.into());
        plan.evidence["download"] = json!({"create":path,"limits":self.download});
        plan.evidence["effective_argv"] = json!(command.fetch.as_ref().unwrap().download_args());
        let destination = Destination {
            path: path.into(),
            parent,
            name,
        };
        Ok((PreparedAction::Download(command, destination), plan))
    }

    pub(super) fn commit_download(
        &mut self,
        command: PreparedCommand,
        destination: Destination,
        mut capacity: impl FnMut(&File) -> Result<u64, String>,
    ) -> Value {
        let Destination { path, parent, name } = destination;
        let fetch = command.fetch.as_ref().unwrap();
        let mut result = json!({"path":path,"source_url":fetch.url(),"untrusted":true,
            "download_limits":self.download,"executed":false,"bytes":0});
        let mut transfer = Transfer {
            cancel: &self.cancel,
            deadline: Instant::now().checked_add(self.timeout),
            limits: self.download,
            bytes: 0,
            total: None,
            progress: self.download_progress,
        };
        // Keep the staging guard across every early return so cleanup can
        // report its own failure alongside the transfer outcome.
        let mut staging = None;
        let run = (|| -> Result<(), String> {
            let parts = Self::parts(&path)?;
            let dirs = &parts[..parts.len() - 1];
            self.parent_unchanged(dirs, &parent)?;
            Self::destination_absent(&parent, &name)?;
            transfer.check_active()?;
            let initial = capacity(&parent)?;
            self.download.check(0, 0, initial)?;
            let (_, staged) = staging.insert(
                StagedFile::create(&parent, "download")
                    .map_err(|e| format!("Cannot create download staging file: {e}"))?,
            );
            // The proposed name must not alias even our own staging entry.
            Self::destination_absent(&parent, &name)?;
            transfer.check_active()?;
            let (mut child, _scratch) = commands::start_download(&command)?;
            result["executed"] = json!(true);
            result["pid"] = json!(child.id());
            let copy = transfer.stream(
                &mut child,
                fetch,
                &mut result,
                &mut staged.file,
                &mut capacity,
                self.output_limit,
            );
            if copy.is_err() {
                let _ = child.kill();
            }
            let exit = child
                .wait()
                .map_err(|e| format!("Cannot reap download client: {e}"))?;
            result["exit_code"] = json!(exit.code());
            let received_headers = copy?;
            let failure = match exit.code() {
                Some(0) => None,
                Some(code) => Some(curl_failure(code)),
                None => Some("Download client terminated by signal"),
            };
            if let Some(expected) = transfer.total.filter(|&len| len != transfer.bytes) {
                return Err(format!(
                    "{}. Content-Length mismatch: received {} of {expected} bytes",
                    failure.unwrap_or("Incomplete download"),
                    transfer.bytes
                ));
            }
            if let Some(reason) = failure {
                return Err(format!("{reason} ({exit})"));
            }
            if !received_headers {
                return Err("Upstream response ended before complete HTTP headers".into());
            }
            transfer.check_active()?;
            staged
                .file
                .sync_all()
                .map_err(|e| format!("Download sync failed: {e}"))?;
            self.download
                .check(transfer.bytes, 0, capacity(&staged.file)?)?;
            self.parent_unchanged(dirs, &parent)?;
            let info = staged.file.metadata().map_err(err)?;
            if !staged.owns_name() || info.nlink() != 1 || info.len() != transfer.bytes {
                return Err("Download staging file changed during transfer".into());
            }
            transfer.check_active()?;
            staged
                .publish_new(&name)
                .map_err(|e| format!("Cannot publish download: {e}"))
        })();
        result["bytes"] = json!(transfer.bytes);
        result["total_bytes"] = json!(transfer.total);
        result["download_published"] = json!(run.is_ok());
        if let Err(error) = &run {
            result["status"] = json!(if self.cancel.is_canceled() {
                "canceled"
            } else if transfer.expired() {
                "limit_reached"
            } else if result["executed"] == false {
                "not_run"
            } else {
                "failed"
            });
            result["error"] = json!(error);
        } else {
            (self.download_progress)(transfer.bytes, transfer.total);
            result["status"] = json!("passed");
            self.record_file_change(&path);
        }
        let Some((staging, mut staged)) = staging else {
            return result;
        };
        if let Err(error) = staged.cleanup() {
            let recovery = Path::new(&path).with_file_name(staging);
            let recovery = recovery.to_str().unwrap();
            if staged.owns_name() {
                self.record_file_change(recovery);
            }
            result["recovery_path"] = json!(recovery);
            let outcome = match run {
                Err(reason) => reason,
                Ok(()) => {
                    result["status"] = json!("partial");
                    "Download published".into()
                }
            };
            let identity = staged.file.metadata().map_or_else(
                |_| String::new(),
                |info| format!(" (device {}, inode {})", info.dev(), info.ino()),
            );
            result["error"] = json!(format!(
                "{outcome}. Download staging cleanup failed ({error}). Inspect {recovery:?} and remove it only if it is the original staging file{identity}."
            ));
        }
        result
    }
}

// stderr carries untrusted headers. Report only curl's documented exit codes.
fn curl_failure(code: i32) -> &'static str {
    match code {
        6 => "Could not resolve the upstream hostname",
        7 => "Could not connect to the upstream host and port",
        8 => "Malformed upstream response",
        16 | 92 => "Upstream HTTP/2 protocol error",
        18 => "Incomplete download. The upstream response ended early",
        23 => "Download client could not write the response to the local pipe",
        28 => "Upstream request timed out",
        35 => "TLS handshake with the upstream server failed",
        52 => "Empty reply from the upstream server",
        55 => "Failed to send the upstream request",
        56 => "Failed to receive data from the upstream server",
        60 => "Could not verify the upstream TLS certificate",
        61 => "Unsupported upstream transfer encoding",
        77 => "Download client could not read the local CA certificates",
        _ => "Download client failed",
    }
}

struct Transfer<'a> {
    cancel: &'a Cancellation,
    deadline: Option<Instant>,
    limits: DownloadLimits,
    bytes: u64,
    total: Option<u64>,
    progress: fn(u64, Option<u64>),
}

const BLOCK: usize = 64 * 1024;

impl Transfer<'_> {
    fn expired(&self) -> bool {
        self.deadline.is_none_or(|end| Instant::now() >= end)
    }

    fn check_active(&self) -> Result<(), String> {
        if self.cancel.is_canceled() {
            return Err("Download canceled".into());
        }
        if self.expired() {
            return Err("Download exceeded the command deadline".into());
        }
        Ok(())
    }

    fn write_block(&mut self, file: &mut impl Write, mut block: &[u8]) -> Result<(), String> {
        while !block.is_empty() {
            self.check_active()?;
            match file.write(block) {
                Ok(0) => return Err("Download write failed: no bytes written".into()),
                Ok(n) => {
                    self.bytes += n as u64;
                    block = &block[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("Download write failed: {e}")),
            }
        }
        Ok(())
    }

    fn stream(
        &mut self,
        child: &mut Child,
        fetch: &Fetch,
        result: &mut Value,
        file: &mut File,
        capacity: &mut impl FnMut(&File) -> Result<u64, String>,
        output_limit: usize,
    ) -> Result<bool, String> {
        let mut headers = child.stderr.take().unwrap();
        let mut body = child.stdout.take().unwrap();
        // curl flushes --dump-header separately. Wait for its final head
        // before polling the body to avoid spinning on unaccepted data.
        let mut pipes = [headers.as_raw_fd(), -1].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let mut head = Vec::new();
        let mut buffer = [0; BLOCK];
        let mut ready = false;
        let mut report = Instant::now();
        let mut budget = 0;
        // Synchronous writes backpressure curl through its bounded stdout pipe.
        // Poll both pipes so even a stalled response or trailers are cancelable.
        while pipes.iter().any(|p| p.fd >= 0) {
            self.check_active()?;
            // SAFETY: both pipe owners remain live throughout this loop.
            if unsafe { libc::poll(pipes.as_mut_ptr(), 2, 25) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("Download pipe poll failed: {error}"));
            }
            if pipes[0].revents != 0 {
                let n = headers.read(&mut buffer).map_err(err)?;
                if n == 0 {
                    pipes[0].fd = -1;
                    // Even before a response, let curl exit with its transport error.
                    continue;
                }
                if head.len() + n > MAX_BROKER_HEADERS {
                    return Err("Download headers and trailers exceed 64 KiB".into());
                }
                head.extend_from_slice(&buffer[..n]);
                if !ready {
                    let Some(response) = response_head(&head) else {
                        continue;
                    };
                    result["http_status"] = json!(response.status);
                    if response.status != 200 {
                        if let Some(location) = fetch
                            .redirect(&response)
                            .filter(|s| s.url().len() <= output_limit)
                        {
                            result["redirect_location"] = json!(location.url());
                        }
                        return Err(format!(
                            "Upstream HTTP {}. Expected a complete HTTP 200 response",
                            response.status
                        ));
                    }
                    self.total = response.download_length()?;
                    (self.progress)(0, self.total);
                    budget = capacity(file)?;
                    let expected = self.total.unwrap_or(0);
                    self.limits.check(expected, expected, budget)?;
                    pipes[1].fd = body.as_raw_fd();
                    ready = true;
                }
            }
            if ready && pipes[1].revents != 0 {
                let n = body.read(&mut buffer).map_err(err)?;
                if n == 0 {
                    pipes[1].fd = -1;
                    continue;
                }
                let next = self
                    .bytes
                    .checked_add(n as u64)
                    .ok_or("Download byte count overflow")?;
                if self.total.is_some_and(|len| next > len) {
                    return Err("Download exceeds Content-Length".into());
                }
                // Also debit our own writes in case filesystem accounting lags.
                budget = budget.min(capacity(file)?);
                let required = self.total.unwrap_or(next) - self.bytes;
                self.limits.check(next, required, budget)?;
                self.write_block(file, &buffer[..n])?;
                budget -= n as u64;
                if report.elapsed() >= Duration::from_secs(1) {
                    (self.progress)(self.bytes, self.total);
                    report = Instant::now();
                }
            }
        }
        Ok(ready)
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "download_tests.rs"]
mod tests;
