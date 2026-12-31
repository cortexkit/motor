//! Durable VM ownership, serialized admission, and conservative restart recovery.
use super::{fs::Dir, Cancellation, Control, ScopedLock, Staging, Tools, PREP_TIMEOUT};
use crate::{
    backend::VmInterruption,
    engine::Config,
    storage::{atomic_json, invalid},
};
use motor_macvm::{JobHelper, ProcessIdentity, BUILD_DISK, BUILD_DISK_SIZE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_JOB_VMS: u32 = 2;
/// After this many failed attempts to delete a stopped job's files, they are
/// left for the operator: they hold no VM slot and are no reason to call the
/// machine degraded.
const MAX_CLEANUP_FAILURES: u8 = 3;
pub(crate) const DISK_FLOOR_BYTES: u64 = 20 << 30;

const BUILD_DISK_GIB: u64 = BUILD_DISK_SIZE >> 30;
/// Less than this would leave no room for one ordinary build.
const MIN_BUILD_DISK_RESERVE_GIB: u64 = 8;

/// The free space to aim for: the floor, and room for one build in each free slot.
pub(crate) fn eviction_target(vm: &VmConfig, free_slots: u32) -> u64 {
    DISK_FLOOR_BYTES + u64::from(free_slots) * vm.build_disk_reserve_bytes()
}

/// One job at a time gets the whole machine. The setting can raise it.
fn default_job_vms() -> u32 {
    1
}

/// A build disk can grow to its full size, so by default that much is kept free.
fn default_build_disk_reserve_gib() -> u64 {
    BUILD_DISK_GIB
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VmConfig {
    pub image: PathBuf,
    pub helper: PathBuf,
    pub tools: Tools,
    pub toolchain_version: String,
    #[serde(default = "default_job_vms")]
    pub job_vms: u32,
    /// Host space kept free for one job's build disk. A machine with a small
    /// disk sets less: otherwise it could never keep a build folder. A build
    /// that then grows further uses up the free-space floor.
    #[serde(default = "default_build_disk_reserve_gib")]
    pub build_disk_reserve_gib: u64,
    #[serde(default)]
    pub hold_window: Option<crate::hold::Window>,
}
impl VmConfig {
    fn build_disk_reserve_bytes(&self) -> u64 {
        self.build_disk_reserve_gib << 30
    }
    pub fn load(path: &Path) -> io::Result<Self> {
        let value: Self = toml::from_str(&std::fs::read_to_string(path)?).map_err(invalid)?;
        if !(1..=MAX_JOB_VMS).contains(&value.job_vms) {
            return Err(invalid("macOS job_vms must be 1 or 2"));
        }
        if !(MIN_BUILD_DISK_RESERVE_GIB..=BUILD_DISK_GIB).contains(&value.build_disk_reserve_gib) {
            return Err(invalid("macOS build_disk_reserve_gib must be 8 to 128"));
        }
        for path in [
            &value.image,
            &value.helper,
            &value.tools.cargo.path,
            &value.tools.rustc.path,
            &value.tools.bun.path,
            &value.tools.git.path,
        ] {
            if !path.is_absolute()
                || path.components().any(|p| {
                    !matches!(
                        p,
                        std::path::Component::RootDir | std::path::Component::Normal(_)
                    )
                })
            {
                return Err(invalid(
                    "macOS VM configuration requires normalized absolute paths",
                ));
            }
        }
        Ok(value)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Paths {
    pub clone: PathBuf,
    pub nonce: PathBuf,
    pub tree: PathBuf,
    pub cargo: PathBuf,
    pub prep: PathBuf,
    pub target_tmp: PathBuf,
    #[serde(default)]
    pub quarantine: PathBuf,
}
impl Paths {
    fn new(root: &Path, id: Uuid) -> Self {
        let tree = root.join("jobs").join(id.to_string());
        Self {
            clone: root.join("clones").join(id.to_string()),
            nonce: root.join("nonces").join(id.to_string()),
            cargo: tree.join("cargo-home"),
            tree,
            prep: root.join("prep").join(id.to_string()),
            target_tmp: root.join("targets").join(format!(".{id}.tmp")),
            quarantine: root.join("quarantine").join(id.to_string()),
        }
    }
    fn primary(&self) -> [&Path; 6] {
        [
            &self.clone,
            &self.nonce,
            &self.cargo,
            &self.tree,
            &self.prep,
            &self.target_tmp,
        ]
    }
    fn all(&self) -> [&Path; 7] {
        let p = self.primary();
        [p[0], p[1], p[2], p[3], p[4], p[5], &self.quarantine]
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Record {
    pub id: Uuid,
    pub workspace: String,
    pub paths: Paths,
    pub slot: Option<usize>,
    pub helper: Option<ProcessIdentity>,
    pub gate_open: bool,
    pub service: Option<ProcessIdentity>,
    pub stop_proven: bool,
    #[serde(default)]
    pub proof_version: u8,
    #[serde(default)]
    pub quarantined: bool,
    #[serde(default)]
    pub source_read_only: bool,
    /// Failed attempts to delete the job's files after its VM stopped.
    #[serde(default, skip_serializing_if = "no_failures")]
    pub cleanup_failures: u8,
}
impl Record {
    fn set_aside(&self) -> bool {
        self.quarantined && self.cleanup_failures >= MAX_CLEANUP_FAILURES
    }
}
fn no_failures(count: &u8) -> bool {
    *count == 0
}
pub(super) struct Owned {
    pub record: Record,
    pub slot: Option<File>,
    pub workspace_lock: Option<ScopedLock>,
    pub helper: Option<JobHelper>,
}
pub(super) struct Entry {
    pub owned: Mutex<Owned>,
    pub cancel: Cancellation,
    runner_interrupted: AtomicBool,
    pub active: AtomicBool,
    pub failed: AtomicBool,
    cleanup: Mutex<()>,
    /// True once the job's build disk is published. Held from publication's
    /// last cancellation check through its rename, and by every cancel.
    publication: Mutex<bool>,
    /// Set when the agent reports the command's exit or signal. The VM is
    /// stopped and the job's files are read only after that.
    pub command_ended: AtomicBool,
    /// The pipeline report from the agent's `Exit` frame.
    pub pipestatus: Mutex<Option<Vec<i32>>>,
    #[cfg(test)]
    pub output_blocked: AtomicBool,
}
impl Entry {
    fn new(record: Record, slot: Option<File>, active: bool) -> Self {
        Self {
            owned: Mutex::new(Owned {
                record,
                slot,
                workspace_lock: None,
                helper: None,
            }),
            cancel: Cancellation::default(),
            runner_interrupted: AtomicBool::new(false),
            active: AtomicBool::new(active),
            failed: AtomicBool::new(false),
            cleanup: Mutex::new(()),
            publication: Mutex::new(false),
            command_ended: AtomicBool::new(false),
            pipestatus: Mutex::new(None),
            #[cfg(test)]
            output_blocked: AtomicBool::new(false),
        }
    }
    pub fn check(&self) -> io::Result<()> {
        if self.cancel.0.load(Ordering::Acquire) {
            if self.runner_interrupted.load(Ordering::Relaxed) {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    VmInterruption::Macos,
                ))
            } else {
                Err(invalid("macOS job cancelled"))
            }
        } else {
            Ok(())
        }
    }
    /// Cancels the job. A cancel either lands before the build disk's
    /// publication commits, which then publishes nothing, or waits for it to
    /// finish; returns whether the disk was already published.
    pub fn cancel_job(&self, runner_requested: bool) -> bool {
        let published = self.publication.lock().unwrap();
        // A later stop request cannot claim an interruption already caused by
        // cleanup or loss of the execution owner.
        if runner_requested && !self.cancel.0.load(Ordering::Relaxed) {
            self.runner_interrupted.store(true, Ordering::Relaxed);
        }
        self.cancel.cancel();
        *published
    }
    /// Runs `commit`, the build disk's rename, unless the job is cancelled,
    /// with cancellation held off until it returns, and records success.
    pub fn publish(&self, commit: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let mut published = self.publication.lock().unwrap();
        self.check()?;
        commit()?;
        *published = true;
        Ok(())
    }
    #[cfg(test)]
    pub fn published(&self) -> bool {
        *self.publication.lock().unwrap()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Service {
    pub identity: ProcessIdentity,
    pub owned: bool,
}
/// Process observations are injectable. Numeric-PID signals are timestamp-checked,
/// not identity-atomic; retained child handles provide the stronger helper path.
pub(super) trait Host: Send + Sync {
    fn services(&self) -> io::Result<Vec<Service>>;
    fn alive(&self, process: ProcessIdentity) -> io::Result<bool>;
    fn kill(&self, process: ProcessIdentity) -> io::Result<()>;
    fn release_proven(&self, record: &Record) -> io::Result<bool>;
    fn stop_unrecorded(&self, _record: &Record) -> io::Result<()> {
        Ok(())
    }
    fn delete(&self, path: &Path) -> io::Result<()> {
        super::fs::remove_job(path)
    }
}
struct Native;
pub(super) const RELEASE_PROOF_VERSION: u8 = 2;
fn release_slot(owned: &mut Owned) -> io::Result<()> {
    if !owned.record.stop_proven
        || owned.record.proof_version != RELEASE_PROOF_VERSION
        || owned.record.slot.is_some()
    {
        return Err(invalid(
            "slot release requires a persisted stop proof and cleared reservation",
        ));
    }
    if let Some(slot) = &owned.slot {
        super::unlock_file(slot)?;
    }
    owned.slot.take();
    Ok(())
}
fn release_after_gate(
    record: &Record,
    scan: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    if !record.gate_open {
        return Ok(true);
    }
    scan()
}
/// Darwin has no pidfd signal API. Recheck immediately before the numeric-PID
/// signal, but an exit/reuse between that check and kill remains possible.
/// Only retained, unreaped direct children have identity-bound termination.
fn signal_if_current(
    process: ProcessIdentity,
    mut current: impl FnMut() -> io::Result<bool>,
    signal: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if !current()? {
        return Ok(());
    }
    if !current()? {
        tracing::debug!(
            pid = process.pid,
            "process changed before signal; not signalling"
        );
        return Ok(());
    }
    signal()
}
/// Parses one `ps -o pid=,uid=,comm=` row and returns its pid and uid when the
/// process is Virtualization.framework's VM service. macOS prints some system
/// accounts' uids as negative numbers (nobody is -2), so the uid is signed; no
/// such uid is ever the runner's own.
#[cfg(any(target_os = "macos", test))]
fn vm_service_row(line: &str) -> io::Result<Option<(i32, i64)>> {
    let mut fields = line.split_whitespace();
    let pid = fields
        .next()
        .ok_or_else(|| invalid("missing process pid"))?
        .parse()
        .map_err(invalid)?;
    let uid = fields
        .next()
        .ok_or_else(|| invalid("missing process uid"))?
        .parse()
        .map_err(invalid)?;
    let vm = fields.collect::<Vec<_>>().join(" ").rsplit('/').next()
        == Some("com.apple.Virtualization.VirtualMachine");
    Ok(vm.then_some((pid, uid)))
}
impl Host for Native {
    fn services(&self) -> io::Result<Vec<Service>> {
        #[cfg(target_os = "macos")]
        {
            let output = std::process::Command::new("/bin/ps")
                .args(["-wwaxo", "pid=,uid=,comm="])
                .env_clear()
                .output()?;
            if !output.status.success() {
                return Err(invalid("cannot enumerate VirtualMachine service processes"));
            }
            let text = std::str::from_utf8(&output.stdout).map_err(invalid)?;
            let mut services = Vec::new();
            for line in text.lines() {
                if let Some((pid, uid)) = vm_service_row(line)? {
                    match motor_macvm::process_identity(pid) {
                        Ok(identity) => services.push(Service {
                            identity,
                            owned: uid == i64::from(unsafe { libc::geteuid() }),
                        }),
                        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            Ok(services)
        }
        #[cfg(not(target_os = "macos"))]
        Err(invalid("VirtualMachine observation requires macOS"))
    }
    fn alive(&self, process: ProcessIdentity) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        return motor_macvm::process::identity_alive(process);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = process;
            Err(invalid("VM process identity requires macOS"))
        }
    }
    fn kill(&self, process: ProcessIdentity) -> io::Result<()> {
        signal_if_current(
            process,
            || self.alive(process),
            || {
                if unsafe { libc::kill(process.pid, libc::SIGKILL) } != 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::ESRCH) {
                        return Err(e);
                    }
                }
                Ok(())
            },
        )
    }
    fn release_proven(&self, record: &Record) -> io::Result<bool> {
        release_after_gate(record, || {
            #[cfg(target_os = "macos")]
            {
                motor_macvm::process::release_proven(
                    record.service,
                    &record.paths.clone,
                    &record.paths.nonce,
                )
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err(invalid("VM disk-holder inspection requires macOS"))
            }
        })
    }
    fn stop_unrecorded(&self, record: &Record) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        for process in motor_macvm::process::disk_services(&record.paths.clone)? {
            self.kill(process)?;
        }
        let _ = record;
        Ok(())
    }
}

pub(crate) struct Runtime {
    pub(super) jobs: Mutex<BTreeMap<Uuid, Arc<Entry>>>,
    pub(super) host: Arc<dyn Host>,
    cancelled: Mutex<std::collections::BTreeSet<Uuid>>,
    // Cleanup can remove the tree and its entry before terminal publication.
    // Keep completed scans separately until the engine consumes them.
    changes: Mutex<BTreeMap<Uuid, Vec<String>>>,
    returns: Mutex<BTreeMap<Uuid, crate::return_paths::Collection>>,
    #[cfg(test)]
    pub(super) workspace_reads: Mutex<Vec<(Uuid, &'static str)>>,
    runner_lock: Mutex<Option<ScopedLock>>,
    /// How long the helper may take to stop the VM before it is killed.
    grace: Duration,
    /// The limit for the whole stop, including the proof that it worked.
    stop_timeout: Duration,
    /// Replaces `stop_timeout` for a job that ended by itself.
    orderly_timeout: Duration,
}
impl Default for Runtime {
    fn default() -> Self {
        Self {
            jobs: Mutex::new(BTreeMap::new()),
            host: Arc::new(Native),
            cancelled: Mutex::default(),
            changes: Mutex::default(),
            returns: Mutex::default(),
            #[cfg(test)]
            workspace_reads: Mutex::default(),
            runner_lock: Mutex::default(),
            grace: Duration::from_millis(600),
            stop_timeout: Duration::from_millis(1400),
            orderly_timeout: Duration::from_secs(15),
        }
    }
}
impl Runtime {
    fn record_path(root: &Path, id: Uuid) -> PathBuf {
        root.join("macvm-records").join(format!("{id}.json"))
    }
    pub(super) fn save(root: &Path, record: &Record) -> io::Result<()> {
        atomic_json(&Self::record_path(root, record.id), record)
    }
    pub(super) fn begin(&self, root: &Path, id: Uuid, workspace: &str) -> io::Result<Arc<Entry>> {
        for name in [
            "macvm-records",
            "clones",
            "nonces",
            "targets",
            "macvm-locks",
        ] {
            Dir::open(&root.join(name), true)?;
        }
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "job identifier still owns resources; never reuse a quarantined inventory",
            ));
        }
        let record = Record {
            id,
            workspace: workspace.into(),
            paths: Paths::new(root, id),
            slot: None,
            helper: None,
            gate_open: false,
            service: None,
            stop_proven: false,
            proof_version: RELEASE_PROOF_VERSION,
            quarantined: false,
            source_read_only: false,
            cleanup_failures: 0,
        };
        // This durable inventory precedes staging, including the first job directory.
        Self::save(root, &record)?;
        let entry = Arc::new(Entry::new(record, None, true));
        if self.cancelled.lock().unwrap().contains(&id) {
            entry.cancel.cancel();
        }
        jobs.insert(id, entry.clone());
        Ok(entry)
    }
    pub(super) fn entry(&self, id: Uuid) -> Option<Arc<Entry>> {
        self.jobs.lock().unwrap().get(&id).cloned()
    }
    pub fn cancel(&self, id: Uuid) {
        self.cancelled.lock().unwrap().insert(id);
        if let Some(entry) = self.entry(id) {
            if entry.cancel_job(true) {
                tracing::info!(job_id = %id, "cancel arrived after the build disk was published");
            }
        }
    }
    pub fn interrupt(&self, id: Uuid) {
        if let Some(entry) = self.entry(id) {
            self.cancelled.lock().unwrap().insert(id);
            entry.cancel_job(true);
        }
    }
    pub fn cancelled(&self, id: Uuid) -> bool {
        self.cancelled.lock().unwrap().contains(&id)
    }
    pub(super) fn record_changes(&self, id: Uuid, changes: Vec<String>) {
        self.changes.lock().unwrap().insert(id, changes);
    }
    pub(super) fn take_changes(&self, id: Uuid) -> Option<Vec<String>> {
        self.changes.lock().unwrap().remove(&id)
    }
    pub(super) fn record_returns(&self, id: Uuid, returns: crate::return_paths::Collection) {
        self.returns.lock().unwrap().insert(id, returns);
    }
    pub(crate) fn take_returns(&self, id: Uuid) -> Option<crate::return_paths::Collection> {
        self.returns.lock().unwrap().remove(&id)
    }
    pub fn prune_finished(&self, live: &std::collections::BTreeSet<Uuid>) {
        self.cancelled
            .lock()
            .unwrap()
            .retain(|id| live.contains(id));
        self.changes
            .lock()
            .unwrap()
            .retain(|id, _| live.contains(id));
        self.returns
            .lock()
            .unwrap()
            .retain(|id, _| live.contains(id));
    }
    pub fn cleanup_pending(&self, id: Uuid) -> bool {
        self.entry(id).is_some_and(|e| {
            !e.active.load(Ordering::Acquire) && !e.owned.lock().unwrap().record.quarantined
        })
    }
    pub fn workspace_busy(&self, workspace: &str, except: Uuid) -> bool {
        self.jobs.lock().unwrap().iter().any(|(id, e)| {
            let owned = e.owned.lock().unwrap();
            *id != except
                && !owned.record.quarantined
                && owned.record.workspace.eq_ignore_ascii_case(workspace)
        })
    }
    pub fn degraded(&self) -> bool {
        self.jobs
            .lock()
            .unwrap()
            .values()
            .any(|e| e.failed.load(Ordering::Acquire))
    }
    pub(super) fn workspace(&self, root: &Path, entry: &Entry) -> io::Result<()> {
        let workspace = entry.owned.lock().unwrap().record.workspace.clone();
        let file = control(entry.cancel.clone()).lock(
            &root
                .join("macvm-locks")
                .join(format!("workspace-{}.lock", key(&workspace))),
        )?;
        entry.owned.lock().unwrap().workspace_lock = Some(file);
        Ok(())
    }
    pub(crate) fn reserved_job_ids(&self) -> impl Iterator<Item = Uuid> {
        let jobs: Vec<_> = self.jobs.lock().unwrap().values().cloned().collect();
        jobs.into_iter().filter_map(|entry| {
            let record = &entry.owned.lock().unwrap().record;
            record.slot.map(|_| record.id)
        })
    }
    // Both callers hold admission.lock, so no new slot can be reserved while
    // eviction measures the existing disks and reclaims space for free slots.
    fn evict_for_slots(&self, config: &Config, mirrors: PathBuf) -> io::Result<u64> {
        let vm = vm_config(config)?;
        let jobs: Vec<_> = self.jobs.lock().unwrap().values().cloned().collect();
        let mut free_slots = vm.job_vms;
        let mut committed_growth = 0;
        for entry in jobs {
            let record = entry.owned.lock().unwrap().record.clone();
            if record.slot.is_some() {
                free_slots = free_slots.saturating_sub(1);
                committed_growth +=
                    remaining_build_disk_growth(&record, vm.build_disk_reserve_bytes());
            }
        }
        evict_to_target(
            config,
            mirrors,
            eviction_target(vm, free_slots),
            committed_growth,
        )
    }
    pub(super) fn admit_with_disk_budget(
        &self,
        config: &Config,
        entry: &Entry,
        mirrors: &Path,
    ) -> io::Result<bool> {
        let root = &config.state_root;
        let limit = vm_config(config)?.job_vms as usize;
        let _admission =
            control(entry.cancel.clone()).lock(&root.join("macvm-locks/admission.lock"))?;
        let jobs: Vec<_> = self.jobs.lock().unwrap().values().cloned().collect();
        let mut in_use = 0;
        let mut recorded = Vec::new();
        for e in jobs {
            let owned = e.owned.lock().unwrap();
            in_use += usize::from(owned.record.slot.is_some());
            recorded.extend(owned.record.service);
        }
        in_use += self
            .host
            .services()?
            .iter()
            .filter(|s| !recorded.contains(&s.identity))
            .count();
        if in_use >= limit {
            return Ok(false);
        }
        // Staging or other jobs may have used space since the Run request was admitted.
        self.evict_for_slots(config, mirrors.to_path_buf())?;
        for slot in 0..limit {
            let file = lock_file(&root.join("macvm-locks").join(format!("slot-{slot}.lock")))?;
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => {
                    let mut owned = entry.owned.lock().unwrap();
                    owned.slot = Some(file);
                    owned.record.slot = Some(slot);
                    Self::save(root, &owned.record)?;
                    return Ok(true);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }
    fn unrecorded_owned(&self) -> io::Result<bool> {
        let jobs: Vec<_> = self.jobs.lock().unwrap().values().cloned().collect();
        let recorded: Vec<_> = jobs
            .iter()
            .filter(|e| e.active.load(Ordering::Acquire))
            .filter_map(|e| e.owned.lock().unwrap().record.service)
            .collect();
        Ok(self
            .host
            .services()?
            .iter()
            .any(|s| s.owned && !recorded.contains(&s.identity)))
    }
    pub(super) fn stop(&self, root: &Path, entry: &Entry) -> io::Result<()> {
        self.stop_logged(root, entry, false)
    }
    /// Stops the VM of a job whose command ended. Its returned files and build
    /// disk are lost unless the stop is proven, and a busy host can take longer
    /// than the short limit, so this waits longer. A cancel ends that patience.
    pub(super) fn stop_after_job(&self, root: &Path, entry: &Entry) -> io::Result<()> {
        self.stop_logged(root, entry, true)
    }
    fn stop_logged(&self, root: &Path, entry: &Entry, orderly: bool) -> io::Result<()> {
        let id = {
            let owned = entry.owned.lock().unwrap();
            if owned.record.stop_proven && owned.record.proof_version == RELEASE_PROOF_VERSION {
                return Ok(());
            }
            owned.record.id
        };
        let started = Instant::now();
        let result = self.stop_within(root, entry, orderly);
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match &result {
            Ok(()) => tracing::info!(job_id = %id, orderly, elapsed_ms, "macOS VM stopped"),
            Err(error) => {
                tracing::warn!(job_id = %id, orderly, elapsed_ms, %error, "macOS VM stop not proven")
            }
        }
        result
    }
    fn stop_within(&self, root: &Path, entry: &Entry, orderly: bool) -> io::Result<()> {
        let started = Instant::now();
        let patient = || orderly && !entry.cancel.0.load(Ordering::Acquire);
        // Time kept back from the helper's grace to kill it and check the disks.
        let proof_time = self.stop_timeout.saturating_sub(self.grace);
        let record = {
            let mut owned = entry.owned.lock().unwrap();
            owned.record.stop_proven = false;
            if let Some(helper) = owned.helper.as_mut() {
                helper.close_gate();
            }
            owned.record.clone()
        };
        let helper_alive = || -> io::Result<bool> {
            let mut owned = entry.owned.lock().unwrap();
            if let Some(helper) = owned.helper.as_mut() {
                return Ok(helper.child.try_wait()?.is_none());
            }
            record
                .helper
                .map(|process| self.host.alive(process))
                .transpose()
                .map(|alive| alive.unwrap_or(false))
        };
        // Each step names itself in its error, so a stop that cannot be proven
        // says which check failed instead of a bare OS error.
        let step = |name: &'static str| {
            move |e: io::Error| io::Error::new(e.kind(), format!("{name}: {e}"))
        };
        while helper_alive().map_err(step("helper liveness"))?
            && started.elapsed()
                < if patient() {
                    self.orderly_timeout.saturating_sub(proof_time)
                } else {
                    self.grace
                }
        {
            std::thread::park_timeout(Duration::from_millis(5));
        }
        let mut proving = Instant::now();
        if helper_alive().map_err(step("helper liveness"))? {
            let mut owned = entry.owned.lock().unwrap();
            if let Some(helper) = owned.helper.as_mut() {
                helper.child.kill().map_err(step("helper kill"))?;
            } else if let Some(process) = record.helper {
                self.host
                    .kill(process)
                    .map_err(step("recorded helper kill"))?;
            }
        }
        if let Some(service) = record.service {
            self.host.kill(service).map_err(step("service kill"))?;
        }
        loop {
            if !helper_alive().map_err(step("helper liveness"))? {
                if record.gate_open {
                    self.host
                        .stop_unrecorded(&record)
                        .map_err(step("unrecorded service stop"))?;
                }
                let mut service_alive = false;
                if let Some(service) = record.service {
                    service_alive = self.host.alive(service).map_err(step("service liveness"))?;
                }
                // The scan is mandatory even when no service identity was ever
                // reported. A process with another name can still hold the disks.
                let released = self
                    .host
                    .release_proven(&record)
                    .map_err(step("disk release scan"))?;
                let unrecorded = record.gate_open
                    && record.service.is_none()
                    && self
                        .unrecorded_owned()
                        .map_err(step("unrecorded service scan"))?;
                if !service_alive && released && !unrecorded {
                    break;
                }
            }
            if patient() {
                proving = Instant::now();
                if started.elapsed() >= self.orderly_timeout {
                    return Err(invalid("macOS VM stop or disk release is unproven"));
                }
            } else if started.elapsed() >= self.stop_timeout && proving.elapsed() >= proof_time {
                return Err(invalid("macOS VM stop or disk release is unproven"));
            }
            std::thread::park_timeout(Duration::from_millis(5));
        }
        let mut owned = entry.owned.lock().unwrap();
        // The change scan and returned-file collector trust the in-memory flag.
        // A failed proof save must keep them from reading even a stopped VM's share.
        let mut proven = owned.record.clone();
        proven.stop_proven = true;
        proven.proof_version = RELEASE_PROOF_VERSION;
        Self::save(root, &proven)?;
        owned.record = proven;
        Ok(())
    }
    pub(crate) fn source_read_only(&self, id: Uuid) -> bool {
        self.entry(id)
            .is_some_and(|entry| entry.owned.lock().unwrap().record.source_read_only)
    }

    pub(super) fn record_sealed(
        &self,
        root: &Path,
        entry: &Entry,
        plan: &super::source_seal::Plan,
    ) -> io::Result<()> {
        let mut owned = entry.owned.lock().unwrap();
        if owned.record.gate_open
            || owned.helper.is_some()
            || owned.record.paths != Paths::new(root, owned.record.id)
        {
            return Err(invalid("source seal must precede helper exposure"));
        }
        super::source_seal::before_exposure(&super::source_seal::path(root, owned.record.id))?;
        let mut sealed = owned.record.clone();
        sealed.source_read_only = plan.source_read_only();
        let unprotected = plan.unprotected();
        if !unprotected.is_empty() {
            tracing::warn!(job_id = %sealed.id, unprotected_count = unprotected.len(),
                first_paths = ?&unprotected[..unprotected.len().min(5)],
                "macOS tracked source files left unprotected; source_read_only is false");
        }
        Self::save(root, &sealed)?;
        owned.record = sealed;
        Ok(())
    }

    pub(super) fn unseal(&self, root: &Path, entry: &Entry) -> io::Result<()> {
        let record = entry.owned.lock().unwrap().record.clone();
        if record.paths != Paths::new(root, record.id)
            || !record.stop_proven
            || record.proof_version != RELEASE_PROOF_VERSION
        {
            return Err(invalid("source unseal requires a durable VM stop proof"));
        }
        let journal = super::source_seal::path(root, record.id);
        if record.source_read_only {
            super::source_seal::require_complete(&journal)?;
        }
        super::source_seal::unseal(
            &journal,
            &[
                &record.paths.tree,
                &record.paths.target_tmp,
                &record.paths.quarantine,
            ],
        )
    }

    pub(super) fn cleanup(&self, root: &Path, entry: &Entry) -> io::Result<()> {
        let record = entry.owned.lock().unwrap().record.clone();
        if record.paths != Paths::new(root, record.id) {
            return Err(invalid("macOS record paths do not match job identity"));
        }
        self.stop(root, entry)?;
        {
            let mut owned = entry.owned.lock().unwrap();
            owned.record.slot = None;
            Self::save(root, &owned.record)?;
            release_slot(&mut owned)?;
        }
        self.unseal(root, entry)?;
        for path in record.paths.all() {
            self.host.delete(path)?;
        }
        remove(&Self::record_path(root, record.id))?;
        File::open(root.join("macvm-records"))?.sync_all()?;
        // Keep the cleared seal journal until ownership removal is durable. A
        // restart can then finish forgetting an orphaned clear marker safely.
        super::source_seal::forget(&super::source_seal::path(root, record.id))?;
        {
            let mut owned = entry.owned.lock().unwrap();
            owned.workspace_lock.take();
        }
        self.jobs.lock().unwrap().remove(&record.id);
        Ok(())
    }
    pub(super) fn finish(&self, root: &Path, entry: &Entry) {
        let Ok(_cleanup) = entry.cleanup.try_lock() else {
            return;
        };
        // A retry can hold the entry after another cleanup removed its record.
        // Check registration under the cleanup claim before writing anything.
        let id = entry.owned.lock().unwrap().record.id;
        if !self
            .entry(id)
            .is_some_and(|registered| std::ptr::eq(registered.as_ref(), entry))
        {
            return;
        }
        entry.active.store(false, Ordering::Release);
        if let Err(error) = self.cleanup(root, entry) {
            let stopped = {
                let owned = entry.owned.lock().unwrap();
                owned.record.stop_proven
                    && owned.record.proof_version == RELEASE_PROOF_VERSION
                    && owned.record.paths == Paths::new(root, owned.record.id)
            };
            if stopped {
                if let Err(quarantine_error) = self.quarantine(root, entry) {
                    tracing::warn!(%quarantine_error,"stopped job quarantine relocation incomplete; inventory retained");
                }
                let (before, record) = {
                    let mut owned = entry.owned.lock().unwrap();
                    let before = owned.record.set_aside();
                    owned.record.cleanup_failures = owned.record.cleanup_failures.saturating_add(1);
                    if let Err(save_error) = Self::save(root, &owned.record) {
                        tracing::warn!(job_id = %id, %save_error, "cannot record a failed macOS cleanup");
                    }
                    (before, owned.record.clone())
                };
                if record.set_aside() {
                    if !before {
                        tracing::warn!(job_id = %id, %error, attempts = record.cleanup_failures, path = %record.paths.quarantine.display(),
                            "macOS job files could not be deleted and are set aside; delete the folder by hand, the runner tries again only when it restarts");
                    }
                    entry.failed.store(false, Ordering::Release);
                    return;
                }
            }
            entry.failed.store(true, Ordering::Release);
            tracing::warn!(%error, stopped, "macOS cleanup failed; record retained, VM slots retained only for unproven stops");
        }
    }
    fn quarantine(&self, root: &Path, entry: &Entry) -> io::Result<()> {
        let record = {
            let mut owned = entry.owned.lock().unwrap();
            owned.record.quarantined = true;
            owned.record.slot = None;
            Self::save(root, &owned.record)?;
            release_slot(&mut owned)?;
            owned.workspace_lock.take();
            owned.record.clone()
        };
        let destination = Dir::open(&record.paths.quarantine, true)?;
        for (index, path) in record.paths.primary().iter().enumerate() {
            let parent = match Dir::open(path.parent().unwrap(), false) {
                Ok(parent) => parent,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if parent.contains(path.file_name().unwrap())? {
                parent.move_to(
                    path.file_name().unwrap(),
                    &destination,
                    index.to_string().as_ref(),
                )?;
            }
        }
        Ok(())
    }
    pub fn retry_cleanups(&self, config: &Config) {
        let entries: Vec<_> = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|e| {
                !e.active.load(Ordering::Acquire) && !e.owned.lock().unwrap().record.set_aside()
            })
            .cloned()
            .collect();
        for entry in entries {
            self.finish(&config.state_root, &entry);
        }
    }
    pub fn recover(&self, root: &Path) -> io::Result<()> {
        let mut runner_lock = self.runner_lock.lock().unwrap();
        if runner_lock.is_none() {
            let file = lock_file(&root.join("macvm-locks/runner.lock"))?;
            *runner_lock = Some(
                ScopedLock::try_exclusive(file)
                    .map_err(|e| invalid(format!("macOS state root is already served: {e}")))?,
            );
        }
        drop(runner_lock);
        let records = Dir::open(&root.join("macvm-records"), true)?;
        Dir::open(&root.join("macvm-locks"), true)?;
        for name in records.names()? {
            let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
                continue;
            };
            if Uuid::parse_str(stem).is_err() {
                continue;
            }
            let mut record: Record = match records
                .file(&name, false)
                .and_then(|file| serde_json::from_reader(file).map_err(invalid))
            {
                Ok(record) => record,
                Err(error) => {
                    tracing::warn!(?name,%error,"ignoring unreadable stray macOS record file");
                    continue;
                }
            };
            if record.paths.quarantine.as_os_str().is_empty() {
                record.paths.quarantine = Paths::new(root, record.id).quarantine;
            }
            if name != format!("{}.json", record.id).as_str() {
                tracing::warn!(?name, "ignoring misnamed stray macOS ownership record");
                continue;
            }
            if record.paths != Paths::new(root, record.id)
                || record.slot.is_some_and(|s| s >= MAX_JOB_VMS as usize)
            {
                return Err(invalid("invalid macOS ownership record"));
            }
            super::mapped(&record.workspace)?;
            if record.stop_proven && record.proof_version == RELEASE_PROOF_VERSION {
                record.slot = None;
                Self::save(root, &record)?;
            } else if record.gate_open && record.slot.is_none() {
                return Err(invalid("unproven opened gate has no recorded VM slot"));
            }
            let slot = record
                .slot
                .map(|s| lock_file(&root.join("macvm-locks").join(format!("slot-{s}.lock"))))
                .transpose()?;
            // A surviving helper can still hold this lock. The record reserves
            // the slot even until recovery has killed and reaped that helper.
            if let Some(file) = &slot {
                let _ = fs2::FileExt::try_lock_exclusive(file);
            }
            let id = record.id;
            self.jobs
                .lock()
                .unwrap()
                .insert(id, Arc::new(Entry::new(record, slot, false)));
        }
        let entries: Vec<_> = self.jobs.lock().unwrap().values().cloned().collect();
        for entry in entries {
            self.finish(root, &entry);
        }
        self.recover_cleared_seals(root)?;
        Ok(())
    }

    fn recover_cleared_seals(&self, root: &Path) -> io::Result<()> {
        let seals = match Dir::open(&root.join("seals"), false) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for name in seals.names()? {
            let Some(id) = name
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| Uuid::parse_str(n).ok())
            else {
                continue;
            };
            if self.entry(id).is_some() {
                continue;
            }
            // Only the crash window after durable ownership removal can leave
            // an orphan: every resource must be absent and the clear marker valid.
            for path in Paths::new(root, id).all() {
                match std::fs::symlink_metadata(path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                    Ok(_) => return Err(invalid("orphaned source seal still owns resources")),
                }
            }
            super::source_seal::forget(&root.join("seals").join(name))?;
        }
        Ok(())
    }
}
pub(super) fn key(workspace: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(workspace.to_ascii_lowercase().as_bytes())
    )
}
/// File name of a checkout's kept build disk in `targets/`.
pub(super) fn image(workspace: &str) -> String {
    format!("{}.img", key(workspace))
}

