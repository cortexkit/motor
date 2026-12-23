use super::*;

pub(super) fn javascript_entry_lock(
    state: &Path,
    path: &Path,
) -> io::Result<Option<platform::JavascriptCacheLock>> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let key = name.split('.').next().unwrap_or_default();
    if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let lock = platform::javascript_cache_lock(state, key)?;
    match lock.try_lock_exclusive() {
        Ok(()) => Ok(Some(lock)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

struct Candidate {
    path: PathBuf,
    workspace: Option<String>,
    last_used_ms: u64,
    cache_disk: bool,
    /// An unreferenced sibling snapshot, deleted by the snapshot deletion
    /// protocol rather than removed in place.
    snapshot: bool,
}

#[derive(Default)]
struct PressurePass {
    periodic: bool,
    evictions: u64,
    bytes_freed: u64,
}

impl PressurePass {
    fn record(&mut self, bytes: u64) {
        self.evictions += 1;
        self.bytes_freed = self.bytes_freed.saturating_add(bytes);
    }
}

/// Approximate allocated sizes for ranking, refreshed when a workspace becomes
/// idle. They are not evidence of how many bytes a deletion will actually free.
#[derive(Clone, Copy, Default)]
pub(super) struct BuildFolderSize {
    workspace_bytes: u64,
    pub(super) target_bytes: u64,
    incremental_bytes: u64,
    measured_ms: u64,
    // Workspace estimates can be partial even when target-only cleanup is safe.
    pub(super) complete: bool,
    target_complete: bool,
}

impl Candidate {
    fn incomplete_workspace_size(&self, sizes: &BTreeMap<PathBuf, BuildFolderSize>) -> bool {
        self.workspace.is_some() && sizes.get(&self.path).is_none_or(|size| !size.complete)
    }
}

const BUILD_FOLDER_RETRY_MS: u64 = 5 * 60 * 1000;
const BUILD_FOLDER_SWEEP_MS: u64 = 24 * 60 * 60 * 1000;

// Caches used in the last half hour are likely to be reused; deleting them costs a cold rebuild.
const SOFT_PRESSURE_MIN_AGE_MS: u64 = 30 * 60 * 1000;

/// Protects a Run request's workspace, its canonical aliases, its siblings and
/// its git-dependency mirrors from disk eviction while the request is being
/// admitted. Eviction skips these paths exactly as it skips a running job's.
/// Once the job is inserted into the job table, the job's own protection covers
/// them, and dropping the guard releases this one, including on error and
/// duplicate returns.
pub(super) struct AdmissionGuard {
    runner: Runner,
    token: Uuid,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.runner
            .core
            .inner
            .lock()
            .unwrap()
            .admitting
            .remove(&self.token);
    }
}

/// A connection keeps uploads and preparations protected until fetch/setup ends,
/// including when its job was cancelled during the upload.
pub(crate) struct TransferGuard {
    runner: Runner,
    id: Uuid,
}

impl Drop for TransferGuard {
    fn drop(&mut self) {
        let mut inner = self.runner.core.inner.lock().unwrap();
        inner.transfers.remove(&self.id);
        inner.preparing.remove(&self.id);
        if let Some(transfer) = inner.catalog.transferred.get_mut(&self.id) {
            transfer.finished_ms = self.runner.now();
            let catalog = self.runner.catalog_snapshot(&inner);
            drop(inner);
            if let Err(error) = catalog.and_then(|catalog| self.runner.write_catalog(catalog)) {
                tracing::error!(%error, "cannot persist completed transfer retention");
            }
        }
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl Config {
    pub(crate) fn boat_workspace_trash_roots(&self) -> Vec<PathBuf> {
        if !self.boat_profile {
            return Vec::new();
        }
        self.owned_workspace_roots
            .iter()
            .map(|root| root.join(format!(".motor-boat-trash-{}", self.instance)))
            .collect()
    }
}

/// Count allocated inode blocks physically, without following symlinks or
/// crossing mounts. Shared reflink extents are counted per inode, not reclaimed
/// bytes; only the free-space probe can establish that deletion met the floor.
fn allocated_bytes(path: &Path, device: u64) -> io::Result<u64> {
    let mut pending = vec![path.to_path_buf()];
    let mut inodes = BTreeSet::new();
    let mut bytes: u64 = 0;
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        let (dev, ino, allocated) = crate::filesystem::identity(&path)?;
        if dev != device {
            return Err(invalid("pressure cleanup cannot cross a mount"));
        }
        if inodes.insert((dev, ino)) {
            bytes = bytes.saturating_add(allocated);
        }
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(bytes)
}

fn remove_build_paths(
    config: &Config,
    paths: &[PathBuf],
    device: u64,
    mut remove_unmapped: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<u64> {
    let mut bytes: u64 = 0;
    for path in paths {
        let allocated = allocated_bytes(path, device)?;
        if let Some(root) =
            crate::caller_path::trash::mapped_root(config, crate::caller_path::host(path))
        {
            #[cfg(target_os = "linux")]
            if let Some(retired) =
                crate::caller_path::trash::detach(config, root, crate::caller_path::host(path))?
            {
                retired.remove(config.isolate_jobs, config.boat_profile)?;
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = root;
                return Err(invalid("caller roots require Linux"));
            }
        } else {
            remove_unmapped(path)?;
        }
        bytes = bytes.saturating_add(allocated);
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
pub(crate) fn remove_swept_build_paths(
    config: &Config,
    target: &Path,
    paths: &[PathBuf],
    device: u64,
) -> io::Result<u64> {
    if config.isolate_jobs {
        // Repair also needs to make the parents of the selected outputs
        // writable. Check the whole tree for mounts before recursive repair.
        allocated_bytes(target, device)?;
        crate::isolation::reclaim_runtime(target)?;
    }
    remove_build_paths(config, paths, device, Runner::remove_reclaimed_path)
}

fn measure_build_folder(path: &Path, measured_ms: u64) -> BuildFolderSize {
    let mut size = BuildFolderSize {
        measured_ms,
        ..BuildFolderSize::default()
    };
    let target = path.join("target");
    let mut warned = false;
    let mut complete = true;
    let mut target_complete = true;
    let mut warn = |path: &Path, error: io::Error| {
        complete = false;
        if path.starts_with(&target) || target.starts_with(path) {
            target_complete = false;
        }
        if !warned {
            tracing::debug!(path = %path.display(), %error,
                "runner size estimate skips unreadable subtrees; logging first error only");
            warned = true;
        }
    };
    let device = match crate::filesystem::device(path) {
        Ok(device) => device,
        Err(error) => {
            warn(path, error);
            return size;
        }
    };
    let incremental = crate::cargo_gc::incremental(&target).unwrap_or_else(|error| {
        warn(&target, error);
        Vec::new()
    });
    let mut pending = vec![path.to_path_buf()];
    let mut inodes = BTreeSet::new();
    while let Some(path) = pending.pop() {
        let result = (|| -> io::Result<()> {
            let metadata = fs::symlink_metadata(&path)?;
            let (dev, ino, bytes) = crate::filesystem::identity(&path)?;
            if dev != device {
                return Err(invalid("size estimate cannot cross a mount"));
            }
            let entries = metadata.is_dir().then(|| fs::read_dir(&path)).transpose()?;
            if inodes.insert((dev, ino, 0)) {
                size.workspace_bytes = size.workspace_bytes.saturating_add(bytes);
            }
            if path.starts_with(&target) && inodes.insert((dev, ino, 1)) {
                size.target_bytes = size.target_bytes.saturating_add(bytes);
            }
            if incremental.iter().any(|root| path.starts_with(root)) && inodes.insert((dev, ino, 2))
            {
                size.incremental_bytes = size.incremental_bytes.saturating_add(bytes);
            }
            if let Some(entries) = entries {
                for entry in entries {
                    match entry {
                        Ok(entry) => pending.push(entry.path()),
                        Err(error) => warn(&path, error),
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            warn(&path, error);
        }
    }
    size.complete = complete;
    size.target_complete = target_complete;
    size
}

impl Runner {
    /// Partial reclamation uses the same admission fence and overlapping-tree
    /// exclusion as whole-workspace eviction. Queued jobs count as users too.
    fn claim_build_folder(&self, key: &str) -> io::Result<Option<(Candidate, WorkspaceDrop)>> {
        if !self.quarantine_cleanup_blockers().is_empty() {
            return Ok(None);
        }
        let mut inner = self.core.inner.lock().unwrap();
        let candidate = self.disk_candidates(&inner)?.into_iter().find(|candidate| {
            candidate.workspace.as_deref() == Some(key)
                && Self::has_build_folder(candidate)
                && inner
                    .eviction_retry_after
                    .get(&candidate.path)
                    .is_none_or(|retry| *retry <= self.now())
        });
        let claimed = candidate.map(|candidate| {
            inner.dropping.insert(key.to_owned());
            (
                candidate,
                WorkspaceDrop {
                    runner: self.clone(),
                    key: key.to_owned(),
                },
            )
        });
        drop(inner);
        if claimed.is_some() {
            self.long_work("build_folder_claim");
        }
        Ok(claimed)
    }

    fn build_folder_access(&self, candidate: &Candidate) -> io::Result<()> {
        self.validate_destinations(crate::caller_path::host(&candidate.path), None, &[])?;
        self.long_work("build_folder_repair");
        #[cfg(target_os = "linux")]
        if self.core.config.isolate_jobs && !self.core.config.boat_profile {
            crate::isolation::restore_runner_root_access(&candidate.path)?;
            let target = candidate.path.join("target");
            if fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_dir()) {
                crate::isolation::reclaim_runtime(&target)?;
            }
        }
        Ok(())
    }

    fn has_build_folder(candidate: &Candidate) -> bool {
        fs::symlink_metadata(candidate.path.join("target")).is_ok_and(|metadata| metadata.is_dir())
    }

    fn build_candidate(&self, key: &str) -> io::Result<Option<Candidate>> {
        Ok(self
            .disk_candidates(&self.core.inner.lock().unwrap())?
            .into_iter()
            .find(|candidate| candidate.workspace.as_deref() == Some(key)))
    }

    fn repair_build_folder(
        &self,
        candidate: &Candidate,
    ) -> io::Result<Option<(Candidate, WorkspaceDrop, BuildFolderSize)>> {
        let Some((claimed, claim)) =
            self.claim_build_folder(candidate.workspace.as_ref().unwrap())?
        else {
            return Ok(None);
        };
        if claimed.last_used_ms != candidate.last_used_ms {
            return Ok(None);
        }
        let Some(_tree) = crate::tree_access::try_lock(crate::caller_path::host(&claimed.path))
        else {
            return Ok(None);
        };
        // A job can narrow its target's mode or ACL mask and hide its outputs.
        // Only those unreadable workspaces pay for ownership repair before we
        // know what can be removed; readable targets keep the cheap scan path.
        self.build_folder_access(&claimed)?;
        let size = self.measure_build_candidate(&claimed);
        if !size.target_complete {
            return Err(invalid("build folder size remains incomplete after repair"));
        }
        Ok(Some((claimed, claim, size)))
    }

    /// All ordinary reclaimed paths, including selected Cargo outputs, end in
    /// this physical removal. Mapped roots and Boat use their retirement paths.
    fn remove_reclaimed_path(path: &Path) -> io::Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            return Err(invalid("cannot reclaim a symlink root"));
        }
        if metadata.is_dir() {
            fs::remove_dir_all(path)
        } else if metadata.is_file() {
            fs::remove_file(path)
        } else {
            Err(invalid("cannot reclaim a special inode"))
        }
    }

    fn remove_build_paths(
        &self,
        candidate: &Candidate,
        paths: &[PathBuf],
        device: u64,
    ) -> io::Result<()> {
        remove_build_paths(&self.core.config, paths, device, |path| {
            #[cfg(target_os = "linux")]
            {
                // Authorize removal by the workspace, not by the selected path.
                let selected = Candidate {
                    path: path.to_path_buf(),
                    workspace: candidate.workspace.clone(),
                    last_used_ms: candidate.last_used_ms,
                    cache_disk: false,
                    snapshot: false,
                };
                if self.boat_private_candidate(&selected) {
                    return self.remove_boat_candidate(&selected).map(|_| ());
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = candidate;
            Self::remove_reclaimed_path(path)
        })
        .map(|_| ())
    }

    fn trim_build_folder(
        &self,
        candidate: &Candidate,
        pass: u8,
        repair_incomplete: bool,
        report: Option<&mut PressurePass>,
    ) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        self.core.config.source_seals.check_host(&candidate.path)?;
        if !self.build_folder_retry_ready(candidate.workspace.as_ref().unwrap(), pass) {
            return Ok(false);
        }
        let target = candidate.path.join("target");
        if !Self::has_build_folder(candidate) {
            return Ok(true);
        }
        if pass == 1 && self.core.config.boat_profile {
            return Ok(true);
        }
        let mut size = self.build_candidate_size(candidate);
        let repaired = if !size.target_complete {
            if !repair_incomplete {
                return Ok(false);
            }
            let Some(repaired) = self.repair_build_folder(candidate)? else {
                return Ok(false);
            };
            size = repaired.2;
            Some(repaired)
        } else {
            None
        };
        let device = crate::filesystem::device(&candidate.path)?;
        let scan = || -> io::Result<Vec<Vec<PathBuf>>> {
            if pass == 1 {
                crate::cargo_gc::stale_units(
                    &target,
                    UNIX_EPOCH + Duration::from_millis(self.now()),
                    device,
                )
            } else {
                if pass == 0 && size.target_bytes <= self.core.config.build_folder_cap_bytes {
                    return Ok(Vec::new());
                }
                Ok(crate::cargo_gc::incremental(&target)?
                    .into_iter()
                    .map(|path| vec![path])
                    .collect())
            }
        };
        if scan()?.is_empty() {
            return Ok(true);
        }
        let already_repaired = repaired.is_some();
        let key = candidate.workspace.as_ref().unwrap();
        let (claimed, _claim) = if let Some((claimed, claim, _)) = repaired {
            (claimed, claim)
        } else {
            let Some((claimed, claim)) = self.claim_build_folder(key)? else {
                return Ok(false);
            };
            if claimed.last_used_ms != candidate.last_used_ms {
                return Ok(false);
            }
            (claimed, claim)
        };
        // A job may have used the folder while the read-only scan was running.
        // Its new outputs must not be deleted using the earlier selection.
        if claimed.last_used_ms != candidate.last_used_ms {
            return Ok(false);
        }
        let Some(_tree) = crate::tree_access::try_lock(crate::caller_path::host(&claimed.path))
        else {
            return Ok(false);
        };
        // Read-only scans must not hold up whole-workspace eviction. Take the
        // tree lock only after claiming deletion, and rescan under the fence in
        // case another cleanup changed the outputs since the first scan.
        let paths = scan()?;
        if paths.is_empty() {
            return Ok(true);
        }
        if !already_repaired {
            // Repair flips target ownership to the runner; the next job must
            // repair it back. Readable folders pay only when deleting outputs.
            self.build_folder_access(&claimed)?;
        }
        let before = allocated_bytes(&target, device)?;
        for unit in paths {
            self.remove_build_paths(&claimed, &unit, device)?;
        }
        let after = allocated_bytes(&target, device)?;
        self.measure_build_candidate(&claimed);
        let bytes_freed = before.saturating_sub(after);
        let periodic = report.as_ref().is_some_and(|report| report.periodic);
        if let Some(report) = report {
            if bytes_freed > 0 {
                report.record(bytes_freed);
            }
        }
        if !periodic {
            tracing::info!(path = %target.display(), bytes_before = before, bytes_after = after,
                bytes_freed, pass, "runner build folder reclaim");
        }
        Ok(true)
    }

    pub(super) fn guard_build_folder(&self, key: &str) {
        if self.core.config.vm_instance() || !self.build_folder_retry_ready(key, 0) {
            return;
        }
        let result = (|| -> io::Result<()> {
            let Some(candidate) = self.build_candidate(key)? else {
                return Ok(());
            };
            self.measure_build_candidate(&candidate);
            if !self.trim_build_folder(&candidate, 0, true, None)? {
                return Ok(());
            }
            self.core
                .inner
                .lock()
                .unwrap()
                .build_guard_pending
                .remove(key);
            Ok(())
        })();
        if let Err(error) = result {
            self.back_off_build_folder(key, 0);
            tracing::warn!(path = key, %error, "runner build folder size guard failed");
        }
    }

    fn build_folder_retry_ready(&self, key: &str, pass: u8) -> bool {
        self.core
            .inner
            .lock()
            .unwrap()
            .build_retry_after
            .get(key)
            .is_none_or(|retry| retry[usize::from(pass)] <= self.now())
    }

    fn back_off_build_folder(&self, key: &str, pass: u8) {
        let mut inner = self.core.inner.lock().unwrap();
        let retry = inner.build_retry_after.entry(key.to_owned()).or_default();
        // All passes touch the same target. A failed repair must also pause the
        // other passes, rather than letting them repeat it in the same upkeep.
        for (index, after) in retry.iter_mut().enumerate() {
            let delay = if pass == 1 && index == 1 {
                BUILD_FOLDER_SWEEP_MS
            } else {
                BUILD_FOLDER_RETRY_MS
            };
            *after = (*after).max(self.now().saturating_add(delay));
        }
    }

    pub(super) fn maintain_build_folders(&self) {
        if self.core.config.vm_instance() {
            return;
        }
        let pending: Vec<_> = self
            .core
            .inner
            .lock()
            .unwrap()
            .build_guard_pending
            .iter()
            .cloned()
            .collect();
        for key in pending {
            self.guard_build_folder(&key);
        }
        let keys = {
            let mut inner = self.core.inner.lock().unwrap();
            let now = self.now();
            let Inner {
                catalog,
                build_swept_ms,
                build_guard_pending,
                build_folder_sizes,
                build_retry_after,
                ..
            } = &mut *inner;
            build_swept_ms.retain(|key, _| catalog.workspaces.contains_key(key));
            build_guard_pending.retain(|key| catalog.workspaces.contains_key(key));
            build_folder_sizes.retain(|key, _| catalog.workspaces.contains_key(key));
            build_retry_after.retain(|key, retry| {
                catalog.workspaces.contains_key(key) && retry.iter().any(|after| *after > now)
            });
            self.disk_candidates(&inner)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|candidate| candidate.workspace)
                .filter(|key| {
                    inner
                        .build_swept_ms
                        .get(key)
                        .is_none_or(|last| now.saturating_sub(*last) >= BUILD_FOLDER_SWEEP_MS)
                        && inner
                            .build_retry_after
                            .get(key)
                            .is_none_or(|retry| retry[1] <= now)
                })
                .collect::<Vec<_>>()
        };
        for key in keys {
            let result =
                (|| -> io::Result<()> {
                    if !self.build_folder_retry_ready(&key, 1) {
                        return Ok(());
                    }
                    let Some(candidate) = self.build_candidate(&key)? else {
                        return Ok(());
                    };
                    let inner = self.core.inner.lock().unwrap();
                    if inner.build_swept_ms.get(&key).is_some_and(|last| {
                        self.now().saturating_sub(*last) < BUILD_FOLDER_SWEEP_MS
                    }) {
                        return Ok(());
                    }
                    drop(inner);
                    if self.trim_build_folder(&candidate, 1, true, None)? {
                        self.core
                            .inner
                            .lock()
                            .unwrap()
                            .build_swept_ms
                            .insert(key.clone(), self.now());
                    }
                    Ok(())
                })();
            if let Err(error) = result {
                self.back_off_build_folder(&key, 1);
                tracing::warn!(path = key, %error, "runner stale build unit sweep failed");
            }
        }
    }

    fn measure_build_candidate(&self, candidate: &Candidate) -> BuildFolderSize {
        self.long_work("build_folder_measure");
        let size = measure_build_folder(&candidate.path, self.now());
        if let Some(key) = &candidate.workspace {
            let mut inner = self.core.inner.lock().unwrap();
            if inner
                .catalog
                .workspaces
                .get(key)
                .is_some_and(|workspace| workspace.used_ms == candidate.last_used_ms)
                && inner
                    .build_folder_sizes
                    .get(key)
                    .is_none_or(|cached| cached.measured_ms <= size.measured_ms)
            {
                inner.build_folder_sizes.insert(key.clone(), size);
            }
        }
        size
    }

    fn build_candidate_size(&self, candidate: &Candidate) -> BuildFolderSize {
        let cached = candidate.workspace.as_ref().and_then(|key| {
            self.core
                .inner
                .lock()
                .unwrap()
                .build_folder_sizes
                .get(key)
                .copied()
        });
        cached.unwrap_or_else(|| self.measure_build_candidate(candidate))
    }

    fn reclaim_build_pass(
        &self,
        pass: u8,
        soft: u64,
        floor: u64,
        free: &mut u64,
        report: &mut PressurePass,
    ) -> io::Result<()> {
        let candidates = self.disk_candidates(&self.core.inner.lock().unwrap())?;
        let mut candidates: Vec<_> = candidates
            .into_iter()
            .filter(|candidate| candidate.workspace.is_some())
            .filter(Self::has_build_folder)
            .filter(|candidate| {
                self.build_folder_retry_ready(candidate.workspace.as_ref().unwrap(), pass)
            })
            .filter(|candidate| {
                *free < floor
                    || self.now().saturating_sub(candidate.last_used_ms) >= SOFT_PRESSURE_MIN_AGE_MS
            })
            .map(|candidate| {
                let size = if pass == 2 {
                    self.build_candidate_size(&candidate)
                } else {
                    BuildFolderSize::default()
                };
                (candidate, size)
            })
            .collect();
        if pass == 2 {
            candidates.sort_by(|(a, a_size), (b, b_size)| {
                b_size
                    .target_complete
                    .cmp(&a_size.target_complete)
                    .then_with(|| {
                        if a_size.target_complete && b_size.target_complete {
                            b_size.incremental_bytes.cmp(&a_size.incremental_bytes)
                        } else {
                            a.last_used_ms.cmp(&b.last_used_ms)
                        }
                    })
                    .then_with(|| a.path.cmp(&b.path))
            });
        }
        for (candidate, _) in candidates {
            if *free >= soft {
                break;
            }
            if *free >= floor
                && self.now().saturating_sub(candidate.last_used_ms) < SOFT_PRESSURE_MIN_AGE_MS
            {
                continue;
            }
            if let Err(error) = self.trim_build_folder(&candidate, pass, pass == 2, Some(report)) {
                self.back_off_build_folder(candidate.workspace.as_ref().unwrap(), pass);
                tracing::warn!(path = %candidate.path.display(), pass, %error, "runner build folder reclaim failed");
            }
            *free = (self.core.config.free_space_probe)(&self.core.trees.state)?;
        }
        Ok(())
    }

    // Only profiles with a disk reserve need this barrier. It is taken before
    // inner so waiting for allocation never prevents status or cancel reads.
    pub(super) fn reserve_restore_barrier(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        (self.core.config.disk_reserve_bytes != 0)
            .then(|| self.core.reserve_restore.lock().unwrap())
    }

    pub(super) fn protect_admission(&self, inner: &mut Inner, request: &Run) -> AdmissionGuard {
        let token = Uuid::now_v7();
        inner.admitting.insert(token, request.clone());
        AdmissionGuard {
            runner: self.clone(),
            token,
        }
    }

    pub(crate) fn transfer(&self, id: Uuid) -> TransferGuard {
        let _restore = self.reserve_restore_barrier();
        self.core.inner.lock().unwrap().transfers.insert(id);
        TransferGuard {
            runner: self.clone(),
            id,
        }
    }

    /// Reserve a prepare before acknowledging/uploading it, not just once its
    /// checkout begins. Otherwise pressure cleanup can remove its spool or tree.
    pub(crate) fn admit_prepare(&self, r: &Prepare) -> io::Result<Result<TransferGuard, Refusal>> {
        if let Err(error) = self.allow_prepare() {
            return Ok(Err(Refusal {
                job_id: None,
                transfer_id: Some(r.transfer_id),
                reason: RefusalReason::RequestRejected,
                retry_after_ms: None,
                disk_full: None,
                detail: Some(self.safe_refusal_detail(
                    format!("prepare_unsupported: {error}"),
                    std::iter::empty(),
                )),
            }));
        }
        if self.core.config.caller_roots.is_empty() {
            workspace::validate_request(
                crate::caller_path::request(r),
                &r.siblings,
                self.core.config.sibling_snapshot_mode(),
            )?;
        }
        let refusal = |reason: RefusalReason, disk_full, detail: String| Refusal {
            retry_after_ms: if reason == RefusalReason::RunnerDraining {
                Some(self.drain_retry_after_ms())
            } else {
                None
            },
            job_id: None,
            transfer_id: Some(r.transfer_id),
            reason,
            disk_full,
            detail: Some(self.safe_refusal_detail(detail, std::iter::empty::<String>())),
        };
        if let Some(detail) = nested_workspace_detail(
            &self.core.inner.lock().unwrap(),
            &self.core.config,
            crate::caller_path::request(r),
            &r.siblings,
        ) {
            return Ok(Err(refusal(
                RefusalReason::WorkspaceSetupFailed,
                None,
                detail,
            )));
        }
        if !self.core.config.caller_roots.is_empty() {
            if let Err(error) = crate::caller_path::authorize_request(
                &self.core.config,
                crate::caller_path::request(r),
                None,
                &r.siblings,
            ) {
                return Ok(Err(refusal(
                    RefusalReason::WorkspaceKeyRejected,
                    None,
                    error.to_string(),
                )));
            }
        }
        if let Err(error) =
            self.validate_request_writer_paths(crate::caller_path::request(r), None, &r.siblings)
        {
            return Ok(Err(refusal(
                RefusalReason::WorkspaceKeyRejected,
                None,
                error.to_string(),
            )));
        }
        if workspace::validate_dependencies(&r.git_dependencies).is_err() {
            return Ok(Err(refusal(
                RefusalReason::BundleRejected,
                None,
                "Git dependency bundles were rejected".into(),
            )));
        }
        if self.is_draining() {
            return Ok(Err(refusal(
                RefusalReason::RunnerDraining,
                None,
                "runner_draining".into(),
            )));
        }
        let _restore = self.reserve_restore_barrier();
        if let Some(full) = self.ensure_disk_space()? {
            return Ok(Err(refusal(
                RefusalReason::RunnerDiskFull,
                Some(full.clone()),
                full.diagnostic(),
            )));
        }
        let mut inner = self.core.inner.lock().unwrap();
        if let Some(detail) = nested_workspace_detail(
            &inner,
            &self.core.config,
            crate::caller_path::request(r),
            &r.siblings,
        ) {
            return Ok(Err(refusal(
                RefusalReason::WorkspaceSetupFailed,
                None,
                detail,
            )));
        }
        if inner.drain_deadline.is_some() {
            return Ok(Err(refusal(
                RefusalReason::RunnerDraining,
                None,
                "runner_draining".into(),
            )));
        }
        if self.deleting(
            &inner,
            crate::caller_path::request(r).host_workspace,
            &r.siblings,
        ) || self.dependencies_evicting(&inner, &r.git_dependencies)
            || inner.transfers.contains(&r.transfer_id)
        {
            return Ok(Err(refusal(
                RefusalReason::WorkspaceSetupFailed,
                None,
                "workspace, sibling, or transfer is already being prepared or removed".into(),
            )));
        }
        inner.preparing.insert(r.transfer_id, r.clone());
        inner.transfers.insert(r.transfer_id);
        Ok(Ok(TransferGuard {
            runner: self.clone(),
            id: r.transfer_id,
        }))
    }

    pub(crate) fn tenant_admin_status(&self) -> io::Result<serde_json::Value> {
        use super::exclusive_hold::VmHoldStatus;
        use serde_json::json;
        let mut status = serde_json::to_value(self.runner_status())?;
        let config = self.config();
        if config.vm_tenant_channels.is_none() {
            return Ok(status);
        }
        let vm_vcpus = super::tenant_admission::VM_VCPUS;
        let vm_memory_mib = config
            .vm_memory_mib()
            .ok_or_else(|| invalid("VM memory is not configured"))?;
        self.observe_hold();
        let now = self.now();
        let slots_total = config.max_weight / vm_vcpus;
        let (slots_free, draining, hold) = {
            let inner = self.core.inner.lock().unwrap();
            let draining = self.admission_closed(&inner);
            let hold = self.vm_hold_status(&inner, now);
            let held = match hold.as_ref() {
                Some(VmHoldStatus::Granted { .. }) => true,
                Some(VmHoldStatus::Waiting {
                    accept_until_ms, ..
                }) => *accept_until_ms <= now,
                None => false,
            };
            let unavailable = draining
                || self.qualification_required()
                || config.backend_degraded()
                || !self.core.quarantined.is_empty()
                || held;
            #[cfg(windows)]
            let unavailable = unavailable
                || config.windows_runtime.cleanup_in_progress()
                || crate::windows::guest_agent_refusal(
                    config.windows_runtime.guest_agent_readiness().as_ref(),
                )
                .is_some();
            let occupied = inner
                .jobs
                .values()
                .filter(|job| job.terminal.is_none())
                .count()
                + inner.admission_saves.len();
            #[cfg(unix)]
            let occupied = occupied
                + if config.macos_instance() {
                    // A VM can still own its slot after the engine job goes terminal.
                    config
                        .macos_runtime
                        .reserved_job_ids()
                        .filter(|id| {
                            !inner.jobs.get(id).is_some_and(|job| job.terminal.is_none())
                                && !inner.admission_saves.contains_key(id)
                        })
                        .count()
                } else {
                    0
                };
            let slots_free = if unavailable {
                0
            } else {
                slots_total.saturating_sub(u32::try_from(occupied).unwrap_or(u32::MAX))
            };
            (slots_free, draining, hold)
        };
        let mut warm = self.vm_warm_disks().unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot enumerate kept VM disks");
            Vec::new()
        });
        warm.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        status["slots_total"] = json!(slots_total);
        status["slots_free"] = json!(slots_free);
        status["vm_vcpus"] = json!(vm_vcpus);
        status["vm_memory_mib"] = json!(vm_memory_mib);
        status["draining"] = json!(draining);
        if let Some(hold) = hold {
            status["hold"] = json!(hold);
        }
        status["warm"] = json!(warm
            .into_iter()
            .take(64)
            .map(|(_, hash)| hash)
            .collect::<Vec<_>>());
        Ok(status)
    }

    fn vm_warm_disks(&self) -> io::Result<Vec<(u64, String)>> {
        #[cfg(unix)]
        if self.config().macos_instance() {
            return crate::macos::warm_disks(self.config());
        }
        self.config()
            .windows
            .as_ref()
            .map_or_else(|| Ok(Vec::new()), |vm| vm.caches().warm_disks())
    }

    pub fn runner_status(&self) -> RunnerStatusReply {
        let now = self.now();
        // Keep retained job history out of the state-lock path of each probe.
        let (status, permits_held, fill_permits, held_workspaces, oldest_wait_s, caller_work) = {
            let inner = self.core.inner.lock().unwrap();
            let usage = self.core.repository_usage.lock().unwrap();
            let active = &usage.active;
            let queue_depth = active.values().filter(|(_, pending, _)| *pending).count() as u32;
            let oldest_wait_s = active
                .values()
                .filter(|(_, pending, _)| *pending)
                .map(|(_, _, since)| now.saturating_sub(*since) / 1000)
                .max()
                .unwrap_or(0);
            let running = active
                .values()
                .filter(|(_, pending, _)| !pending)
                .map(|(job, _, _)| job.clone())
                .collect();
            let permits = active
                .iter()
                .filter(|(id, (_, pending, _))| !pending || inner.starting.contains(id))
                .map(|(_, (job, _, _))| job.weight)
                .sum();
            // Only a tenant VM reports its fill: its host subtracts these
            // permits from the capacity it advertises, so the broker places
            // new jobs elsewhere meanwhile.
            let fill_permits = self.core.config.tenant_vm.then(|| {
                inner
                    .writer
                    .and_then(|id| inner.jobs.get(&id))
                    .filter(|job| job.terminal.is_none())
                    .map_or(0, |job| job.weight)
            });
            // Catalog removal is shared by pressure eviction and idle expiry;
            // retained job history alone cannot establish cache membership.
            let mut held_workspaces: Vec<_> = if self.core.config.tenant_vm {
                inner
                    .catalog
                    .workspaces
                    .values()
                    .filter_map(|workspace| {
                        workspace.last_job_id.map(|job_id| HeldWorkspace {
                            job_id,
                            used_ms: workspace.used_ms,
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            held_workspaces
                .sort_by_key(|workspace| (std::cmp::Reverse(workspace.used_ms), workspace.job_id));
            (
                self.status_with_jobs(&inner, queue_depth, running),
                permits,
                fill_permits,
                held_workspaces,
                oldest_wait_s,
                Self::caller_work(&inner, &usage),
            )
        };
        let (repository_usage, underused_reservations) = {
            let mut usage = self.core.repository_usage.lock().unwrap();
            (
                usage.snapshot(now),
                usage.underused.values().cloned().collect(),
            )
        };
        let (load_1m, threads, mem_available_bytes) = health::host_sample(
            &fs::read_to_string("/proc/loadavg").unwrap_or_default(),
            &fs::read_to_string("/proc/cpuinfo").unwrap_or_default(),
            &fs::read_to_string("/proc/meminfo").unwrap_or_default(),
        );
        let free_bytes = match (self.core.config.free_space_probe)(&self.core.trees.state) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                tracing::warn!(%error, "runner free-space probe failed");
                None
            }
        };
        #[cfg(any(target_os = "linux", test))]
        let failed_job_units = {
            let result = self.core.backend.failed_job_units(&self.core.config);
            match result {
                Ok(count) => Some(count),
                Err(error) => {
                    tracing::warn!(%error, "runner failed-job-unit query failed");
                    None
                }
            }
        };
        #[cfg(not(any(target_os = "linux", test)))]
        let failed_job_units = None;
        let queue_depth = status.queue_depth;
        let running = status
            .running_jobs
            .iter()
            .map(|job| HealthRunningJob {
                job_id: job.job_id,
                weight: job.weight,
            })
            .collect();
        let health = {
            // VM backends do not participate in the Linux compile cache.
            let remote_cache =
                (!self.core.config.vm_instance()).then(|| self.remote_cache_health(now));
            let mut counters = self.core.health.lock().unwrap();
            RunnerHealth {
                admission_blocked: self.admission_blocked(),
                runner_version: env!("CARGO_PKG_VERSION").into(),
                since_ms: counters.since_ms,
                window_minutes: health::WINDOW_MINUTES,
                free_bytes,
                queue_depth,
                caller_work: Some(caller_work),
                guest_disk: {
                    #[cfg(target_os = "linux")]
                    {
                        super::guest_disk::report(&self.core.guest_disk)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        None
                    }
                },
                running,
                oldest_wait_s: Some(oldest_wait_s),
                failed_job_units,
                cleanup_blocked_by_quarantine: self
                    .core
                    .quarantine_cleanup
                    .lock()
                    .unwrap()
                    .blocked
                    .clone(),
                counts: counters.counts(now),
                underused_reservations,
                repository_usage,
                load_1m,
                threads,
                mem_available_bytes,
                permits_held: Some(permits_held),
                permits_cap: Some(self.core.config.max_weight),
                fill_permits,
                held_workspaces,
                queue_wait_1h: Some(counters.queue_wait(now)),
                windows_guest_agent: self.core.config.windows_runtime.guest_agent_readiness(),
                remote_cache,
            }
        };
        RunnerStatusReply {
            status,
            disk: Some(RunnerDiskStatus {
                free_bytes,
                floor_bytes: self.core.config.free_space_floor_bytes,
                last_eviction: self.core.inner.lock().unwrap().last_eviction.clone(),
            }),
            health: Some(Box::new(health)),
        }
    }

    fn disk_candidates(&self, inner: &Inner) -> io::Result<Vec<Candidate>> {
        if self.core.config.windows_instance() {
            return self.windows_disk_candidates(inner);
        }
        let mut dependency_roots = BTreeSet::new();
        let mut protected = vec![
            self.core.trees.state.clone(),
            self.core.config.build_slot_root.clone(),
        ];
        #[cfg(target_os = "linux")]
        protected.extend(self.core.config.source_seals.roots());
        // Source/sibling paths remain protected for task cleanup. A recorded head
        // owns its checkout in both roles, so only active ownership protects it.
        // Every claim is in host form: a mapped caller path names no host
        // file, and resolving it on the host could land in an unrelated tree.
        let host = |caller: &str| crate::caller_path::host_path(&self.core.config, caller);
        let mut passive: Vec<_> = crate::caller_path::keys(&inner.catalog.repositories)
            .chain(crate::caller_path::keys(&inner.catalog.sibling_commits))
            .map(|path| host(path.caller.text()))
            .collect();
        passive.extend(passive.clone().iter().filter_map(|p| p.canonicalize().ok()));
        for job in inner.jobs.values() {
            if let Some(r) = &job.request {
                if job.base {
                    protected.push(host(crate::caller_path::run(r).caller_cwd.text()));
                }
                if job.terminal.is_none() || inner.starting.contains(&job.id) {
                    if !job.base {
                        protected.push(host(
                            crate::caller_path::request(r).caller_workspace_key.text(),
                        ));
                    }
                    protected.extend(
                        r.siblings
                            .iter()
                            .map(|s| host(crate::caller_path::sibling(s).caller.text())),
                    );
                }
                if job.terminal.is_none()
                    || inner.starting.contains(&job.id)
                    || inner.transfers.contains(&job.id)
                {
                    dependency_roots.extend(
                        r.git_dependencies
                            .iter()
                            .map(|d| self.core.trees.dependency_mirror(&d.url)),
                    );
                }
            }
        }
        for (key, r) in crate::caller_path::entries(&inner.reserved) {
            if workspace::absolute(key.caller.text()) {
                protected.push(host(key.caller.text()));
            }
            protected.extend(
                r.siblings
                    .iter()
                    .map(|s| host(crate::caller_path::sibling(s).caller.text())),
            );
        }
        for r in inner.admitting.values() {
            protected.push(host(
                crate::caller_path::request(r).caller_workspace_key.text(),
            ));
            protected.extend(
                r.siblings
                    .iter()
                    .map(|s| host(crate::caller_path::sibling(s).caller.text())),
            );
            dependency_roots.extend(
                r.git_dependencies
                    .iter()
                    .map(|d| self.core.trees.dependency_mirror(&d.url)),
            );
        }
        for r in inner.preparing.values() {
            dependency_roots.extend(
                r.git_dependencies
                    .iter()
                    .map(|d| self.core.trees.dependency_mirror(&d.url)),
            );
            protected.push(host(
                crate::caller_path::request(r).caller_workspace_key.text(),
            ));
            protected.extend(
                r.siblings
                    .iter()
                    .map(|s| host(crate::caller_path::sibling(s).caller.text())),
            );
        }
        protected.extend(inner.dropping.iter().map(|path| host(path)));
        // Include canonical aliases: an allowed root cannot turn a symlink into
        // permission to delete a protected path under another spelling.
        protected.extend(
            protected
                .clone()
                .iter()
                .filter_map(|p| p.canonicalize().ok()),
        );
        let active_protected = protected.clone();
        protected.extend(self.core.config.boat_workspace_trash_roots());
        protected.extend(crate::caller_path::trash::roots(&self.core.config));
        let roots: Vec<_> = self
            .core
            .config
            .workspace_roots
            .iter()
            .chain(
                self.core
                    .config
                    .caller_roots
                    .iter()
                    .map(|root| &root.host_root),
            )
            .filter_map(|p| p.canonicalize().ok())
            .collect();
        let mut candidates = Vec::new();
        for (key, workspace) in crate::caller_path::entries(&inner.catalog.workspaces) {
            let path = host(key.caller.text());
            if crate::caller_path::mapped_root(&self.core.config, key.caller.text()).is_some()
                && self
                    .validate_destinations(crate::caller_path::host(&path), None, &[])
                    .is_err()
            {
                continue;
            }
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !workspace::absolute(key.caller.text())
                || self
                    .validate_destinations(crate::caller_path::host(&path), None, &[])
                    .is_err()
                || path.symlink_metadata()?.file_type().is_symlink()
                || (workspace.kind != WorkspaceKind::Head
                    && (!roots
                        .iter()
                        .any(|root| canonical != *root && canonical.starts_with(root))
                        || passive
                            .iter()
                            .any(|p| overlaps(&path, p) || overlaps(&canonical, p))))
                || protected
                    .iter()
                    .any(|p| overlaps(&path, p) || overlaps(&canonical, p))
                || path
                    .file_name()
                    .is_some_and(|s| s.to_string_lossy().starts_with(".motor-base-"))
            {
                continue;
            }
            candidates.push(Candidate {
                path,
                workspace: Some(key.caller.text().clone()),
                last_used_ms: workspace.used_ms,
                cache_disk: false,
                snapshot: false,
            });
        }
        // These are the runner's actual upload, deletion and launch staging
        // roots. Never scan /srv/build or infer ownership from directory names.
        let state_roots = [
            "spools",
            "trash",
            "sandboxes",
            "boat-quarantine",
            "git-deps",
            "js-installs",
            "js-manager-caches",
        ]
        .into_iter()
        .map(|kind| (kind, self.core.trees.state.join(kind)));
        let workspace_trash = self
            .core
            .config
            .boat_workspace_trash_roots()
            .into_iter()
            .map(|root| ("boat-workspace-trash", root));
        let caller_trash = crate::caller_path::trash::roots(&self.core.config)
            .map(|root| ("caller-root-trash", root));
        for (kind, root) in state_roots.chain(workspace_trash).chain(caller_trash) {
            if kind == "boat-quarantine" && !self.core.config.boat_profile {
                continue;
            }
            #[cfg(target_os = "linux")]
            let caller_directory = if kind == "caller-root-trash" {
                let directory = crate::caller_path::owner::directory(&root)?;
                crate::caller_path::trash::validate(&directory)?;
                Some(directory)
            } else {
                None
            };
            #[cfg(target_os = "linux")]
            let scan = {
                use std::os::fd::AsRawFd;
                caller_directory.as_ref().map_or_else(
                    || root.clone(),
                    |directory| PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())),
                )
            };
            #[cfg(not(target_os = "linux"))]
            let scan = root.clone();
            let Ok(entries) = fs::read_dir(scan) else {
                continue;
            };
            #[cfg(target_os = "linux")]
            if kind == "boat-workspace-trash" {
                Self::validate_boat_workspace_trash(&root)?;
            }
            if fs::symlink_metadata(&root)?.file_type().is_symlink() {
                continue;
            }
            let canonical_root = root.canonicalize()?;
            let canonical_state = self.core.trees.state.canonicalize()?;
            if !matches!(kind, "boat-workspace-trash" | "caller-root-trash")
                && !canonical_root.starts_with(&canonical_state)
            {
                continue;
            }
            for entry in entries {
                let entry = entry?;
                let path = root.join(entry.file_name());
                let metadata = match fs::symlink_metadata(entry.path()) {
                    Err(error)
                        if matches!(kind, "js-installs" | "js-manager-caches")
                            && error.kind() == io::ErrorKind::NotFound =>
                    {
                        continue
                    }
                    result => result?,
                };
                if !metadata.is_dir() && kind != "caller-root-trash" {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let live = if matches!(kind, "js-installs" | "js-manager-caches") {
                    javascript_entry_lock(&self.core.trees.state, &path)?.is_none()
                } else if kind == "git-deps" {
                    dependency_roots.contains(&path) || inner.evicting_dependencies.contains(&path)
                } else if matches!(kind, "boat-workspace-trash" | "caller-root-trash") {
                    active_protected.iter().any(|owned| overlaps(&path, owned))
                } else if matches!(kind, "trash" | "boat-quarantine") {
                    false
                } else {
                    name.parse::<Uuid>().ok().is_some_and(|id| {
                        inner.transfers.contains(&id)
                            || inner.starting.contains(&id)
                            || inner.jobs.get(&id).is_some_and(|j| j.terminal.is_none())
                    })
                };
                if !live {
                    let last_used_ms = metadata
                        .modified()?
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    candidates.push(Candidate {
                        path,
                        workspace: None,
                        last_used_ms,
                        cache_disk: false,
                        snapshot: false,
                    });
                }
            }
        }
        let fleet = self.core.config.sccache_dir();
        if inner.writer.is_none() && !inner.evicting_caches.contains(&fleet) {
            if let Ok(metadata) = fs::symlink_metadata(&fleet) {
                if metadata.is_dir() && !metadata.file_type().is_symlink() {
                    // Jobs read the cache through a read-only mount, so the
                    // directory's own time shows only when the writer last
                    // added a top-level entry. Its last use is the latest of
                    // that, the last job to finish, and now while any job is
                    // admitted, queued or running: each of those reads it.
                    let modified_ms = metadata
                        .modified()?
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let in_flight = !inner.admitting.is_empty()
                        || inner.jobs.values().any(|job| job.terminal.is_none());
                    let last_used_ms = if in_flight {
                        self.now()
                    } else {
                        modified_ms.max(inner.catalog.compile_cache_used_ms.unwrap_or(0))
                    };
                    candidates.push(Candidate {
                        path: fleet,
                        workspace: None,
                        cache_disk: false,
                        snapshot: false,
                        last_used_ms,
                    });
                }
            }
        }
        candidates.sort_by(|a, b| (a.last_used_ms, &a.path).cmp(&(b.last_used_ms, &b.path)));
        // Unreferenced sibling snapshots go first, least recently used
        // first: a snapshot is rebuilt from the mirror in one setup, while a
        // workspace loses its build target.
        let mut snapshots = self.snapshot_disk_candidates(inner);
        snapshots.extend(candidates);
        Ok(snapshots)
    }

    /// Every sibling snapshot that nothing references, least recently used
    /// first. A listing failure leaves snapshots out rather than stopping
    /// the rest of the pass.
    fn snapshot_disk_candidates(&self, inner: &Inner) -> Vec<Candidate> {
        let references = super::sibling_eviction::SnapshotReferences::of(inner);
        let root = self.core.config.sibling_snapshots_dir();
        let listed =
            crate::sibling_snapshots::store::repositories(&root).and_then(|repositories| {
                let mut listed = Vec::new();
                for repository in repositories {
                    listed.extend(crate::sibling_snapshots::store::list(&repository)?);
                }
                Ok(listed)
            });
        let listed = listed.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot list sibling snapshots for disk eviction");
            Vec::new()
        });
        let mut candidates: Vec<_> = listed
            .into_iter()
            .filter(|snapshot| !references.covers(&snapshot.directory))
            .map(|snapshot| Candidate {
                last_used_ms: snapshot
                    .used
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
                path: snapshot.directory,
                workspace: None,
                cache_disk: false,
                snapshot: true,
            })
            .collect();
        candidates.sort_by(|a, b| (a.last_used_ms, &a.path).cmp(&(b.last_used_ms, &b.path)));
        candidates
    }

    /// Deletes an unreferenced sibling snapshot for pressure eviction, by the
    /// snapshot deletion protocol, and frees its space before returning, so
    /// the next free-space probe sees it. Returns the bytes it held, or
    /// `None` when the recheck found it referenced or being copied.
    fn evict_sibling_snapshot(&self, directory: &Path, device: u64) -> io::Result<Option<u64>> {
        let Some(aside) = self.delete_sibling_snapshot(directory)? else {
            return Ok(None);
        };
        self.long_work("disk_remove");
        let bytes = allocated_bytes(&aside, device);
        #[cfg(target_os = "linux")]
        if self.core.config.isolate_jobs {
            crate::isolation::restore_runner_access(&aside)?;
        }
        fs::remove_dir_all(&aside)?;
        bytes.map(Some)
    }

    /// Records the outcome of one pressure deletion: the eviction and its
    /// catalog changes, or a failure, which holds the path back from
    /// eviction for a while. A failed deletion of a path that no longer
    /// exists is not a failure. `cache_cleared` says the shared compiler
    /// cache was moved away from its path, which empties it even when a
    /// later step of its deletion failed.
    fn record_disk_removal(
        &self,
        candidate: &Candidate,
        deleted: io::Result<u64>,
        cache_cleared: bool,
        report: &mut PressurePass,
    ) {
        let disappeared = deleted.is_err()
            && matches!(
                fs::symlink_metadata(&candidate.path),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            );
        let mut inner = self.core.inner.lock().unwrap();
        let mut catalog = None;
        inner.evicting_dependencies.remove(&candidate.path);
        inner.evicting_caches.remove(&candidate.path);
        if let Some(key) = &candidate.workspace {
            inner.dropping.remove(key);
            if deleted.is_ok() || disappeared {
                inner.build_folder_sizes.remove(key);
            }
        }
        // The fill records describe the cache's contents, so they go with
        // them, also when the deletion failed after the cache had left.
        if cache_cleared || (deleted.is_ok() && candidate.path == self.core.config.sccache_dir()) {
            inner.catalog.forget_compiler_cache_fills();
            if deleted.is_err() {
                catalog = Some(self.catalog_snapshot(&inner));
            }
        }
        match deleted {
            Ok(bytes) => {
                if let Some(key) = &candidate.workspace {
                    inner.catalog.workspaces.remove(key);
                }
                let eviction = DiskEviction {
                    path: candidate.path.to_string_lossy().into_owned(),
                    bytes,
                    last_used_ms: candidate.last_used_ms,
                    evicted_ms: self.now(),
                };
                report.record(bytes);
                if !report.periodic {
                    tracing::info!(path = %eviction.path, bytes, bytes_freed = bytes, pass = 3,
                        last_used_ms = eviction.last_used_ms, evicted_ms = eviction.evicted_ms, "runner disk eviction");
                }
                self.core
                    .health
                    .lock()
                    .unwrap()
                    .record(eviction.evicted_ms, |c| {
                        c.evictions += 1;
                        c.eviction_bytes += bytes;
                    });
                inner.last_eviction = Some(eviction);
                // Saved after the state lock is released, below.
                catalog = Some(self.catalog_snapshot(&inner));
            }
            Err(_) if disappeared => {}
            Err(error) => {
                // Permission and filesystem failures rarely change between
                // admissions. Retry later rather than hammering the same tree.
                let delay =
                    if self.core.config.boat_profile && error.kind() == io::ErrorKind::TimedOut {
                        10_000
                    } else {
                        5 * 60 * 1000
                    };
                let retry_after_ms = self.now().saturating_add(delay);
                self.core
                    .health
                    .lock()
                    .unwrap()
                    .record(self.now(), |c| c.eviction_failures += 1);
                inner
                    .eviction_retry_after
                    .insert(candidate.path.clone(), retry_after_ms);
                tracing::warn!(path = %candidate.path.display(), %error, retry_after_ms, "runner disk eviction failed")
            }
        }
        drop(inner);
        if let Some(catalog) = catalog {
            if let Err(error) = catalog.and_then(|catalog| self.write_catalog(catalog)) {
                // Metadata writes can still fail when deleting reflinks
                // freed no blocks. Preserve the typed admission refusal.
                tracing::error!(%error, "cannot persist pressure cleanup catalog");
            }
        }
    }

    fn live_cache_disks(&self, inner: &Inner) -> BTreeSet<PathBuf> {
        let caches = self
            .core
            .config
            .windows
            .as_ref()
            .expect("Windows config")
            .caches();
        inner
            .jobs
            .values()
            .filter(|j| j.terminal.is_none() || inner.starting.contains(&j.id))
            .filter_map(|j| j.request.as_ref())
            .chain(inner.admitting.values())
            .map(|r| caches.disk(crate::caller_path::request(r).caller_workspace_key.text()))
            .collect()
    }

    fn windows_disk_candidates(&self, inner: &Inner) -> io::Result<Vec<Candidate>> {
        let vm = self.core.config.windows.as_ref().expect("Windows config");
        let device = crate::filesystem::device(&self.core.trees.state)?;
        let mut candidates: Vec<_> = vm
            .caches()
            .candidates(&self.live_cache_disks(inner), device)?
            .into_iter()
            .map(|c| Candidate {
                path: c.path,
                workspace: None,
                last_used_ms: c.last_used_ms,
                cache_disk: true,
                snapshot: false,
            })
            .collect();
        // On the Windows instance every deletable tree lives under these fixed
        // roots that the runner itself created. Caller workspace keys name
        // Linux checkouts, so resolving them here could evict a Linux workspace.
        for root in [
            vm.layout_root.join("staging"),
            self.core.trees.state.join("spools"),
            self.core.trees.state.join("trash"),
        ] {
            let metadata = match fs::symlink_metadata(&root) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !metadata.is_dir() || crate::filesystem::device(&root)? != device {
                return Err(invalid(
                    "Windows cleanup root is a symlink or crosses a mount",
                ));
            }
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                let metadata = fs::symlink_metadata(entry.path())?;
                if !metadata.is_dir() || crate::filesystem::device(&entry.path())? != device {
                    continue;
                }
                let id = entry.file_name().to_string_lossy().parse::<Uuid>().ok();
                if id.is_some_and(|id| {
                    self.core.config.windows_runtime.cleanup_pending(id)
                        || inner.transfers.contains(&id)
                        || inner.starting.contains(&id)
                        || inner.admitting.values().any(|r| r.job_id == id)
                        || inner.jobs.get(&id).is_some_and(|j| j.terminal.is_none())
                }) {
                    continue;
                }
                candidates.push(Candidate {
                    path: entry.path(),
                    workspace: None,
                    last_used_ms: metadata
                        .modified()?
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                    cache_disk: false,
                    snapshot: false,
                });
            }
        }
        candidates.sort_by(|a, b| (a.last_used_ms, &a.path).cmp(&(b.last_used_ms, &b.path)));
        Ok(candidates)
    }

    /// Delete synchronously off the state lock and probe after each tree. Rename
    /// to trash is not enough: on XFS shared extents may reclaim no free space.
    pub(super) fn ensure_disk_space(&self) -> io::Result<Option<RunnerDiskFull>> {
        self.reclaim_disk_space(false)
    }

    /// The disk pass for admitting a Run request. A Boat sandbox serves one job
    /// at a time for one tenant, so a workspace that the next job does not
    /// reuse is unlikely to be used again, while keeping it can leave the next
    /// build too little room: with jobs back to back every workspace counts as
    /// recently used and the ordinary pass keeps it as long as the floor holds.
    /// There every idle workspace is evicted before admission, whatever the
    /// free space. The request's own workspace and siblings stay, because the
    /// caller registered them as admitting before this pass.
    pub(super) fn ensure_admission_disk_space(
        &self,
        request: &Run,
    ) -> io::Result<Option<RunnerDiskFull>> {
        let _pressure = self.core.disk.lock().unwrap();
        self.wait_for_discarded_trees()?;
        let full = self.reclaim_disk_space_in_pass(
            self.core.config.boat_profile,
            &mut PressurePass::default(),
        )?;
        if !self.core.config.per_job {
            return Ok(full);
        }
        self.clear_admitting_build_outputs(request, full)
    }

    /// A job VM that can't use the checkout on its copied disk throws it away
    /// and deletes it in the background. When the original disk was nearly
    /// full, the space for this job comes only from that deletion, so measuring
    /// free space before it ends would refuse a job that has room. Waits only
    /// while space is short, and not for ever: a deletion that hangs must end
    /// in the ordinary refusal.
    fn wait_for_discarded_trees(&self) -> io::Result<()> {
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
        const POLL: std::time::Duration = std::time::Duration::from_millis(50);
        if !self.core.config.per_job {
            return Ok(());
        }
        let floor = self.core.config.free_space_floor_bytes;
        let started = std::time::Instant::now();
        while self
            .core
            .background_deletes
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
            && (self.core.config.free_space_probe)(&self.core.trees.state)? < floor
            && started.elapsed() < LIMIT
        {
            std::thread::sleep(POLL);
        }
        Ok(())
    }

    /// A job VM serves one job, on a disk that holds only its own account's
    /// checkouts. What fills that disk is usually the request's own checkout:
    /// its earlier builds, which admission protects, so the ordinary pass
    /// never frees them. Waiting for the floor is too late: a job admitted just
    /// above it fails mid-build as soon as it writes more than the space left
    /// (a large link that runs out of space dies with SIGBUS). And refusing
    /// does not save the build either: once the refusal drops that protection,
    /// the pressure timer deletes the whole workspace. So whenever free space
    /// is under the eviction goal, delete the checkout's build outputs until
    /// the goal is met, keep the checkout, and refuse only if the floor still
    /// isn't. Incremental caches go first, then the whole `target` folder.
    /// Nothing else can be using the workspace, because a job VM admits no
    /// other job.
    ///
    /// Shared tenant VMs keep refusing: there other queued or future jobs
    /// share the workspace, and other workspaces on the disk can still free
    /// space before the caller retries.
    fn clear_admitting_build_outputs(
        &self,
        request: &Run,
        full: Option<RunnerDiskFull>,
    ) -> io::Result<Option<RunnerDiskFull>> {
        let floor = self.core.config.free_space_floor_bytes;
        if floor == 0 {
            return Ok(full);
        }
        let goal = self
            .core
            .config
            .free_space_eviction_bytes
            .unwrap_or_else(|| floor.saturating_mul(2))
            .max(floor);
        let probe = || (self.core.config.free_space_probe)(&self.core.trees.state);
        if probe()? >= goal {
            return Ok(full);
        }
        let key = crate::caller_path::request(request)
            .caller_workspace_key
            .text()
            .clone();
        let path = crate::caller_path::host_path(&self.core.config, &key);
        let target = path.join("target");
        if !fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_dir()) {
            return Ok(full);
        }
        let candidate = {
            let mut inner = self.core.inner.lock().unwrap();
            let Some(workspace) = inner.catalog.workspaces.get(&key) else {
                return Ok(full);
            };
            let last_used_ms = workspace.used_ms;
            if inner.dropping.contains(&key)
                || inner.reserved.contains_key(&key)
                || !inner.starting.is_empty()
                || !inner.preparing.is_empty()
                || inner.jobs.values().any(|job| job.terminal.is_none())
            {
                return Ok(full);
            }
            inner.dropping.insert(key.clone());
            Candidate {
                path: path.clone(),
                workspace: Some(key.clone()),
                last_used_ms,
                cache_disk: false,
                snapshot: false,
            }
        };
        let _claim = WorkspaceDrop {
            runner: self.clone(),
            key: key.clone(),
        };
        let Some(_tree) = crate::tree_access::try_lock(crate::caller_path::host(&path)) else {
            return Ok(full);
        };
        #[cfg(target_os = "linux")]
        self.core.config.source_seals.check_host(&path)?;
        self.build_folder_access(&candidate)?;
        let device = crate::filesystem::device(&path)?;
        let before = allocated_bytes(&target, device)?;
        let mut free = probe()?;
        for stage in [crate::cargo_gc::incremental(&target)?, vec![target.clone()]] {
            if free >= goal {
                break;
            }
            for output in stage {
                self.remove_build_paths(&candidate, &[output], device)?;
            }
            free = probe()?;
        }
        let bytes = before.saturating_sub(allocated_bytes(&target, device).unwrap_or(0));
        let now = self.now();
        self.core.health.lock().unwrap().record(now, |c| {
            c.evictions += 1;
            c.eviction_bytes += bytes;
        });
        {
            let mut inner = self.core.inner.lock().unwrap();
            inner.build_folder_sizes.remove(&key);
            inner.last_eviction = Some(DiskEviction {
                path: target.to_string_lossy().into_owned(),
                bytes,
                last_used_ms: candidate.last_used_ms,
                evicted_ms: now,
            });
        }
        tracing::info!(path = %target.display(), bytes, free_bytes = free, floor_bytes = floor,
            goal_bytes = goal, "runner admission cleared its own build outputs");
        Ok((free < floor).then_some(RunnerDiskFull {
            free_bytes: free,
            floor_bytes: floor,
        }))
    }

    fn quarantine_cleanup_blockers(&self) -> Vec<Uuid> {
        let all = || self.core.quarantined.keys().copied().collect();
        if self.core.quarantined.is_empty() {
            return Vec::new();
        }
        // A cached admission decision is not proof for a destructive pass.
        // Do not race another inventory or accept an incomplete backend list.
        let Ok(_probe) = self.core.quarantine_probe.try_lock() else {
            return all();
        };
        let Ok(Some(units)) = self.core.backend.live_units(&self.core.config) else {
            return all();
        };
        {
            let inner = self.core.inner.lock().unwrap();
            if !inner.launching.is_empty() || !inner.starting.is_empty() {
                return all();
            }
            let accounted: BTreeSet<_> = inner
                .jobs
                .values()
                .filter(|job| job.terminal.is_none())
                .filter_map(|job| job.process.and_then(|process| process.unit))
                .map(|unit| self.core.backend.unit_name(&self.core.config, unit))
                .collect();
            if !units.is_subset(&accounted) {
                return all();
            }
        }
        self.core
            .quarantined
            .iter()
            .filter_map(|(id, job)| {
                let sandbox = self.core.trees.state.join("sandboxes").join(id.to_string());
                let absent = matches!(fs::symlink_metadata(sandbox), Err(error) if error.kind() == io::ErrorKind::NotFound);
                (job.request.is_some() || job.process.is_some() || !absent).then_some(*id)
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn boat_private_candidate(&self, candidate: &Candidate) -> bool {
        self.core.config.boat_profile
            && (candidate.workspace.is_some()
                || candidate.path.parent() == Some(self.trash().as_path())
                || self.boat_workspace_garbage(&candidate.path)
                || candidate.path.parent()
                    == Some(self.core.trees.state.join("boat-quarantine").as_path()))
    }

    fn boat_workspace_garbage(&self, path: &Path) -> bool {
        self.core
            .config
            .boat_workspace_trash_roots()
            .iter()
            .any(|root| path.parent() == Some(root.as_path()))
    }

    fn remove_mapped_candidate(&self, candidate: &Candidate, device: u64) -> io::Result<u64> {
        #[cfg(target_os = "linux")]
        {
            let config = &self.core.config;
            let host = crate::caller_path::host(&candidate.path);
            if candidate.workspace.is_some() {
                let root = crate::caller_path::trash::mapped_root(config, host).unwrap();
                let Some(retired) = crate::caller_path::trash::detach(config, root, host)? else {
                    return Ok(0);
                };
                let bytes = allocated_bytes(&retired.path(), device).unwrap_or(0);
                self.purge_mapped(retired);
                Ok(bytes)
            } else {
                let retired = crate::caller_path::trash::garbage(config, host)?;
                let bytes = allocated_bytes(&retired.path(), device).unwrap_or(0);
                retired.remove(config.isolate_jobs, config.boat_profile)?;
                Ok(bytes)
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (candidate, device);
            Err(io::Error::other("caller roots require Linux"))
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn boat_workspace_trash(&self, path: &Path) -> io::Result<PathBuf> {
        // /Users is a bind mount. Even on the same XFS device, renaming from
        // that mount into runner-state trash fails with EXDEV. Retire under
        // the workspace root instead, keeping atomic detachment before the
        // bounded, no-follow deletion (and retry inventory) runs.
        self.core
            .config
            .owned_workspace_roots
            .iter()
            .zip(self.core.config.boat_workspace_trash_roots())
            .filter(|(root, _)| path != *root && path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(_, trash)| trash)
            .ok_or_else(|| io::Error::other("Boat workspace has no eviction root"))
    }

    #[cfg(target_os = "linux")]
    fn validate_boat_workspace_trash(trash: &Path) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(trash)?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::other(
                "Boat workspace trash must be runner-private",
            ));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn remove_boat_candidate(&self, candidate: &Candidate) -> io::Result<u64> {
        if let Some(key) = &candidate.workspace {
            self.validate_destinations(crate::caller_path::host_str(key), None, &[])?;
        }
        let bytes = crate::boat_quota::cached_bytes(&candidate.path).unwrap_or_else(|error| {
            tracing::warn!(path = %candidate.path.display(), %error, "Boat eviction size unknown; deletion must not depend on a complete walk");
            0
        });
        let retired = if candidate.workspace.is_some() {
            use std::os::unix::fs::DirBuilderExt;
            let trash = self.boat_workspace_trash(&candidate.path)?;
            match fs::DirBuilder::new().mode(0o700).create(&trash) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                result => result?,
            }
            Self::validate_boat_workspace_trash(&trash)?;
            let retired = trash.join(format!("boat-cache-{}", Uuid::now_v7()));
            fs::rename(&candidate.path, &retired)?;
            File::open(&trash)?.sync_all()?;
            File::open(candidate.path.parent().unwrap())?.sync_all()?;
            retired
        } else {
            candidate.path.clone()
        };
        if let Err(error) = crate::boat_quota::remove_retired_tree(&retired) {
            if candidate.workspace.is_none() {
                return Err(error);
            }
            tracing::warn!(path = %retired.display(), %error, "Boat cache detached; bounded private garbage collection will continue later");
        }
        Ok(bytes)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn evict_boat_setup_workspace(&self, setup: &Setup) -> io::Result<()> {
        let key = crate::caller_path::request(&setup.request)
            .caller_workspace_key
            .text();
        let _pressure = self.core.disk.lock().unwrap();
        let used = {
            let mut inner = self.core.inner.lock().unwrap();
            if !self.core.config.boat_profile
                || setup.base
                || !inner.starting.contains(&setup.id)
                || !inner.reserved.contains_key(key)
                || crate::caller_path::job_key(&inner.jobs[&setup.id]) != key.as_str()
            {
                return Err(io::Error::other(
                    "cold eviction does not own the active Boat setup reservation",
                ));
            }
            inner.dropping.insert(key.clone());
            inner
                .catalog
                .workspaces
                .get(key)
                .map_or(self.now(), |workspace| workspace.used_ms)
        };
        let candidate = Candidate {
            path: crate::caller_path::request(&setup.request)
                .host_workspace
                .as_path()
                .to_path_buf(),
            workspace: Some(key.clone()),
            last_used_ms: used,
            cache_disk: false,
            snapshot: false,
        };
        let _tree = crate::tree_access::lock(crate::caller_path::host(&candidate.path));
        let deleted = self.remove_boat_candidate(&candidate);
        let result = deleted
            .as_ref()
            .map(|_| ())
            .map_err(|error| io::Error::new(error.kind(), error.to_string()));
        self.record_disk_removal(&candidate, deleted, false, &mut PressurePass::default());
        result?;
        (self.core.config.boat_storage_trim)()
    }

    /// With `sweep_idle_workspaces`, every evictable catalogued workspace is
    /// deleted regardless of age or free space before the ordinary rules apply
    /// to everything else.
    fn reclaim_disk_space(
        &self,
        sweep_idle_workspaces: bool,
    ) -> io::Result<Option<RunnerDiskFull>> {
        let _pressure = self.core.disk.lock().unwrap();
        self.reclaim_disk_space_in_pass(sweep_idle_workspaces, &mut PressurePass::default())
    }

    /// The caller owns the disk claim, not the state lock. Admission waits for
    /// that claim; the timer skips a turn when another pressure pass owns it.
    fn reclaim_disk_space_in_pass(
        &self,
        sweep_idle_workspaces: bool,
        report: &mut PressurePass,
    ) -> io::Result<Option<RunnerDiskFull>> {
        #[cfg(unix)]
        if self.core.config.macos_instance() {
            return crate::macos::evict(&self.core.config, self.core.trees.mirrors.clone());
        }
        let floor = self.core.config.free_space_floor_bytes;
        if floor == 0 {
            self.ensure_admission_ownership()?;
            return Ok(None);
        }
        // Reclaim cache before admission becomes unsafe. Missing the soft goal
        // must never refuse a job while the hard reserve is still available.
        let soft = self
            .core
            .config
            .free_space_eviction_bytes
            .unwrap_or_else(|| floor.saturating_mul(2));
        let probe = || (self.core.config.free_space_probe)(&self.core.trees.state);
        let mut free = probe()?;
        if free >= soft && !sweep_idle_workspaces {
            self.ensure_admission_ownership()?;
            return Ok(None);
        }
        let blocked = self.quarantine_cleanup_blockers();
        {
            let mut cleanup = self.core.quarantine_cleanup.lock().unwrap();
            cleanup.blocked = blocked.clone();
            let now = self.now();
            if !blocked.is_empty()
                && cleanup
                    .last_error_ms
                    .is_none_or(|last| now.saturating_sub(last) >= 300_000)
            {
                tracing::error!(quarantined_ids = ?blocked, "runner disk cleanup blocked by quarantine");
                cleanup.last_error_ms = Some(now);
            }
        }
        if !blocked.is_empty() {
            self.ensure_admission_ownership()?;
            return Ok((free < floor).then_some(RunnerDiskFull {
                free_bytes: free,
                floor_bytes: floor,
            }));
        }
        for id in self.core.quarantined.keys() {
            // Null sidecar fields do not prove that a job never ran. The fresh
            // inventory and absent sandbox only authorize GC, not replay/retry.
            tracing::warn!(quarantined_id = %id, "disk cleanup proceeding past ownerless quarantine; duplicate fence retained");
        }
        let device = crate::filesystem::device(&self.core.trees.state)?;
        if !sweep_idle_workspaces && !self.core.config.vm_instance() {
            for pass in [1, 2] {
                self.reclaim_build_pass(pass, soft, floor, &mut free, report)?;
                if free >= soft {
                    return Ok(None);
                }
            }
        }
        // Cache misses use read-only walks with the state lock released.
        // Re-enumeration still applies live-path and age protections before deletion.
        let candidates = self.disk_candidates(&self.core.inner.lock().unwrap())?;
        let sizes: BTreeMap<_, _> = candidates
            .into_iter()
            .map(|candidate| {
                let size = self.build_candidate_size(&candidate);
                (candidate.path, size)
            })
            .collect();
        let mut attempted = BTreeSet::new();
        let mut skipped_recent = BTreeSet::new();
        loop {
            let candidate = {
                let mut inner = self.core.inner.lock().unwrap();
                let now = self.now();
                inner.eviction_retry_after.retain(|_, retry| *retry > now);
                let mut candidates = match self.disk_candidates(&inner) {
                    Ok(candidates) => candidates,
                    Err(error) => {
                        tracing::warn!(%error, "cannot enumerate runner disk eviction candidates");
                        Vec::new()
                    }
                };
                candidates.sort_by(|a, b| {
                    // Keep snapshot priority, then complete workspace estimates.
                    // Partial estimates use oldest first: unreadable bytes are
                    // unknown, not small, and target repair cannot reveal them.
                    b.snapshot
                        .cmp(&a.snapshot)
                        .then_with(|| {
                            a.incomplete_workspace_size(&sizes)
                                .cmp(&b.incomplete_workspace_size(&sizes))
                        })
                        .then_with(|| {
                            if (a.snapshot && b.snapshot)
                                || (a.incomplete_workspace_size(&sizes)
                                    && b.incomplete_workspace_size(&sizes))
                            {
                                a.last_used_ms.cmp(&b.last_used_ms)
                            } else {
                                let score = |candidate: &Candidate| {
                                    u128::from(
                                        sizes
                                            .get(&candidate.path)
                                            .map_or(0, |size| size.workspace_bytes),
                                    ) * u128::from(now.saturating_sub(candidate.last_used_ms))
                                };
                                score(b).cmp(&score(a))
                            }
                        })
                        .then_with(|| a.path.cmp(&b.path))
                });
                let sandboxes = self.core.trees.state.join("sandboxes");
                let trash = self.core.trees.state.join("trash");
                let staging = self
                    .core
                    .config
                    .windows
                    .as_ref()
                    .map(|vm| vm.layout_root.join("staging"));
                let next = candidates.into_iter().find(|c| {
                    if attempted.contains(&c.path)
                        || inner.eviction_retry_after.contains_key(&c.path)
                    {
                        return false;
                    }
                    if sweep_idle_workspaces && c.workspace.is_some() {
                        return true;
                    }
                    // Only a sweep continues past the soft goal, and only for
                    // workspaces.
                    if free >= soft {
                        return false;
                    }
                    // Nothing uses an unreferenced snapshot; the next setup
                    // that needs it builds it again.
                    if c.snapshot {
                        return true;
                    }
                    // Only caches are worth keeping for reuse. A dead job's private
                    // tree and pending deletions are garbage at any age.
                    let garbage = c.path.parent().is_some_and(|parent| {
                        parent == sandboxes
                            || parent == trash
                            || (self.core.config.boat_profile
                                && parent == self.core.trees.state.join("boat-quarantine"))
                            || staging.as_deref() == Some(parent)
                    }) || self.boat_workspace_garbage(&c.path)
                        || crate::caller_path::trash::roots(&self.core.config)
                            .any(|root| c.path.parent() == Some(root.as_path()));
                    if (c.cache_disk
                        && now.saturating_sub(c.last_used_ms) <= SOFT_PRESSURE_MIN_AGE_MS)
                        || (!garbage
                            && free >= floor
                            && now.saturating_sub(c.last_used_ms) < SOFT_PRESSURE_MIN_AGE_MS)
                    {
                        skipped_recent.insert(c.path.clone());
                        return false;
                    }
                    true
                });
                if let Some(candidate) = &next {
                    if candidate.cache_disk || candidate.path == self.core.config.sccache_dir() {
                        inner.evicting_caches.insert(candidate.path.clone());
                    }
                    if let Some(key) = &candidate.workspace {
                        inner.dropping.insert(key.clone());
                    }
                    if candidate.path.parent()
                        == Some(self.core.trees.state.join("git-deps").as_path())
                    {
                        inner.evicting_dependencies.insert(candidate.path.clone());
                    }
                }
                next
            };
            let Some(candidate) = candidate else { break };
            if candidate.snapshot {
                attempted.insert(candidate.path.clone());
                let deleted = match self.evict_sibling_snapshot(&candidate.path, device) {
                    Ok(None) => continue,
                    Ok(Some(bytes)) => Ok(bytes),
                    Err(error) => Err(error),
                };
                self.record_disk_removal(&candidate, deleted, false, report);
                free = probe()?;
                if free >= soft && !sweep_idle_workspaces && !self.core.config.boat_profile {
                    self.core.health.lock().unwrap().record(self.now(), |c| {
                        c.skipped_recent += skipped_recent.len() as u64;
                    });
                    return Ok(None);
                }
                continue;
            }
            let caches = self.core.config.windows.as_ref().map(|vm| vm.caches());
            let _cache_lock = if candidate.cache_disk {
                let caches = caches.as_ref().unwrap();
                let result = (|| -> io::Result<Option<File>> {
                    let lock = caches.lock(&candidate.path)?;
                    let inner = self.core.inner.lock().unwrap();
                    if caches.attached(&candidate.path)?
                        || self.live_cache_disks(&inner).contains(&candidate.path)
                        || caches.last_used(&candidate.path)? != candidate.last_used_ms
                    {
                        Ok(None)
                    } else {
                        Ok(Some(lock))
                    }
                })();
                match result {
                    Ok(Some(lock)) => Some(lock),
                    result => {
                        self.core
                            .inner
                            .lock()
                            .unwrap()
                            .evicting_caches
                            .remove(&candidate.path);
                        result?;
                        attempted.insert(candidate.path.clone());
                        continue;
                    }
                }
            } else {
                None
            };
            let dependency_lock = self.core.trees.dependency_lock(&candidate.path);
            let _dependency_guard = dependency_lock.lock().unwrap();
            attempted.insert(candidate.path.clone());
            // Setup and eviction share the same per-key lock, including temporary
            // publications. Recheck last use after locking because a cache hit may
            // have completed since candidate selection.
            let _javascript_guard = if candidate.path.parent()
                == Some(self.core.trees.state.join("js-installs").as_path())
                || candidate.path.parent()
                    == Some(self.core.trees.state.join("js-manager-caches").as_path())
            {
                let Some(guard) = javascript_entry_lock(&self.core.trees.state, &candidate.path)?
                else {
                    continue;
                };
                let metadata = match fs::metadata(&candidate.path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    result => result?,
                };
                let modified_ms = metadata
                    .modified()?
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                if modified_ms != candidate.last_used_ms {
                    continue;
                }
                Some(guard)
            } else {
                None
            };
            let Some(_tree_access) =
                crate::tree_access::try_lock(crate::caller_path::host(&candidate.path))
            else {
                let mut inner = self.core.inner.lock().unwrap();
                inner.evicting_dependencies.remove(&candidate.path);
                inner.evicting_caches.remove(&candidate.path);
                if let Some(key) = &candidate.workspace {
                    inner.dropping.remove(key);
                }
                continue;
            };
            self.long_work("disk_remove");
            let authorization = candidate.workspace.as_ref().map_or(Ok(()), |key| {
                let host = crate::caller_path::host_path(&self.core.config, key);
                self.validate_destinations(crate::caller_path::host(&host), None, &[])
            });
            #[cfg(target_os = "linux")]
            let access = authorization.and_then(|()| {
                if self.boat_private_candidate(&candidate)
                    || crate::caller_path::trash::mapped_root(
                        &self.core.config,
                        crate::caller_path::host(&candidate.path),
                    )
                    .is_some()
                {
                    return Ok(());
                }
                if self.core.config.isolate_jobs {
                    if candidate.path.parent()
                        == Some(self.core.trees.state.join("sandboxes").as_path())
                    {
                        crate::isolation::reclaim_runtime(&candidate.path)
                    } else {
                        crate::isolation::restore_runner_access(&candidate.path)
                    }
                } else {
                    Ok(())
                }
            });
            #[cfg(not(target_os = "linux"))]
            let access: io::Result<()> = authorization;
            let mut cache_cleared = false;
            let deleted = access.and_then(|()| {
                if candidate.path.parent() == Some(self.core.trees.state.join("git-deps").as_path())
                {
                    self.report_retired_mirror(&candidate.path)?;
                }
                if crate::caller_path::trash::mapped_root(
                    &self.core.config,
                    crate::caller_path::host(&candidate.path),
                )
                .is_some()
                {
                    return self.remove_mapped_candidate(&candidate, device);
                }
                #[cfg(target_os = "linux")]
                if self.boat_private_candidate(&candidate) {
                    return self.remove_boat_candidate(&candidate);
                }
                let bytes = allocated_bytes(&candidate.path, device)?;
                if candidate.cache_disk {
                    caches.as_ref().unwrap().remove(&candidate.path)?;
                } else if candidate.path == self.core.config.sccache_dir() {
                    let trash = self.trash().join(format!("sccache-{}", Uuid::now_v7()));
                    fs::create_dir_all(self.trash())?;
                    #[cfg(target_os = "linux")]
                    if self.core.config.writer_account.is_some() {
                        crate::isolation::retire_writer_cache(&candidate.path, &trash)?;
                    } else {
                        fs::rename(&candidate.path, &trash)?;
                    }
                    #[cfg(not(target_os = "linux"))]
                    fs::rename(&candidate.path, &trash)?;
                    // From here on jobs see an empty cache, whatever fails next.
                    cache_cleared = true;
                    #[cfg(target_os = "linux")]
                    if let Some(account) = self.core.config.writer_account {
                        crate::isolation::prepare_writer_cache(&candidate.path, account)?;
                    } else {
                        fs::create_dir_all(&candidate.path)?;
                    }
                    #[cfg(not(target_os = "linux"))]
                    fs::create_dir_all(&candidate.path)?;
                    fs::remove_dir_all(trash)?;
                } else {
                    Self::remove_reclaimed_path(&candidate.path)?;
                }
                Ok(bytes)
            });
            #[cfg(target_os = "linux")]
            let deleted = deleted.and_then(|bytes| {
                if candidate.workspace.is_some() {
                    crate::seed::forget(&self.core.trees.state, &candidate.path)?;
                }
                Ok(bytes)
            });
            self.record_disk_removal(&candidate, deleted, cache_cleared, report);
            free = probe()?;
            if free >= soft && !sweep_idle_workspaces && !self.core.config.boat_profile {
                self.core.health.lock().unwrap().record(self.now(), |c| {
                    c.skipped_recent += skipped_recent.len() as u64;
                });
                return Ok(None);
            }
        }
        #[cfg(target_os = "linux")]
        if free < soft {
            // Bases share the job filesystem, but are not workspace build
            // folders. Sacrifice their warmth only after all three old passes.
            let candidates = crate::build_base::eviction_candidates(&self.core.trees.state)
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "cannot enumerate build bases for disk eviction");
                    Vec::new()
                });
            for candidate in candidates {
                if free >= soft {
                    break;
                }
                let deleted = (|| -> io::Result<Option<u64>> {
                    let Some(retired) = crate::build_base::claim_eviction(&candidate)? else {
                        return Ok(None);
                    };
                    let bytes = allocated_bytes(&retired, device)?;
                    crate::build_base::remove_retired(&retired)?;
                    Ok(Some(bytes))
                })();
                let before = free;
                free = probe()?;
                match deleted {
                    Ok(Some(bytes)) => {
                        let path = candidate.store.join("current");
                        report.record(bytes);
                        let eviction = DiskEviction {
                            path: path.to_string_lossy().into_owned(),
                            bytes,
                            last_used_ms: candidate.last_used_ms,
                            evicted_ms: self.now(),
                        };
                        self.core.health.lock().unwrap().record(self.now(), |c| {
                            c.evictions += 1;
                            c.eviction_bytes += bytes;
                        });
                        self.core.inner.lock().unwrap().last_eviction = Some(eviction);
                        tracing::info!(repository = %candidate.store.display(), generation = "current",
                            last_used_ms = candidate.last_used_ms, bytes_freed = free.saturating_sub(before),
                            allocated_bytes = bytes, pass = 4, "runner build base eviction");
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(repository = %candidate.store.display(), %error, "runner build base eviction failed");
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        if self.core.config.boat_profile && (!attempted.is_empty() || free < floor) {
            // Batch discard after eviction: XFS free space alone does not mean
            // the sparse loop image returned its blocks to the root disk.
            (self.core.config.boat_storage_trim)()?;
            free = probe()?;
        }
        if free >= soft {
            self.core.health.lock().unwrap().record(self.now(), |c| {
                c.skipped_recent += skipped_recent.len() as u64;
            });
            return Ok(None);
        }
        if free >= floor {
            self.core.health.lock().unwrap().record(self.now(), |c| {
                c.soft_goal_unmet_passes += 1;
                c.skipped_recent += skipped_recent.len() as u64;
            });
            if !report.periodic {
                tracing::info!(
                    free_bytes = free,
                    floor_bytes = floor,
                    soft_bytes = soft,
                    skipped_recent_candidates = skipped_recent.len(),
                    "runner disk soft goal unmet; admitting above hard floor"
                );
            }
            return Ok(None);
        }
        if !report.periodic {
            tracing::warn!(
                free_bytes = free,
                floor_bytes = floor,
                "runner_disk_full; refusing before start"
            );
        }
        Ok(Some(RunnerDiskFull {
            free_bytes: free,
            floor_bytes: floor,
        }))
    }
}

/// How often an idle runner with a disk reserve checks whether its disk has
/// dropped under the admission floor.
pub(super) const DISK_UPKEEP_INTERVAL: Duration = Duration::from_secs(10);

pub(super) const DISK_PRESSURE_INTERVAL: Duration = Duration::from_secs(30);

/// Whether a failed write ran out of space (ENOSPC).
pub(super) fn storage_full(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::StorageFull
}

impl Runner {
    /// Reclaim ordinary pressure independently of admissions, including while
    /// drained or running jobs. Workspaces and siblings in use or being
    /// prepared or admitted stay protected, as do referenced sibling snapshots.
    /// Unresolved quarantined ownership blocks cleanup just as at admission.
    pub(super) fn periodic_disk_pressure(&self) -> io::Result<()> {
        if !self.periodic_disk_pressure_enabled() {
            return Ok(());
        }
        let Ok(_cleanup) = self.core.maintenance.try_lock() else {
            return Ok(());
        };
        let Ok(_pressure) = self.core.disk.try_lock() else {
            return Ok(());
        };
        let probe = || (self.core.config.free_space_probe)(&self.core.trees.state);
        let before = probe()?;
        let goal = self
            .core
            .config
            .free_space_eviction_bytes
            .unwrap_or_else(|| self.core.config.free_space_floor_bytes.saturating_mul(2));
        if before >= goal {
            return Ok(());
        }
        let mut report = PressurePass {
            periodic: true,
            ..PressurePass::default()
        };
        let result = self.reclaim_disk_space_in_pass(false, &mut report);
        if report.evictions > 0 {
            let after = probe()?;
            tracing::info!(
                bytes_freed = report.bytes_freed,
                evictions = report.evictions,
                free_bytes_before = before,
                free_bytes_after = after,
                "runner periodic disk reclaim"
            );
        }
        result.map(|_| ())
    }

    pub(super) fn periodic_disk_pressure_enabled(&self) -> bool {
        // Boat retains reserve upkeep; macOS VMs have their own fixed
        // admission-time disk budget and cleanup in macos::evict.
        !self.core.config.boat_profile
            && !self.core.config.macos_instance()
            && (self.core.config.tenant_vm || self.core.config.free_space_eviction_bytes.is_some())
    }

    fn disk_reserve_path(&self) -> PathBuf {
        self.core.trees.state.join("disk-reserve")
    }

    /// Keeps a runner that reserves disk (the Boat profile) able to admit a job
    /// without waiting for one to arrive. In a Boat sandbox nothing reaches
    /// admission while the disk is full: the endpoint's journal shares this
    /// disk and the endpoint withdraws its readiness below the floor. So when
    /// no job is live and free space is under the floor, this runs the ordinary
    /// pressure pass, which may evict any idle workspace below the floor,
    /// including the one the last job used. Once free space is back above the
    /// floor, it recreates the disk
    /// reserve if a full disk used it up.
    pub(crate) fn disk_upkeep(&self) -> io::Result<()> {
        let floor = self.core.config.free_space_floor_bytes;
        if self.core.config.disk_reserve_bytes == 0 || floor == 0 {
            return Ok(());
        }
        let Ok(_restore) = self.core.reserve_restore.try_lock() else {
            return Ok(());
        };
        let idle = |inner: &Inner| {
            !inner.restoring_reserve
                && inner.jobs.values().all(|job| job.terminal.is_some())
                && inner.starting.is_empty()
                && inner.admitting.is_empty()
                && inner.preparing.is_empty()
                && inner.transfers.is_empty()
                && inner.reserved.is_empty()
        };
        if !idle(&self.core.inner.lock().unwrap()) {
            return Ok(());
        }
        let probe = || (self.core.config.free_space_probe)(&self.core.trees.state);
        if probe()? < floor {
            self.ensure_disk_space()?;
            if probe()? < floor {
                return Ok(());
            }
        }
        // Claim the idle interval, not the global lock: writing the reserve can
        // stall on a stressed disk, but status/cancel/record work must proceed.
        let mut inner = self.core.inner.lock().unwrap();
        if !idle(&inner) {
            return Ok(());
        }
        inner.restoring_reserve = true;
        drop(inner);
        let claim = Marker::new(self, |inner: &mut Inner| inner.restoring_reserve = false);
        let temporary = self.write_disk_reserve()?;
        let mut inner = self.core.inner.lock().unwrap();
        let published = temporary.map_or(Ok(()), |temporary| {
            fs::rename(&temporary, self.disk_reserve_path()).inspect_err(|_| {
                let _ = fs::remove_file(temporary);
            })
        });
        claim.clear(&mut inner);
        published
    }

    /// Returns a fully allocated, synced temporary file. The caller publishes it
    /// under the idle claim without keeping the state lock across this I/O.
    fn write_disk_reserve(&self) -> io::Result<Option<PathBuf>> {
        let bytes = self.core.config.disk_reserve_bytes;
        let path = self.disk_reserve_path();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(invalid("runner disk reserve is not a regular file"))
            }
            Ok(metadata) if metadata.len() == bytes => return Ok(None),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let temporary = path.with_extension("tmp");
        let written = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&temporary)?;
            self.long_work("disk_reserve_write");
            let chunk = vec![0; 1 << 20];
            let mut left = bytes;
            while left > 0 {
                let n = left.min(chunk.len() as u64) as usize;
                file.write_all(&chunk[..n])?;
                left -= n as u64;
            }
            file.sync_all()
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written?;
        tracing::info!(bytes, "runner disk reserve allocated");
        Ok(Some(temporary))
    }

    /// Frees the reserve after a write ran out of space, so the records that
    /// let a finished job end (its terminal record, the catalog, the
    /// endpoint's journal) can still be written. Returns whether a reserve was
    /// removed.
    pub(super) fn release_disk_reserve(&self) -> bool {
        if self.core.config.disk_reserve_bytes == 0 {
            return false;
        }
        match fs::remove_file(self.disk_reserve_path()) {
            Ok(()) => {
                tracing::warn!(
                    bytes = self.core.config.disk_reserve_bytes,
                    "runner disk reserve released after the disk filled"
                );
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::error!(%error, "cannot release runner disk reserve");
                false
            }
        }
    }
}
