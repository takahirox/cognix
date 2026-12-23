//! Sequential execution of one immutable, approved plan.
use super::*;
use crate::action::ActionPlan;
use crate::runtime::{PatchPublication, PatchSource, RenameMode, StagedFile, rename_entry};
use std::{io::Write, os::unix::fs::PermissionsExt, path::Path};

impl PatchError {
    pub(crate) fn report(&self) -> Value {
        let (status, reason) = match self.reason {
            Reason::StaleState => ("failed", "stale_state"),
            Reason::ReadRequired => ("failed", "read_required"),
            Reason::UnsupportedMetadata => ("failed", "unsupported_metadata"),
            Reason::Filesystem => ("failed", "io_error"),
            Reason::Limit => ("limit_reached", "limit_reached"),
            Reason::Canceled => ("canceled", "canceled"),
            Reason::Replay => ("not_run", "not_run"),
            _ => ("failed", "invalid_arguments"),
        };
        let mut result = json!({"status":status,"reason":reason,"executed":false,
            "error":self.to_string().chars().take(1000).collect::<String>()});
        if matches!(
            self.reason,
            Reason::Path | Reason::UnsupportedMetadata | Reason::Replay
        ) {
            result["policy_refusal"] = json!(true);
        }
        result
    }
}

// Even refused and unstarted calls retain their input order. Do not echo
// arbitrary malformed objects or claim proposed hashes were actually written.
pub(in crate::runtime) fn complete_report(args: &Value, result: &mut Value) {
    result["version"] = json!(2);
    if result.get("changes").is_some() {
        return;
    }
    if result["reason"].is_null() {
        result["reason"] = result["status"].clone();
    }
    let field = |v: &Value| v.as_str().filter(|s| s.len() <= 4096).map(str::to_owned);
    let changes: Vec<_> = args["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .take(8)
        .map(|c| {
            json!({"op":operation_name(&c["op"]),"path":field(&c["path"]),"to":field(&c["to"]),
            "status":"not_run","executed":false,"created_directories":[],"committed_substeps":[],
            "before_sha256":null,"after_sha256":null})
        })
        .collect();
    result["changes"] = json!(changes);
}

fn stale(path: &str) -> PatchError {
    error(
        Reason::StaleState,
        path,
        "Approved state changed. Inspect current files before proposing another patch",
    )
}

fn unsupported(path: &str) -> PatchError {
    error(
        Reason::UnsupportedMetadata,
        path,
        "Cannot safely preserve permissions, ownership, flags, ACL or extended attributes",
    )
}

// macOS can attach provenance automatically. Accept it only if the staged
// replacement has the exact same observed attributes, including value hashes.
fn supported(metadata: &MetadataObservation) -> bool {
    metadata.special_mode_bits == 0
        && matches!(metadata.flags, Observation::Observed(0))
        && matches!(&metadata.acl,Observation::Observed(acl) if acl.bytes == 0)
        && matches!(&metadata.xattrs,Observation::Observed(attrs) if attrs.iter().all(|a|a.name==b"com.apple.provenance"))
}

impl Runtime {
    // Keep the existing protection for published destinations and removed
    // sources, even if another writer undoes a move between calls. Use only
    // recorded substeps. Updates and replacements use normal source validation.
    fn check_committed_steps(&self, intent: &PatchIntent) -> Result<()> {
        let Some(task) = &self.task_history else {
            return Ok(());
        };
        for change in &intent.changes {
            let digest = match change {
                Change::Update { .. } | Change::Replace { .. } => continue,
                Change::Add { content, .. } => hash(content.as_bytes()),
                Change::Delete { sha256, .. } | Change::Move { sha256, .. } => sha256.clone(),
            };
            let records = self.events[task.start..]
                .iter()
                .filter(|event| event["tool"] == "apply_patch")
                .filter_map(|event| event["result"]["changes"].as_array())
                .flatten()
                .filter(|record| record["executed"] == true);
            for record in records {
                let committed = |step: &str| {
                    record["committed_substeps"]
                        .as_array()
                        .is_some_and(|steps| steps.iter().any(|s| s == step))
                };
                let same = |prior: &Value, path: &str| {
                    prior
                        .as_str()
                        .is_some_and(|p| self.same_project_file(p, path) == Some(true))
                };
                let destination = if record["op"] == "move" {
                    &record["to"]
                } else {
                    &record["path"]
                };
                let published = record["after_sha256"] == digest
                    && committed("destination_published")
                    && change.destination().is_some_and(|to| same(destination, to));
                let removed = change.digest().is_some()
                    && record["before_sha256"] == digest
                    && same(&record["path"], change.path())
                    && (committed("source_unlinked") || committed("source_displaced"));
                // A stopped move may have created only its parent directories.
                let started_move = matches!(change, Change::Move { path, to, .. }
                    if record["op"] == "move" && record["before_sha256"] == digest
                        && same(&record["path"], path) && same(&record["to"], to));
                if published || removed || started_move {
                    return Err(error(
                        Reason::Replay,
                        change.path(),
                        "Patch step already committed. Check the recorded result",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(in crate::runtime) fn plan_batch(&self, args: &Value) -> Result<(PatchPlan, ActionPlan)> {
        let intent = PatchIntent::parse(args.to_string().as_bytes())?;
        self.check_committed_steps(&intent)?;
        let plan = self.prepare_patch(&intent)?;
        // We must be able to pin, inspect and populate every new parent.
        if let Some(dir) = plan
            .new_directories
            .iter()
            .find(|d| d.mode & 0o700 != 0o700)
        {
            return Err(io(&dir.path, "Umask prevents access to the new parent"));
        }
        // A shared parent can be requested by any add or move. Only a plan
        // that would create it again repeats the committed mkdir.
        if let Some(task) = &self.task_history {
            for dir in &plan.new_directories {
                if task
                    .committed_directories
                    .iter()
                    .any(|prior| self.same_project_file(prior, &dir.path) == Some(true))
                {
                    return Err(error(
                        Reason::Replay,
                        &dir.path,
                        "This directory was already created in this task. Check the recorded result",
                    ));
                }
            }
        }
        for op in &plan.operations {
            if let Some(source) = &op.before {
                // On macOS the new file inherits its parent directory's group.
                let mut dir = split(op.to.as_ref().unwrap_or(&op.path)).0;
                while !dir.is_empty() && !plan.parents.contains_key(dir) {
                    dir = split(dir).0;
                }
                let parent = plan.parents.get(dir).unwrap_or(&plan.root);
                if !supported(&source.metadata)
                    || (op.after.is_some()
                        && (source.state.uid != unsafe { libc::geteuid() }
                            || source.state.gid != parent.gid))
                {
                    return Err(unsupported(&op.path));
                }
            }
        }
        let mut preview = plan.preview(&self.omission_notice);
        if self.full_patch_plan {
            preview.push_str("\nComplete escaped plan\n");
            preview.push_str(&plan.complete_escaped());
        }
        let action = ActionPlan {
            kind: "patch",
            path: None,
            preview,
            evidence: json!({"plan_sha256":plan.digest(),"plan":plan.inspect()}),
        };
        Ok((plan, action))
    }

    pub(in crate::runtime) fn commit_batch(&mut self, plan: &PatchPlan) -> Value {
        if let Err(error) = self.check_omission_notice(plan) {
            return error.report();
        }
        if !plan.new_directories.is_empty() || plan.operations.iter().any(|op| op.op == "add") {
            let umask = match process_umask() {
                Ok(mask) => mask,
                Err(e) => return e.report(),
            };
            if plan
                .new_directories
                .iter()
                .any(|dir| dir.mode != 0o777 & !umask)
                || plan
                    .operations
                    .iter()
                    .any(|op| op.op == "add" && op.mode != Some(0o666 & !umask))
            {
                return stale("umask").report();
            }
        }
        let mut directories = plan.parents.clone();
        directories.insert(String::new(), plan.root.clone());
        let mut batch = Batch {
            runtime: self,
            plan,
            directories,
            created: 0,
        };
        let mut changes:Vec<_> = plan.operations.iter().map(|op|json!({
            "op":op.op,"path":op.path,"to":op.to,"before_sha256":op.before.as_ref().map(|s|&s.sha256),
            "before_bytes":op.before_bytes,"after_sha256":null,"status":"not_run",
            "executed":false,"committed_substeps":[],"created_directories":[]
        })).collect();
        for (i, change) in changes.iter_mut().enumerate() {
            match batch.apply(i, change) {
                Ok(()) => change["status"] = json!("ok"),
                Err(e) => {
                    if change["op"] == "move"
                        && change["after_sha256"].is_string()
                        && !change["committed_substeps"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|v| v == "source_unlinked")
                    {
                        let source = &plan.operations[i].path;
                        batch.runtime.patch_reads.remove(source);
                        change["move_incomplete"] = json!(true);
                    }
                    let mut report = e.report();
                    change["status"] = if change["executed"] == true {
                        json!("partial")
                    } else {
                        report["status"].clone()
                    };
                    change["reason"] = report["reason"].clone();
                    change["error"] = report["error"].clone();
                    if i > 0 || change["executed"] == true {
                        report["status"] = json!("partial");
                        report["executed"] = json!(true);
                    }
                    report["changes"] = json!(changes);
                    report["plan_sha256"] = json!(plan.digest());
                    return report;
                }
            }
        }
        json!({"status":"ok","executed":true,"changes":changes,"plan_sha256":plan.digest()})
    }
}

struct Batch<'a> {
    runtime: &'a mut Runtime,
    plan: &'a PatchPlan,
    // Initial fingerprints plus only changes made through our own descriptors.
    directories: BTreeMap<String, Fingerprint>,
    created: usize,
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn committed(change: &mut Value, step: &str) {
    change["executed"] = json!(true);
    change["committed_substeps"]
        .as_array_mut()
        .unwrap()
        .push(json!(step));
}

// Apply the approved mode only to the pinned staging inode. chmod can
// change ctime, but must leave the rest of the observed state intact.
fn finalize_mode(
    file: &File,
    path: &str,
    mut expected: Fingerprint,
    mode: u32,
) -> Result<Metadata> {
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(|e| io(path, e))?;
    let info = file.metadata().map_err(|e| io(path, e))?;
    let actual = Fingerprint::new(&info);
    expected.mode = (expected.mode & !0o777) | mode;
    expected.changed = actual.changed;
    if actual != expected {
        return Err(stale(path));
    }
    Ok(info)
}

impl Batch<'_> {
    fn check_cancel(&self) -> Result<()> {
        if self.runtime.task_cancel().is_canceled() {
            return Err(error(Reason::Canceled, "patch", "Canceled"));
        }
        Ok(())
    }

    // Inspect the entire remaining batch, including any parents that are still
    // expected to be absent. A move destination already published is checked
    // separately against the staged file before the source unlink.
    fn revalidate(&self, i: usize, published: bool) -> Result<()> {
        self.check_cancel()?;
        let root = &self.directories[""];
        let mut check = Inspection {
            runtime: self.runtime,
            root: root.clone(),
            parents: BTreeMap::new(),
            missing: vec![],
            names: BTreeMap::new(),
            sources: HashSet::new(),
            targets: HashSet::new(),
        };
        check.root_unchanged().map_err(|_| stale("root"))?;
        for (index, op) in self.plan.operations.iter().enumerate().skip(i) {
            if let Some(source) = &op.before {
                let current = check
                    .source(&op.path, &source.sha256, index)
                    .map_err(|_| stale(&op.path))?;
                if current != *source {
                    return Err(stale(&op.path));
                }
            }
            if op.destination_absent && !(published && index == i) {
                let target = op.to.as_ref().unwrap_or(&op.path);
                check
                    .destination(target, index)
                    .map_err(|_| stale(target))?;
            }
        }
        if check
            .missing
            .iter()
            .map(|(path, _)| path)
            .ne(self.plan.new_directories[self.created..]
                .iter()
                .map(|d| &d.path))
            || check
                .parents
                .iter()
                .any(|(path, state)| self.directories.get(path) != Some(state))
        {
            return Err(stale("parents"));
        }
        for (path, state) in &self.directories {
            if path.is_empty() {
                continue;
            }
            let dir = self
                .runtime
                .directory(&path.split('/').collect::<Vec<_>>())
                .map_err(|_| stale(path))?;
            if Fingerprint::new(&dir.metadata().map_err(|_| stale(path))?) != *state {
                return Err(stale(path));
            }
        }
        check.root_unchanged().map_err(|_| stale("root"))?;
        self.check_cancel()
    }

    fn parent(&self, path: &str) -> Result<File> {
        let (dir, _) = split(path);
        let parts: Vec<_> = dir.split_terminator('/').collect();
        let fd = self.runtime.directory(&parts).map_err(|_| stale(path))?;
        let current = Fingerprint::new(&fd.metadata().map_err(|_| stale(path))?);
        if self.directories.get(dir) != Some(&current) {
            return Err(stale(path));
        }
        creation_feasible(&fd, path)?;
        Ok(fd)
    }

    // Creation, link, exchange and cleanup can change directory timestamps,
    // size and link count. Never refresh from a newly resolved path.
    fn changed_parent(&mut self, path: &str, fd: &File) -> Result<()> {
        let state = self.directories.get_mut(split(path).0).unwrap();
        let current = Fingerprint::new(&fd.metadata().map_err(|e| io(path, e))?);
        if current.identity != state.identity
            || current.mode != state.mode
            || current.uid != state.uid
            || current.gid != state.gid
        {
            return Err(stale(path));
        }
        *state = current;
        Ok(())
    }

    fn apply(&mut self, i: usize, change: &mut Value) -> Result<()> {
        let op = &self.plan.operations[i];
        while let Some(dir) = self
            .plan
            .new_directories
            .get(self.created)
            .filter(|d| d.first_change == i)
        {
            self.create_directory(i, dir, change)?;
        }
        let published = if op.after.is_some() {
            Some(self.publish(i, change)?)
        } else {
            None
        };
        if op.after.is_none() || op.to.is_some() {
            self.before("before_unlink")?;
            self.revalidate(i, published.is_some())?;
            self.remove_source(op, published.as_ref(), change)?;
        }
        Ok(())
    }

    fn create_directory(&mut self, i: usize, dir: &NewDirectory, change: &mut Value) -> Result<()> {
        let path = &dir.path;
        self.before("before_mkdir")?;
        self.revalidate(i, false)?;
        let parent = self.parent(path)?;
        let target = CString::new(split(path).1).unwrap();
        // mkdirat returns no descriptor. Use an unpredictable sibling so the
        // approved name is never used to establish ownership.
        let mut nonce = [0; 16];
        File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut nonce))
            .map_err(|e| io(path, e))?;
        let staging = format!(".cognix-dir-{:032x}", u128::from_ne_bytes(nonce));
        let name = CString::new(staging.as_str()).unwrap();
        self.check_cancel()?;
        // SAFETY: a single generated component under the pinned parent.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            return Err(io(path, std::io::Error::last_os_error()));
        }
        let (fd, staged) = openat(&parent, &staging, libc::O_RDONLY | libc::O_DIRECTORY, 0)
            .map_err(|e| io(path, e))
            .and_then(|fd| {
                let info = fd.metadata().map_err(|e| io(path, e))?;
                Ok((fd, Fingerprint::new(&info)))
            })
            .inspect_err(|_| {
                // Without a pin we cannot safely remove the staging entry.
                committed(change, "staging_retained");
                self.recovery(change, path, &parent, &staging, false);
            })?;
        let owns = |name| {
            component_identity(&parent, name, path)
                .is_ok_and(|id| id.as_ref() == Some(&staged.identity))
        };
        let publication = (|| {
            if staged.mode & 0o077 != 0 || staged.uid != unsafe { libc::geteuid() } {
                return Err(unsupported(path));
            }
            creation_feasible(&fd, path)?;
            self.changed_parent(path, &parent)?;
            self.before("before_mkdir_publish")?;
            self.revalidate(i, false)?;
            if !directory_names(&fd, path)?.is_empty()
                || Fingerprint::new(&fd.metadata().map_err(|e| io(path, e))?) != staged
                || !owns(&staging)
            {
                return Err(stale(path));
            }
            let info = finalize_mode(&fd, path, staged.clone(), dir.mode)?;
            if !directory_names(&fd, path)?.is_empty() || !owns(&staging) {
                return Err(stale(path));
            }
            self.check_cancel()?;
            rename_entry(&parent, &name, &target, RenameMode::Exclusive).map_err(|e| {
                match e.kind() {
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound => stale(path),
                    _ => io(path, e),
                }
            })?;
            Ok(Fingerprint::new(&info))
        })();
        let staged = publication.inspect_err(|_| {
            // Only remove an empty, still-owned staging directory.
            let anchored = self.runtime.patch_parent_unchanged(path, &parent);
            let owned = owns(&staging);
            if !anchored || !owned
                // SAFETY: the name is relative to the pinned parent descriptor.
                || unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0
            {
                if owned {
                    committed(change, "staging_retained");
                }
                self.recovery(change, path, &parent, &staging, false);
            }
        })?;
        committed(change, "mkdir");
        change["created_directory_modes"][path] = json!(staged.mode & 0o777);
        if let Some(task) = &mut self.runtime.task_history {
            task.committed_directories.push(path.clone());
        }
        change["created_directories"]
            .as_array_mut()
            .unwrap()
            .push(json!(path));
        self.before("after_mkdir")?;
        let state = Fingerprint::new(&fd.metadata().map_err(|e| io(path, e))?);
        if !state.clone().matches_after_rename(&staged) || !owns(split(path).1) {
            return Err(stale(path));
        }
        self.directories.insert(path.clone(), state);
        self.created += 1;
        self.changed_parent(path, &parent)
    }

    fn verify_destination(&self, op: &Operation, state: &Fingerprint) -> Result<()> {
        let target = op.to.as_deref().unwrap();
        let parent = self.parent(target)?;
        let file = Runtime::read(&parent, split(target).1).map_err(|_| stale(target))?;
        if Fingerprint::new(&file.info) != *state
            || file.bytes != op.after.as_ref().unwrap().as_bytes()
            || inspect_metadata(&file.file, &file.info) != op.before.as_ref().unwrap().metadata
        {
            return Err(stale(target));
        }
        if !self.runtime.patch_parent_unchanged(target, &parent) {
            return Err(stale(target));
        }
        Ok(())
    }

    fn remove_source(
        &mut self,
        op: &Operation,
        published: Option<&Fingerprint>,
        change: &mut Value,
    ) -> Result<()> {
        if let Some(state) = published {
            self.verify_destination(op, state)?;
        }
        let path = &op.path;
        let parent = self.parent(path)?;
        let name = CString::new(split(path).1).unwrap();
        let staging = StagedFile::staging_name("remove");
        let before = self.source(&parent, op)?;
        // Pin the approved inode. Never give cleanup ownership of the entry
        // moved by the syscall until its identity, bytes and metadata match.
        let mut displaced = StagedFile {
            parent: &parent,
            name: CString::new(staging.as_str()).unwrap(),
            file: before.file,
            preserve: true,
        };
        self.before("before_displace")?;
        // Reject an observed save before moving anything. The entry can still
        // change between this check and the rename, so verify it again below.
        let at_displacement = self.source(&parent, op)?;
        self.before("after_displace_check")?;
        if !self.runtime.patch_parent_unchanged(path, &parent) {
            return Err(stale(path));
        }
        rename_entry(&parent, &name, &displaced.name, RenameMode::Exclusive).map_err(
            |e| match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::AlreadyExists => stale(path),
                _ => io(path, e),
            },
        )?;
        let verified = self.before("after_displace").and_then(|_| {
            let source = op.before.as_ref().unwrap();
            let current = Runtime::read(&parent, &staging).map_err(|_| stale(path))?;
            if !Fingerprint::new(&current.info).matches_after_rename(&source.state)
                || current.bytes != before.bytes
                || inspect_metadata(&current.file, &current.info) != source.metadata
            {
                return Err(stale(path));
            }
            if let Some(state) = published {
                // Displacement changes the directory fingerprint for moves
                // within one parent. Verify the published copy again while
                // the original can still be restored without overwriting.
                self.changed_parent(path, &parent)?;
                self.verify_destination(op, state)?;
            }
            self.check_cancel()
        });
        if let Err(error) = verified {
            // Only return the entry we displaced to a still-vacant source.
            if !at_displacement.matches_renamed_entry(&parent, &staging)
                || !self.runtime.patch_parent_unchanged(path, &parent)
                || rename_entry(&parent, &displaced.name, &name, RenameMode::Exclusive).is_err()
            {
                self.runtime.record_file_change(path);
                committed(change, "source_displaced");
                self.recovery(change, path, &parent, &staging, true);
            }
            return Err(error);
        }
        self.runtime.record_file_change(path);
        displaced.preserve = false;
        if let Err(e) = self.cleanup(path, &mut displaced, &before.bytes) {
            committed(change, "source_displaced");
            self.recovery(change, path, &parent, &staging, true);
            return Err(e);
        }
        committed(change, "source_unlinked");
        self.changed_parent(path, &parent)
    }

    fn cleanup(&self, path: &str, temp: &mut StagedFile<'_>, bytes: &[u8]) -> Result<()> {
        let parent = temp.parent;
        temp.cleanup_checked(Some(bytes), || {
            self.runtime.patch_parent_unchanged(path, parent)
        })
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ESTALE) => stale(path),
            _ => io(path, e),
        })
    }

    fn recovery(
        &mut self,
        change: &mut Value,
        path: &str,
        parent: &File,
        staging: &str,
        record_change: bool,
    ) {
        if !self.runtime.patch_parent_unchanged(path, parent) {
            // The approved path now points elsewhere. Only the basename is known.
            change["recovery_name"] = json!(staging);
            return;
        }
        let recovery = Path::new(path).with_file_name(staging);
        change["recovery_path"] = json!(recovery);
        if record_change {
            self.runtime.record_file_change(recovery.to_str().unwrap());
        }
    }

    fn source(&self, parent: &File, op: &Operation) -> Result<PatchSource> {
        let path = &op.path;
        let file = Runtime::read(parent, split(path).1).map_err(|_| stale(path))?;
        let source = op.before.as_ref().unwrap();
        if Fingerprint::new(&file.info) != source.state
            || file.bytes != source.content.as_bytes()
            || inspect_metadata(&file.file, &file.info) != source.metadata
        {
            return Err(stale(path));
        }
        Ok(file)
    }

    fn publish(&mut self, i: usize, change: &mut Value) -> Result<Fingerprint> {
        let op = &self.plan.operations[i];
        let path = op.to.as_ref().unwrap_or(&op.path);
        self.before("before_stage")?;
        self.revalidate(i, false)?;
        let parent = self.parent(path)?;
        self.check_cancel()?;
        let (name, mut temp) = StagedFile::create(&parent, "patch").map_err(|e| io(path, e))?;
        // Keep the guard outside the fallible publication steps so every
        // exit, including cancellation, can report a second cleanup failure.
        let outcome = self.publish_staged(i, &mut temp, &name, change);
        // A successful exchange leaves the verified original at the staging
        // name. Otherwise the guard still owns only our proposed bytes.
        let expected = if outcome.is_ok() && !op.destination_absent {
            &op.before.as_ref().unwrap().content
        } else {
            op.after.as_ref().unwrap()
        };
        if let Err(e) = self.cleanup(path, &mut temp, expected.as_bytes()) {
            let owned = temp.owns_name();
            if owned {
                committed(change, "staging_retained");
            }
            self.recovery(change, path, &parent, &name, owned);
            let mut error = outcome
                .err()
                .unwrap_or_else(|| error(e.reason, path, "Patch published"));
            error.detail.push_str(&format!(
                ". Staging cleanup failed ({}). Inspect the retained entry",
                e.detail
            ));
            return Err(error);
        }
        let (file, staged) = outcome?;
        self.changed_parent(path, &parent)?;
        let published = Fingerprint::new(&file.metadata().map_err(|e| io(path, e))?);
        if !published.clone().matches_after_rename(&staged) {
            return Err(stale(path));
        }
        Ok(published)
    }

    fn publish_staged(
        &mut self,
        i: usize,
        temp: &mut StagedFile<'_>,
        name: &str,
        change: &mut Value,
    ) -> Result<(File, Fingerprint)> {
        let op = &self.plan.operations[i];
        let content = op.after.as_ref().unwrap();
        let path = op.to.as_ref().unwrap_or(&op.path);
        let target = CString::new(split(path).1).unwrap();
        let parent = temp.parent;
        self.changed_parent(path, parent)?;
        temp.file
            .write_all(content.as_bytes())
            .map_err(|e| io(path, e))?;
        temp.file.sync_all().map_err(|e| io(path, e))?;
        let mut info = temp.file.metadata().map_err(|e| io(path, e))?;
        // A mask can remove owner read access needed to reopen the private
        // staging file. The approved mode still applies at publication.
        if info.mode() & 0o400 == 0 {
            info = finalize_mode(&temp.file, path, Fingerprint::new(&info), 0o600)?;
        }
        let staged = Fingerprint::new(&info);
        let metadata = inspect_metadata(&temp.file, &info);
        if !supported(&metadata)
            || op.before.as_ref().is_some_and(|s| {
                s.metadata != metadata || s.state.uid != info.uid() || s.state.gid != info.gid()
            })
        {
            return Err(unsupported(path));
        }
        self.before("before_publish")?;
        self.revalidate(i, false)?;
        let mut checked = Runtime::read(parent, name).map_err(|_| stale(path))?;
        if Fingerprint::new(&checked.info) != staged
            || checked.bytes != content.as_bytes()
            || inspect_metadata(&checked.file, &checked.info) != metadata
            || !temp.owns_name()
        {
            return Err(stale(path));
        }
        checked.info = finalize_mode(&temp.file, path, staged, op.mode.unwrap())?;
        let staged = Fingerprint::new(&checked.info);
        // macOS needs read access even for flistxattr on an open descriptor.
        // For an unreadable add the last attribute check must precede chmod.
        let can_reinspect = op.before.is_some() || staged.mode & 0o400 != 0;
        if (can_reinspect && inspect_metadata(&checked.file, &checked.info) != metadata)
            || !temp.owns_name()
        {
            return Err(stale(path));
        }
        let publication = if op.destination_absent {
            self.check_cancel()?;
            temp.publish_new(&target).map_err(|e| io(path, e))?;
            PatchPublication::Applied
        } else {
            let before = self.source(parent, op)?;
            self.check_cancel()?;
            self.runtime
                .publish_update(temp, path, &target, &before, &checked, |entry| {
                    inspect_metadata(&entry.file, &entry.info) == metadata
                })
                .map_err(|e| {
                    if e == crate::runtime::STALE_PATCH {
                        stale(path)
                    } else {
                        io(path, e)
                    }
                })?
        };
        if matches!(publication, PatchPublication::Canceled) {
            return Err(error(Reason::Canceled, "patch", "Canceled"));
        }
        self.runtime.record_file_change(path);
        if matches!(publication, PatchPublication::RecoveryRequired) {
            committed(change, "exchange_requires_recovery");
            self.recovery(change, path, parent, name, true);
            return Err(stale(path));
        }
        committed(
            change,
            if op.destination_absent {
                "destination_published"
            } else {
                "replaced"
            },
        );
        change["mode"] = json!(staged.mode & 0o777);
        change["after_sha256"] = json!(op.after_sha256);
        change["after_bytes"] = json!(op.after_bytes);
        Ok((checked.file, staged))
    }

    fn before(&mut self, _step: &str) -> Result<()> {
        #[cfg(test)]
        if let Some(h) = &mut self.runtime.hook {
            h(_step);
        }
        #[cfg(test)]
        if self.runtime.fail_patch_step == Some(_step) {
            return Err(io(_step, "Injected I/O failure"));
        }
        self.check_cancel()
    }
}