fn key_note(key: &str) -> String {
    format!("{key}.workspace-key.json")
}

pub(super) fn workspace_key_note(workspace: &str) -> String {
    key_note(&key(workspace))
}

pub(crate) fn warm_disks(config: &Config) -> io::Result<Vec<(u64, String)>> {
    let targets = match Dir::open(&config.state_root.join("targets"), false) {
        Ok(targets) => targets,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(build_stores(&targets)?
        .into_iter()
        .filter(|store| !store.legacy)
        .filter_map(|store| {
            let note = targets.file(key_note(&store.key).as_ref(), false).ok()?;
            let hash = serde_json::from_reader(note).ok()?;
            // Use the image's publication time, which also supplies eviction recency.
            let (secs, nanos) = store.modified;
            let used_ns = (secs as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(nanos as u64);
            Some((used_ns, hash))
        })
        .collect())
}

/// One checkout's kept build store in `targets/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BuildStore {
    pub name: String,
    /// The checkout's key, which names its workspace lock.
    pub key: String,
    /// A build folder kept before build disks existed. No job reads one again;
    /// each is deleted after its checkout's first build disk is published.
    pub legacy: bool,
    /// Last modification as (seconds, nanoseconds). Publication stamps a
    /// build disk, so this is when its checkout last finished a job.
    pub modified: (i64, i64),
    /// Bytes the store's file occupies on the host disk. An image's apparent
    /// size is always the fixed build-disk size and says nothing about cost.
    /// Legacy folders are not measured and count as zero.
    pub allocated: u64,
}

/// Lists build disks (`<key>.img`) and legacy build folders (`<key>`),
/// ignoring everything else in `targets/`, such as source-time histories.
pub(super) fn build_stores(targets: &Dir) -> io::Result<Vec<BuildStore>> {
    let hex = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let mut stores = Vec::new();
    for name in targets.names()? {
        let Some(name) = name.to_str() else {
            continue;
        };
        let (key, legacy) = match name.strip_suffix(".img") {
            Some(key) if hex(key) => (key, false),
            None if hex(name) => (name, true),
            _ => continue,
        };
        let stat = match targets.stat(name.as_ref()) {
            Ok(stat) => stat,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let kind = stat.st_mode & libc::S_IFMT;
        if kind != if legacy { libc::S_IFDIR } else { libc::S_IFREG } {
            continue;
        }
        stores.push(BuildStore {
            name: name.into(),
            key: key.into(),
            legacy,
            #[allow(clippy::unnecessary_cast)]
            modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
            allocated: if legacy {
                0
            } else {
                u64::try_from(stat.st_blocks).unwrap_or(0) * 512
            },
        });
    }
    Ok(stores)
}

/// Legacy folders go first, since no job will read them again. Build disks
/// follow least recently used first; between disks last used at the same
/// moment, the one holding more host disk goes first.
pub(super) fn eviction_order(mut stores: Vec<BuildStore>) -> Vec<BuildStore> {
    stores.sort_by(|a, b| {
        b.legacy
            .cmp(&a.legacy)
            .then(a.modified.cmp(&b.modified))
            .then(b.allocated.cmp(&a.allocated))
            .then_with(|| a.name.cmp(&b.name))
    });
    stores
}
pub(super) fn control(cancel: Cancellation) -> Control {
    Control {
        cancel,
        deadline: Instant::now() + PREP_TIMEOUT,
    }
}
fn lock_file(path: &Path) -> io::Result<File> {
    let dir = Dir::open(path.parent().ok_or_else(|| invalid("lock parent"))?, true)?;
    match dir.file(path.file_name().unwrap(), true) {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            dir.file(path.file_name().unwrap(), false)
        }
        Err(e) => Err(e),
    }
}

fn vm_config(config: &Config) -> io::Result<&VmConfig> {
    config
        .macos
        .as_deref()
        .ok_or_else(|| invalid("missing macOS VM config"))
}

fn remaining_build_disk_growth(record: &Record, reserve: u64) -> u64 {
    if record.stop_proven && record.proof_version == RELEASE_PROOF_VERSION {
        return 0;
    }
    // A reserved slot may not have a build disk yet. Budget the whole reserve
    // unless the writable job clone (not the kept image) has allocated space.
    // On APFS, that allocation can include blocks shared with the kept image.
    // Overwriting those blocks can use more host space than this budget counts.
    let allocated = Dir::open(&record.paths.clone, false)
        .and_then(|clone| clone.stat(BUILD_DISK.as_ref()))
        .ok()
        .filter(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFREG)
        .map_or(0, |stat| {
            u64::try_from(stat.st_blocks)
                .unwrap_or(0)
                .saturating_mul(512)
        });
    reserve.saturating_sub(allocated)
}

pub(crate) fn evict(
    config: &Config,
    mirrors: PathBuf,
) -> io::Result<Option<motor_protocol::RunnerDiskFull>> {
    let _admission = control(Cancellation::default())
        .lock(&config.state_root.join("macvm-locks/admission.lock"))?;
    let free = config.macos_runtime.evict_for_slots(config, mirrors)?;
    Ok(
        (free < DISK_FLOOR_BYTES).then_some(motor_protocol::RunnerDiskFull {
            free_bytes: free,
            floor_bytes: DISK_FLOOR_BYTES,
        }),
    )
}

fn evict_to_target(
    config: &Config,
    mirrors: PathBuf,
    target: u64,
    committed_growth: u64,
) -> io::Result<u64> {
    let root = &config.state_root;
    let probe = || (config.free_space_probe)(root);
    let goal = target + committed_growth;
    if probe()? < goal {
        let staging = staging(config, mirrors)?;
        let mut candidates = Vec::new();
        fn canonical(
            path: &Path,
            logical: &str,
            candidates: &mut Vec<(PathBuf, String)>,
        ) -> io::Result<()> {
            let dir = match Dir::open(path, false) {
                Ok(dir) => dir,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            };
            if dir.contains(".git".as_ref())? {
                candidates.push((path.to_path_buf(), logical.into()));
                return Ok(());
            }
            for name in dir.names()? {
                if dir.kind(&name)? == libc::S_IFDIR {
                    let name = name
                        .to_str()
                        .ok_or_else(|| invalid("non-UTF8 canonical path"))?;
                    canonical(&path.join(name), &format!("{logical}/{name}"), candidates)?;
                }
            }
            Ok(())
        }
        canonical(&root.join("canonical"), "", &mut candidates)?;
        for (path, logical) in candidates {
            if probe()? >= goal {
                break;
            }
            let lock = lock_file(&staging.path_lock(&logical))?;
            if let Ok(_lock) = ScopedLock::try_exclusive(lock) {
                remove(&path)?;
            }
        }
        if let Ok(targets) = Dir::open(&root.join("targets"), false) {
            for store in eviction_order(build_stores(&targets)?) {
                if probe()? >= goal {
                    break;
                }
                // A running job holds its checkout's lock for its whole life,
                // including while it clones the image in and renames it back.
                let lock = lock_file(
                    &root
                        .join("macvm-locks")
                        .join(format!("workspace-{}.lock", store.key)),
                )?;
                if let Ok(_lock) = ScopedLock::try_exclusive(lock) {
                    targets.remove(store.name.as_ref())?;
                    if !store.legacy {
                        targets.remove(key_note(&store.key).as_ref())?;
                    }
                    tracing::info!(
                        name = store.name,
                        legacy = store.legacy,
                        allocated_bytes = store.allocated,
                        "evicted macOS build store"
                    );
                }
            }
        }
        if probe()? < goal {
            let lock = lock_file(&root.join("prep.lock"))?;
            if let Ok(_lock) = ScopedLock::try_exclusive(lock) {
                let state = Dir::open(root, false)?;
                state.remove("prep-cargo".as_ref())?;
                state.remove("prep-bun".as_ref())?;
            }
        }
    }
    let free = probe()?;
    if free < goal {
        tracing::warn!(
            free_bytes = free,
            committed_growth_bytes = committed_growth,
            target_free_bytes = goal,
            "macOS eviction could not reserve space for build disks"
        );
    }
    Ok(free)
}
pub(super) fn remove(path: &Path) -> io::Result<()> {
    match Dir::open(
        path.parent().ok_or_else(|| invalid("remove parent"))?,
        false,
    ) {
        Ok(dir) => dir.remove(path.file_name().ok_or_else(|| invalid("remove name"))?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
pub(super) fn staging(config: &Config, mirrors: PathBuf) -> io::Result<Staging> {
    Staging::new(
        config.state_root.clone(),
        // The engine's state directory, where it keeps Git dependency mirrors.
        config.state_dir(),
        mirrors,
        config
            .macos
            .as_ref()
            .ok_or_else(|| invalid("missing macOS config"))?
            .tools
            .clone(),
    )
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
