use super::{
    fs::Dir,
    lifecycle::{self, Entry, Runtime},
    Prepared as Staged,
};
use crate::{
    backend::{self, Backend, Execution, ExecutionOutcome, Launch, Prepared, Setup},
    engine::Config,
    platform,
    storage::{invalid, Job},
    workspace::Trees,
};
use motor_macvm::{HelperReport, JobVmConfig, JobVmRequest, ShareLocation};
use motor_winagent::{Frame, Peer, Profile, Protocol, Stream};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

// Boots on a busy host with a USB state disk can take up to about three minutes.
const BOOT_HELLO_TIMEOUT: Duration = Duration::from_secs(300);

struct SetupPhase {
    job_id: Uuid,
    name: &'static str,
    started: Instant,
    success: bool,
}

impl SetupPhase {
    fn new(job_id: Uuid, name: &'static str) -> Self {
        Self {
            job_id,
            name,
            started: Instant::now(),
            success: false,
        }
    }

    fn step<T>(&self, operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        operation().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "macOS setup phase {} failed after {} ms: {error}",
                    self.name,
                    self.started.elapsed().as_millis()
                ),
            )
        })
    }

    fn run<T>(mut self, operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let result = self.step(operation);
        self.success = result.is_ok();
        result
    }
}

impl Drop for SetupPhase {
    fn drop(&mut self) {
        tracing::info!(job_id = %self.job_id, phase = self.name,
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            success = self.success, "macOS setup phase finished");
    }
}

// Carry the boot timer across helper launch and the I/O worker handoff.
struct VmBoot {
    nonce: String,
    phase: SetupPhase,
}

pub(crate) struct MacosBackend;
impl Backend for MacosBackend {
    fn validate(&self, _config: &Config) -> io::Result<()> {
        if !cfg!(target_os = "macos") && !cfg!(test) {
            return Err(invalid("macos-vm requires a native macOS host"));
        }
        #[cfg(target_os = "macos")]
        {
            let motor = unsafe { libc::getpwnam(c"motor".as_ptr()) };
            if motor.is_null()
                || unsafe { (*motor).pw_uid != libc::geteuid() || (*motor).pw_uid == 0 }
            {
                return Err(invalid(
                    "macos-vm requires the dedicated non-root motor account",
                ));
            }
        }
        Ok(())
    }
    fn initialize(&self, _config: &Config) -> io::Result<()> {
        Ok(())
    }
    fn materialize(&self, config: &Config, trees: &Trees, setup: &Setup) -> io::Result<Prepared> {
        let entry = config.macos_runtime.begin(
            &config.state_root,
            setup.id,
            &setup.request.workspace_key,
        )?;
        let result = prepare(config, trees, setup, entry.clone());
        if result.is_err() {
            config.macos_runtime.finish(&config.state_root, &entry);
        }
        result
    }
    fn launch(
        &self,
        _config: &Config,
        _trees: &Trees,
        setup: &Setup,
        prepared: &Prepared,
        _weight: u32,
    ) -> io::Result<Launch> {
        let execution = prepared
            .vm
            .as_ref()
            .ok_or_else(|| invalid("macOS VM not prepared"))?
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| invalid("macOS execution already transferred"))?;
        Ok(Launch {
            process: Some(platform::ProcessIdentity {
                pid: 0,
                start: 0,
                unit: Some(setup.id),
            }),
            durable_output: false,
            execution,
        })
    }
    fn cancel(&self, config: &Config, job: &Job, _hard: bool) -> io::Result<()> {
        config.macos_runtime.cancel(job.id);
        Ok(())
    }
    fn unit_alive(
        &self,
        config: &Config,
        process: Option<platform::ProcessIdentity>,
    ) -> io::Result<Option<bool>> {
        Ok(process.and_then(|p| p.unit).map(|id| {
            config.macos_runtime.entry(id).is_some_and(|e| {
                // A kill monitor must not finalize the job while its stopped
                // share is still being scanned or spooled for completion.
                e.active.load(Ordering::Acquire) || !e.owned.lock().unwrap().record.stop_proven
            })
        }))
    }
    fn command_ended(&self, config: &Config, process: Option<platform::ProcessIdentity>) -> bool {
        process
            .and_then(|p| p.unit)
            .and_then(|id| config.macos_runtime.entry(id))
            .is_some_and(|entry| entry.command_ended.load(Ordering::Acquire))
    }
    fn collect_changes(
        &self,
        config: &Config,
        _trees: &Trees,
        job: &Job,
    ) -> io::Result<Option<Vec<String>>> {
        Ok(config.macos_runtime.take_changes(job.id))
    }
    fn reconcile(&self, config: &Config, _interrupted: &[Job]) -> io::Result<Vec<Uuid>> {
        config.macos_runtime.recover(&config.state_root)?;
        Ok(Vec::new())
    }
}

fn prepare(
    config: &Config,
    trees: &Trees,
    setup: &Setup,
    entry: Arc<Entry>,
) -> io::Result<Prepared> {
    let runtime = &config.macos_runtime;
    let vm = config
        .macos
        .as_ref()
        .ok_or_else(|| invalid("missing macOS VM config"))?;
    let (staged, staging) = SetupPhase::new(setup.id, "workspace_staging").run(|| {
        runtime.workspace(&config.state_root, &entry)?;
        entry.check()?;
        let staging = lifecycle::staging(config, trees.mirrors.clone())?;
        let staged = staging.prepare(&setup.request, entry.cancel.clone())?;
        Ok((staged, staging))
    })?;
    SetupPhase::new(setup.id, "vm_slot_wait").run(|| {
        // Prep never owns a VM slot. Both capacity observations and taking a slot
        // happen under the admission lock, after publication of the job's inputs.
        while !runtime.admit_with_disk_budget(config, &entry, &trees.mirrors)? {
            entry.check()?;
            std::thread::park_timeout(Duration::from_millis(10));
        }
        Ok(())
    })?;
    let mtimes = SetupPhase::new(setup.id, "source_seal").run(|| {
        target_in(&staged)?;
        log_staged_target(setup.id, &staged.workspace.join("target"));
        entry.check()?;
        let selected = super::source_seal::plan(
            staged.source_files.clone(),
            &super::source_seal::returns(&setup.request)?,
        )?;
        // Aliases share the canonical host directory, so timestamp each staged tree
        // only once; both guest mounts observe the same source mtimes.
        let mut source_trees = Vec::new();
        for (destination, repository, commit) in std::iter::once((
            &setup.request.workspace_key,
            &setup.request.repository_root,
            &setup.request.snapshot_commit,
        ))
        .chain(
            setup
                .request
                .siblings
                .iter()
                .map(|s| (&s.canonical_path, &s.canonical_path, &s.commit)),
        ) {
            source_trees.push(crate::source_mtimes::Tree {
                destination: destination.clone(),
                prefix: super::mapped(destination)?.to_path_buf(),
                entries: crate::workspace::snapshot_tree(&trees.mirror(repository), commit)?,
            });
        }
        let (store, history) = timestamp_paths(config, &entry);
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
        let (mtimes, times) = super::source_seal::prepare_times(
            &source_trees,
            &staged.tree,
            &store,
            &history,
            &setup.request.workspace_key,
            &selected,
            std::time::SystemTime::now(),
        )?;
        super::source_seal::apply_times(&staged.tree, &times)?;
        super::source_seal::seal(
            &super::source_seal::path(&config.state_root, setup.id),
            &staged.workspace,
            &selected.files,
        )?;
        runtime.record_sealed(&config.state_root, &entry, &selected)?;
        Ok(mtimes)
    })?;
    let (nonce, job) = SetupPhase::new(setup.id, "disk_preparation").run(|| {
        let paths = entry.owned.lock().unwrap().record.paths.clone();
        motor_macvm::clone_image(&vm.image, &paths.clone)?;
        build_disk_in(config, &entry)?;
        let nonce = Uuid::now_v7().simple().to_string();
        let share = |host: &Path, tag: String, guest: String| ShareLocation {
            host: host.to_path_buf(),
            tag,
            guest: guest.into(),
        };
        let job = JobVmConfig::new(JobVmRequest {
            clone: paths.clone.clone(),
            nonce_disk: paths.nonce.clone(),
            workspace: share(
                &staged.workspace,
                "workspace".into(),
                setup.request.workspace_key.clone(),
            ),
            siblings: sibling_shares(&setup.request.workspace_key, &staged)?,
            cargo_home: share(
                &staged.cargo_home,
                "cargo-home".into(),
                motor_macvm::CARGO_HOME.into(),
            ),
        })?;
        motor_macvm::create_job_nonce_disk(
            &paths.nonce,
            &nonce,
            &job.mounts(),
            &build_config(&setup.request)?,
        )?;
        Ok((nonce, job))
    })?;
    let boot = SetupPhase::new(setup.id, "vm_boot_service_report");
    boot.step(|| {
        let mut owned = entry.owned.lock().unwrap();
        let helper = motor_macvm::spawn_job_helper(
            &vm.helper,
            &job,
            owned
                .slot
                .as_ref()
                .ok_or_else(|| invalid("missing macOS slot"))?,
        )?;
        // Keep the gate owned even if the following identity write fails.
        owned.helper = Some(helper);
        #[cfg(target_os = "macos")]
        {
            owned.record.helper = Some(motor_macvm::process_identity(
                owned.helper.as_ref().unwrap().child.id() as i32,
            )?);
        }
        #[cfg(not(target_os = "macos"))]
        return Err(invalid("macOS helper process identity unavailable"));
        #[cfg(target_os = "macos")]
        {
            Runtime::save(&config.state_root, &owned.record)?;
            entry.check()?;
            owned.record.gate_open = true;
            Runtime::save(&config.state_root, &owned.record)?;
            owned.helper.as_mut().unwrap().open_gate()?;
        }
        #[allow(unreachable_code)]
        Ok(())
    })?;
    #[allow(unreachable_code)]
    start_io(
        config,
        setup,
        entry,
        VmBoot { nonce, phase: boot },
        staged,
        staging,
        mtimes,
    )
}

fn sibling_shares(workspace: &str, staged: &Staged) -> io::Result<Vec<ShareLocation>> {
    Ok(super::sibling_destinations(
        workspace,
        staged
            .siblings
            .iter()
            .map(|(canonical, _)| canonical.as_str()),
    )?
    .into_iter()
    .enumerate()
    .map(|(tag_index, (sibling_index, guest))| ShareLocation {
        host: staged.siblings[sibling_index].1.clone(),
        tag: format!("sibling-{tag_index}"),
        guest: guest.into(),
    })
    .collect())
}

pub(super) fn capture_changes(
    runtime: &Runtime,
    trees: &Trees,
    entry: &Entry,
    request: &motor_protocol::Run,
    staged: &Staged,
) {
    // A guest's Exit frame does not detach virtiofs. Only the stop proof makes
    // the host tree safe to scan; failed stops leave changes unavailable.
    if !entry.owned.lock().unwrap().record.stop_proven {
        return;
    }
    #[cfg(test)]
    runtime
        .workspace_reads
        .lock()
        .unwrap()
        .push((request.job_id, "changes"));
    // The checkout's `target` link names a guest path, which on this host
    // could name an unrelated directory, and the scan reads paths below it.
    // Remove whatever link is at `target` first, so no path resolves through it.
    if let Err(error) = remove_target_link(staged) {
        tracing::warn!(job_id = %request.job_id, %error, "scan_failed: the target link could not be removed");
        return;
    }
    match trees.changes_for_guest(
        &staged.workspace,
        &staged.prepared_javascript_directories,
        request,
    ) {
        Ok(changes) => runtime.record_changes(request.job_id, changes),
        Err(error) => tracing::warn!(job_id = %request.job_id, %error, "scan_failed"),
    }
}

/// `target_released`: the agent released the build volume cleanly and the
/// checkout's `target` is still the runner's link, so the agent's copies of
/// the returned files under `target/` can be read.
pub(super) fn capture_returns(
    runtime: &Runtime,
    trees: &Trees,
    entry: &Entry,
    request: &motor_protocol::Run,
    staged: &Staged,
    target_released: bool,
) {
    if crate::caller_path::run(request)
        .caller_return_paths
        .is_empty()
    {
        return;
    }
    let job_directory = trees.state.join("jobs").join(request.job_id.to_string());
    let returns = if entry.owned.lock().unwrap().record.stop_proven {
        #[cfg(test)]
        runtime
            .workspace_reads
            .lock()
            .unwrap()
            .push((request.job_id, "returns"));
        // Returned files under target/ come only from the directory the agent
        // created in the cargo-home share after the job; without a clean
        // release they are reported unread.
        let copies = target_released.then(|| staged.cargo_home.join(motor_macvm::TARGET_RETURNS));
        crate::return_paths::collect_staged_with_target(
            request,
            &staged.workspace,
            copies.as_deref(),
            &job_directory,
        )
    } else {
        crate::return_paths::unread(request, &job_directory)
    };
    runtime.record_returns(request.job_id, returns);
}

/// Stops the VM and captures the job's changes and returned files. Returns
/// whether its build disk was released: the agent said so
/// (`build_disk_released`, see `forward_output`) and, with the VM proven
/// stopped, the checkout's `target` is still exactly the runner's link. A job
/// that replaced the link publishes no disk and returns nothing under
/// `target/`; its exit stands.
pub(super) fn capture_completion(
    config: &Config,
    trees: &Trees,
    entry: &Entry,
    request: &motor_protocol::Run,
    staged: &Staged,
    build_disk_released: bool,
) -> bool {
    if let Err(error) = config.macos_runtime.stop(&config.state_root, entry) {
        entry.failed.store(true, Ordering::Release);
        tracing::warn!(%error, "macOS VM stop failed; retaining command outcome and resource ownership");
    }
    let stop_proven = entry.owned.lock().unwrap().record.stop_proven;
    let link_kept = stop_proven && target_link_kept(staged);
    if stop_proven && !link_kept {
        tracing::warn!(job_id = %request.job_id, "the job replaced the checkout's target link; its build disk is not published and returned files under target/ are not read");
    }
    let released = build_disk_released && link_kept;
    // Maintenance must retain staging and workspace ownership until both the
    // change scan and the durable returned-file spool have finished.
    capture_changes(&config.macos_runtime, trees, entry, request, staged);
    capture_returns(
        &config.macos_runtime,
        trees,
        entry,
        request,
        staged,
        released,
    );
    released
}

/// Makes the staged checkout's `target` a link to the guest's build mount,
/// replacing whatever the snapshot had there without following it. The guest
/// agent mounts the job's build disk at that guest path, outside the shared
/// folder, so `target/...` in the job reaches the build volume. The host never
/// resolves the link: on the host its target names an unrelated path.
pub(super) fn target_in(staged: &Staged) -> io::Result<()> {
    let workspace = Dir::open(&staged.workspace, false)?;
    workspace.remove_job("target".as_ref())?;
    workspace.symlink("target".as_ref(), motor_macvm::BUILD_MOUNT.as_ref())
}

/// Whether the staged checkout's `target` is still exactly the link
/// `target_in` made, read without following it.
pub(super) fn target_link_kept(staged: &Staged) -> bool {
    let read = || -> io::Result<bool> {
        let workspace = Dir::open(&staged.workspace, false)?;
        if workspace.kind("target".as_ref())? != libc::S_IFLNK {
            return Ok(false);
        }
        Ok(workspace.link("target".as_ref())? == motor_macvm::BUILD_MOUNT)
    };
    read().unwrap_or(false)
}

/// Removes the staged checkout's `target` if it is a link, whatever it links
/// to, without following it. Call only after the VM is proven stopped.
pub(super) fn remove_target_link(staged: &Staged) -> io::Result<()> {
    let workspace = Dir::open(&staged.workspace, false)?;
    match workspace.kind("target".as_ref()) {
        Ok(libc::S_IFLNK) => workspace.remove("target".as_ref()),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn log_staged_target(job_id: Uuid, target: &Path) {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(target) {
        Ok(metadata) => {
            let kind = if metadata.is_symlink() {
                "symlink"
            } else if metadata.is_dir() {
                "directory"
            } else {
                "other"
            };
            tracing::info!(%job_id, target = ?target, path_type = kind, inode = metadata.ino(), device = metadata.dev(), "macOS staged target metadata");
        }
        Err(error) => {
            tracing::warn!(%job_id, target = ?target, %error, "cannot inspect macOS staged target")
        }
    }
}

/// Puts a clone of the checkout's kept build disk in the job's clone directory,
/// in place of the blank disk `clone_image` created there. Without a kept disk,
/// the checkout's first job keeps the blank one, which its guest formats.
pub(super) fn build_disk_in(config: &Config, entry: &Entry) -> io::Result<()> {
    let record = entry.owned.lock().unwrap().record.clone();
    let clone = Dir::open(&record.paths.clone, false)?;
    let targets = Dir::open(&config.state_root.join("targets"), false)?;
    let kept = match targets.file(lifecycle::image(&record.workspace).as_ref(), false) {
        Ok(kept) => kept,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let metadata = kept.metadata()?;
    let length = metadata.len();
    if length != motor_macvm::BUILD_DISK_SIZE {
        // Not a disk this runner wrote; the job's publication replaces it.
        tracing::warn!(job_id = %record.id, length, "kept macOS build disk has the wrong size; building cold");
        return Ok(());
    }
    let allocated = std::os::unix::fs::MetadataExt::blocks(&metadata).saturating_mul(512);
    if build_disk_nearly_full(allocated) {
        // Cargo never deletes old artifacts, so a busy checkout's disk fills
        // over many jobs and then fails every build with ENOSPC. Start this
        // job on the blank disk instead; its publication replaces the full one.
        tracing::warn!(job_id = %record.id, allocated, "kept macOS build disk is nearly full; building cold");
        return Ok(());
    }
    clone.remove(motor_macvm::BUILD_DISK.as_ref())?;
    clone.clone_file(&kept, motor_macvm::BUILD_DISK.as_ref())
}

/// Share of the build disk's size at which a kept disk is set aside. The host
/// never mounts the disk, so the bytes its sparse file has allocated are the
/// only sign of how full the guest's volume has grown. Freed blocks may not be
/// returned to the host file, so this can trigger after a disk was once nearly
/// full rather than only while it is; that costs one cold build.
const NEARLY_FULL_BUILD_DISK_PERCENT: u64 = 90;

fn build_disk_nearly_full(allocated: u64) -> bool {
    allocated >= motor_macvm::BUILD_DISK_SIZE / 100 * NEARLY_FULL_BUILD_DISK_PERCENT
}

/// What the guest agent needs to copy returned files out of the build disk:
/// each requested return path written `target/<rest>` with only plain
/// components, as `<rest>`. The host reads exactly those paths from the
/// agent's copies (see `return_paths::target_return`); any other path that
/// reaches `target` is reported unread.
fn build_config(request: &motor_protocol::Run) -> io::Result<motor_macvm::BuildConfig> {
    let mut returns = Vec::new();
    for path in crate::caller_path::run(request).caller_return_paths {
        let Ok(relative) = crate::return_paths::relative(request, path) else {
            continue;
        };
        if let Some(rest) = crate::return_paths::target_return(relative) {
            returns.push(rest);
        }
    }
    let config = motor_macvm::BuildConfig {
        returns,
        return_max_bytes: request.return_max_bytes,
    };
    config.validate()?;
    Ok(config)
}

fn timestamp_paths(config: &Config, entry: &Entry) -> (std::path::PathBuf, std::path::PathBuf) {
    let workspace = entry.owned.lock().unwrap().record.workspace.clone();
    let parent = config.state_root.join("targets");
    (
        parent.join(lifecycle::image(&workspace)),
        parent.join(format!("{}.source-mtimes.json", lifecycle::key(&workspace))),
    )
}

/// Whether a finished job's build disk may become its checkout's kept disk.
/// `build_disk_released` comes from `capture_completion`: the agent sent
/// `BuildRelease { released: true }` before the command's exit, so it
/// unmounted the volume, and the checkout's `target` is still the runner's
/// link. Without
/// that (a release failure, a replaced link, an agent failure, a crash or a
/// lost session) nothing is published. A cancelled job publishes nothing
/// either, and nothing is published before the VM is proven stopped.
fn publishable(cancelled: bool, stop_proven: bool, build_disk_released: bool) -> bool {
    !cancelled && stop_proven && build_disk_released
}

/// Renames the stopped job's build disk over its checkout's kept disk, then
/// deletes the checkout's build folder from before build disks, if any. The
/// host never mounts or reads the disk's contents.
pub(super) fn target_out(config: &Config, entry: &Entry) -> io::Result<()> {
    let record = entry.owned.lock().unwrap().record.clone();
    if !record.stop_proven || record.proof_version != lifecycle::RELEASE_PROOF_VERSION {
        return Err(invalid(
            "build disk publication requires a durable VM stop proof",
        ));
    }
    let clone = Dir::open(&record.paths.clone, false)?;
    let disk = clone.file(motor_macvm::BUILD_DISK.as_ref(), false)?;
    if disk.metadata()?.len() != motor_macvm::BUILD_DISK_SIZE {
        return Err(invalid("job build disk has the wrong size"));
    }
    disk.sync_all()?;
    // Eviction removes the least recently used disks first.
    let now = [libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_NOW,
    }; 2];
    if unsafe { libc::futimens(disk.as_raw_fd(), now.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    drop(disk);
    #[cfg(test)]
    if let Some(hook) = &config.long_work {
        hook("macos-target-before-publish");
    }
    let targets = Dir::open(&config.state_root.join("targets"), false)?;
    let key_note = lifecycle::workspace_key_note(&record.workspace);
    let hash = config.job_workspace_key(record.id);
    // The commit point: a cancel either lands before it and nothing is
    // published, or waits until the rename is done and the job is recorded
    // as published.
    entry.publish(|| {
        #[cfg(test)]
        if let Some(hook) = &config.long_work {
            hook("macos-target-publishing");
        }
        // A replaced image must never inherit the old image's affinity key.
        targets.remove(key_note.as_ref())?;
        clone.replace_into(
            motor_macvm::BUILD_DISK.as_ref(),
            &targets,
            lifecycle::image(&record.workspace).as_ref(),
        )
    })?;
    if let Some(hash) = hash {
        let path = config.state_root.join("targets").join(&key_note);
        if let Err(error) = crate::storage::atomic_json_private(&path, &hash) {
            tracing::warn!(job_id = %record.id, %error, "cannot record kept macOS build disk's workspace key");
        }
    }
    if let Err(error) = targets.remove(lifecycle::key(&record.workspace).as_ref()) {
        tracing::warn!(job_id = %record.id, %error, "old macOS build folder removal failed; eviction will retry");
    }
    Ok(())
}

struct VmExecution {
    entry: Arc<Entry>,
    released: Arc<AtomicBool>,
    output: Mutex<Option<backend::Output>>,
    result: mpsc::Receiver<io::Result<ExecutionOutcome>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}
impl Drop for VmExecution {
    fn drop(&mut self) {
        self.entry.cancel_job(false);
    }
}
impl Execution for VmExecution {
    fn release(&mut self) -> io::Result<()> {
        self.entry.check()?;
        self.released.store(true, Ordering::Release);
        Ok(())
    }
    fn output(&self) -> io::Result<backend::Output> {
        self.output
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| invalid("macOS output already taken"))
    }
    fn abort(&self) -> io::Result<()> {
        self.entry.cancel_job(false);
        Ok(())
    }
    fn wait(&mut self) -> io::Result<ExecutionOutcome> {
        self.result
            .recv()
            .unwrap_or_else(|_| Err(invalid("macOS I/O worker stopped: output_incomplete")))
    }
    fn pipestatus(&self) -> Option<Vec<i32>> {
        self.entry.pipestatus.lock().unwrap().take()
    }
    fn reap(&self) {
        self.entry.cancel_job(false);
        if let Some(thread) = self.thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }
}
struct ChannelReader {
    receiver: mpsc::Receiver<Vec<u8>>,
    pending: VecDeque<u8>,
}
impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pending.is_empty() {
            match self.receiver.recv() {
                Ok(bytes) => self.pending.extend(bytes),
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.pending.len());
        for byte in &mut out[..n] {
            *byte = self.pending.pop_front().unwrap();
        }
        Ok(n)
    }
}
fn reader(receiver: mpsc::Receiver<Vec<u8>>) -> Box<dyn Read + Send> {
    Box::new(ChannelReader {
        receiver,
        pending: VecDeque::new(),
    })
}
fn forward(sender: &SyncSender<Vec<u8>>, mut bytes: Vec<u8>, entry: &Entry) -> io::Result<()> {
    loop {
        entry.check()?;
        match sender.try_send(bytes) {
            Ok(()) => return Ok(()),
            Err(mpsc::TrySendError::Full(pending)) => {
                bytes = pending;
                #[cfg(test)]
                entry.output_blocked.store(true, Ordering::Release);
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                return Err(invalid("macOS output reader disconnected"))
            }
        }
        std::thread::park_timeout(Duration::from_millis(5));
    }
}

fn job_command(trees: &Trees, request: &motor_protocol::Run) -> motor_winagent::Command {
    let mut env = request
        .env
        .iter()
        .filter(|(key, _)| crate::workspace::caller_job_env_allowed(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    if let Some(clean) = trees.job_source(request).clean {
        env.insert(crate::workspace::SOURCE_CLEAN_ENV.into(), clean.into());
    }
    crate::workspace::request_pipestatus(&request.command, &mut env);
    motor_winagent::Command {
        command: request.command.clone(),
        cwd: request.cwd.clone(),
        workspace: request.workspace_key.clone(),
        source_commit: request.snapshot_commit.clone(),
        env,
    }
}

fn start_io(
    config: &Config,
    setup: &Setup,
    entry: Arc<Entry>,
    boot: VmBoot,
    mut staged: Staged,
    staging: super::Staging,
    mtimes: crate::source_mtimes::Record,
) -> io::Result<Prepared> {
    let VmBoot { nonce, phase: boot } = boot;
    let job_id = setup.id;
    let config = config.clone();
    let request = setup.request.clone();
    let (stdout_tx, stdout_rx) = mpsc::sync_channel(4);
    let (stderr_tx, stderr_rx) = mpsc::sync_channel(4);
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    let released = Arc::new(AtomicBool::new(false));
    let thread_entry = entry.clone();
    let thread_release = released.clone();
    let worker = std::thread::Builder::new()
        .name(format!("macos-{}", setup.id))
        .spawn(move || {
            let result = (|| {
                let (socket, mut reports, deadline) = boot.run(|| {
                    let (socket, mut reports) = {
                        let owned = thread_entry.owned.lock().unwrap();
                        let helper = owned
                            .helper
                            .as_ref()
                            .ok_or_else(|| invalid("missing VM helper"))?;
                        use std::os::fd::FromRawFd;
                        let fd = unsafe {
                            libc::fcntl(helper.reports.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5)
                        };
                        if fd < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        (helper.session.try_clone()?, unsafe {
                            std::fs::File::from_raw_fd(fd)
                        })
                    };
                    socket.set_nonblocking(true)?;
                    let fd = reports.as_raw_fd();
                    if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let deadline = Instant::now() + BOOT_HELLO_TIMEOUT;
                    service_report(&config, &thread_entry, &mut reports, deadline)?;
                    Ok((socket, reports, deadline))
                })?;
                let mut transport = agent_hello(
                    &config, &thread_entry, nonce, socket, &mut reports, deadline,
                )?;
                ready_tx
                    .send(Ok(()))
                    .map_err(|_| invalid("macOS setup abandoned"))?;
                while !thread_release.load(Ordering::Acquire) {
                    transport.pause()?;
                }
                // The agent finds, formats if needed, and mounts the build disk
                // before it reports Started.
                SetupPhase::new(job_id, "tree_end_to_started").run(|| {
                    transport.deadline = Some(Instant::now() + Duration::from_secs(120));
                    transport.send(&Frame::TreeEnd {
                        command: job_command(&staging.trees, &request),
                    })?;
                    if !matches!(transport.receive()?, Frame::Started {}) {
                        return Err(invalid("expected macOS Started"));
                    }
                    transport.deadline = None;
                    Ok(())
                })?;
                if !staged.warnings.is_empty() {
                    forward(
                        &stderr_tx,
                        std::mem::take(&mut staged.warnings).into_bytes(),
                        &transport.entry,
                    )?;
                }
                run_output(&mut transport, &stdout_tx, &stderr_tx)
            })();
            if let Err(error) = &result {
                let _ = ready_tx.try_send(Err(invalid(error.to_string())));
            }
            let build_disk_released = matches!(result, Ok((_, true)));
            let result = result.map(|(outcome, _)| outcome);
            let released = capture_completion(
                &config,
                &staging.trees,
                &thread_entry,
                &request,
                &staged,
                build_disk_released,
            );
            if publishable(
                thread_entry.cancel.0.load(Ordering::Acquire),
                thread_entry.owned.lock().unwrap().record.stop_proven,
                released,
            ) {
                let published = target_out(&config, &thread_entry).and_then(|()| {
                    let (store, history) = timestamp_paths(&config, &thread_entry);
                    crate::source_mtimes::replaced(
                        mtimes,
                        crate::source_mtimes::Store::File(&store),
                        &history,
                        std::time::SystemTime::now(),
                    )
                });
                if let Err(error) = published {
                    tracing::warn!(%error, "macOS build disk publication or source timestamp history failed");
                }
            }
            drop(stdout_tx);
            drop(stderr_tx);
            thread_entry.active.store(false, Ordering::Release);
            let _ = result_tx.send(result);
            // Tree deletion may be slow. It retains the workspace and slot in
            // the runtime, but must not hold terminal delivery behind unlink IO.
            let cleanup_runtime = config.macos_runtime.clone();
            let cleanup_root = config.state_root.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("macos-cleanup".into())
                .spawn(move || cleanup_runtime.finish(&cleanup_root, &thread_entry))
            {
                tracing::warn!(%error,"macOS cleanup thread unavailable; maintenance will retry");
            }
        })?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Prepared {
            host_cwd: setup.request.cwd.clone().into(),
            target: staged_target(&setup.request.workspace_key),
            wrapper: None,
            sandbox: None,
            vm: Some(Mutex::new(Some(Box::new(VmExecution {
                entry,
                released,
                output: Mutex::new(Some(backend::Output {
                    stdout: reader(stdout_rx),
                    stderr: reader(stderr_rx),
                })),
                result: result_rx,
                thread: Mutex::new(Some(worker)),
            })))),
        }),
        result => {
            entry.cancel.cancel();
            let _ = worker.join();
            Err(match result {
                Ok(Err(e)) => e,
                _ => invalid("macOS setup worker stopped"),
            })
        }
    }
}
fn staged_target(workspace: &str) -> std::path::PathBuf {
    Path::new(workspace).join("target")
}
/// The command's outcome, and whether the agent reported, in a `BuildRelease`
/// frame before it, that it released the build disk.
type Finished = (ExecutionOutcome, bool);

fn run_output(
    transport: &mut Transport,
    stdout: &SyncSender<Vec<u8>>,
    stderr: &SyncSender<Vec<u8>>,
) -> io::Result<Finished> {
    let mut tail = Vec::new();
    let result = forward_output(transport, stdout, stderr, &mut tail);
    let job_id = transport.entry.owned.lock().unwrap().record.id;
    // A cancelled job's session ends on purpose; any other failure is logged
    // with the agent's own reason when it sent one.
    if let (Err(error), Ok(())) = (&result, transport.entry.check()) {
        let reason = agent_reason(&tail).unwrap_or_else(|| "none".into());
        tracing::warn!(
            %job_id,
            %error,
            agent_reason = %reason,
            "macOS agent ended the session without Exit or Signal"
        );
    }
    result
}
/// Bytes of the job's standard error kept to find the agent's last line.
const STDERR_TAIL_BYTES: usize = 4096;
const BUILD_DIAGNOSTIC_PREFIX: &[u8] = b"motor: build-volume diagnostic ";
const BUILD_DIAGNOSTIC_MAX_BYTES: usize = 16 * 1024;
/// How many build-volume diagnostic lines one job's output may put in the
/// runner log. The agent writes four at most; the rest of the budget is for
/// a job that prints the prefix itself.
const BUILD_DIAGNOSTIC_MAX_LINES: usize = 8;

/// Output frames may split a diagnostic anywhere. Retain only one bounded line
/// and never copy ordinary job stderr into the runner log. The lines arrive on
/// the job's standard error, where the job can write the same prefix, so they
/// are logged as job output, at most `BUILD_DIAGNOSTIC_MAX_LINES` per job.
#[derive(Default)]
struct DiagnosticLines {
    line: Vec<u8>,
    overflow: bool,
    reported: usize,
}
impl DiagnosticLines {
    fn push(&mut self, bytes: &[u8], mut report: impl FnMut(Option<&str>)) {
        for &byte in bytes {
            if byte == b'\n' {
                if !self.overflow && self.line.starts_with(BUILD_DIAGNOSTIC_PREFIX) {
                    if self.reported < BUILD_DIAGNOSTIC_MAX_LINES {
                        report(Some(&String::from_utf8_lossy(&self.line)));
                    } else if self.reported == BUILD_DIAGNOSTIC_MAX_LINES {
                        report(None);
                    }
                    self.reported += 1;
                }
                self.line.clear();
                self.overflow = false;
            } else if self.line.len() < BUILD_DIAGNOSTIC_MAX_BYTES {
                self.line.push(byte);
            } else {
                self.overflow = true;
            }
        }
    }
}
/// The agent's reason for closing without Exit or Signal: its last stderr
/// line, which starts with `motor: `. A session that ended for another reason
/// has none.
fn agent_reason(tail: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(tail);
    let last = text.lines().rev().find(|line| !line.trim().is_empty())?;
    last.starts_with("motor: ").then(|| last.to_owned())
}
/// Forwards the command's output until its exit. The exit's flag is true only
/// when the agent sent `BuildRelease { released: true }` before it; a failed
/// or missing report means the build disk was not released.
fn forward_output(
    transport: &mut Transport,
    stdout: &SyncSender<Vec<u8>>,
    stderr: &SyncSender<Vec<u8>>,
    tail: &mut Vec<u8>,
) -> io::Result<Finished> {
    let job_id = transport.entry.owned.lock().unwrap().record.id;
    let mut diagnostics = DiagnosticLines::default();
    let mut released = false;
    loop {
        let frame = transport.receive().map_err(|error| {
            if backend::VmInterruption::from_error(&error).is_some() {
                error
            } else {
                invalid(format!("output_incomplete: {error}"))
            }
        })?;
        match frame {
            Frame::Output { stream, bytes } => {
                if stream == Stream::Stderr {
                    diagnostics.push(&bytes, |line| match line {
                        Some(line) => tracing::info!(
                            %job_id,
                            job_output = %line,
                            "macOS job standard error line with the build-volume diagnostic prefix"
                        ),
                        None => tracing::info!(
                            %job_id,
                            "further macOS build-volume diagnostic lines from this job are not logged"
                        ),
                    });
                    tail.extend_from_slice(&bytes);
                    let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                    tail.drain(..excess);
                }
                forward(
                    if stream == Stream::Stdout {
                        stdout
                    } else {
                        stderr
                    },
                    bytes,
                    &transport.entry,
                )?
            }
            Frame::BuildRelease {
                released: reported,
                reason,
            } => {
                // The protocol accepts this frame once, with a bounded reason;
                // the reason is the guest's text, logged quoted.
                released = reported;
                if !reported {
                    tracing::warn!(
                        %job_id,
                        reason = ?reason,
                        "macOS agent could not release the build disk; it is not published and returned files under target/ are not read"
                    );
                }
            }
            Frame::Exit { code, pipestatus } => {
                transport.entry.command_ended.store(true, Ordering::Release);
                *transport.entry.pipestatus.lock().unwrap() =
                    pipestatus.and_then(motor_winagent::pipestatus::checked);
                return Ok((ExecutionOutcome::Unix(exit_status(code)?), released));
            }
            Frame::Signal { signal } => {
                transport.entry.command_ended.store(true, Ordering::Release);
                return Ok((ExecutionOutcome::Signal { signal }, released));
            }
            _ => return Err(invalid("unexpected macOS agent frame")),
        }
    }
}
fn exit_status(code: u32) -> io::Result<std::process::ExitStatus> {
    use std::os::unix::process::ExitStatusExt;
    if code > 255 {
        return Err(invalid("invalid POSIX exit status"));
    }
    Ok(std::process::ExitStatus::from_raw((code as i32) << 8))
}

fn agent_hello(
    config: &Config,
    entry: &Arc<Entry>,
    nonce: String,
    socket: UnixStream,
    reports: &mut impl Read,
    deadline: Instant,
) -> io::Result<Transport> {
    let job_id = entry.owned.lock().unwrap().record.id;
    SetupPhase::new(job_id, "service_report_to_hello").run(|| {
        let mut acceptor = motor_macvm::SessionAcceptor::new(
            nonce.clone(),
            config.macos.as_ref().unwrap().image.display().to_string(),
        )?;
        acceptor.claim()?;
        let mut transport = Transport {
            socket,
            input: Vec::new(),
            protocol: Protocol::with_profile(Profile::Macos, nonce)?,
            entry: entry.clone(),
            deadline: Some(deadline),
            acceptor: Some(acceptor),
        };
        if let Err(error) = transport.receive() {
            return Err(hello_error(reports, entry, config, error));
        }
        transport.deadline = None;
        Ok(transport)
    })
}

fn service_report(
    config: &Config,
    entry: &Entry,
    reports: &mut impl Read,
    deadline: Instant,
) -> io::Result<()> {
    let mut bytes = Vec::new();
    loop {
        entry.check()?;
        if Instant::now() >= deadline {
            return Err(invalid("macOS VM boot timed out"));
        }
        let mut byte = [0];
        match reports.read(&mut byte) {
            Ok(0) => return Err(invalid("VM helper closed before reporting its service")),
            Ok(_) if byte[0] == b'\n' => {
                match serde_json::from_slice::<HelperReport>(&bytes).map_err(invalid)? {
                    HelperReport::Started { helper, service } => {
                        let mut owned = entry.owned.lock().unwrap();
                        if Some(helper) != owned.record.helper {
                            return Err(invalid("VM helper identity mismatch"));
                        }
                        owned.record.service = Some(service);
                        return Runtime::save(&config.state_root, &owned.record);
                    }
                    HelperReport::Failed { detail } => return Err(invalid(detail)),
                    _ => return Err(invalid("VM stopped before start")),
                }
            }
            Ok(_) => {
                bytes.push(byte[0]);
                if bytes.len() > 16384 {
                    return Err(invalid("VM helper report too large"));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::park_timeout(Duration::from_millis(5))
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}
fn hello_error(
    reports: &mut impl Read,
    entry: &Entry,
    config: &Config,
    original: io::Error,
) -> io::Error {
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut bytes = Vec::new();
    while Instant::now() < deadline && entry.check().is_ok() {
        let mut byte = [0];
        match reports.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => {
                if let Ok(HelperReport::Failed { detail }) = serde_json::from_slice(&bytes) {
                    return invalid(format!(
                        "macOS image {}: {detail}",
                        config.macos.as_ref().unwrap().image.display()
                    ));
                }
                bytes.clear();
            }
            Ok(_) => {
                bytes.push(byte[0]);
                if bytes.len() > 16384 {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::park_timeout(Duration::from_millis(5))
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    original
}

struct Transport {
    socket: UnixStream,
    input: Vec<u8>,
    protocol: Protocol,
    entry: Arc<Entry>,
    deadline: Option<Instant>,
    acceptor: Option<motor_macvm::SessionAcceptor>,
}

#[cfg(test)]
#[path = "execution_tests.rs"]
pub(super) mod tests;
impl Transport {
    fn pause(&self) -> io::Result<()> {
        self.entry.check()?;
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(invalid("macOS agent timed out"));
        }
        std::thread::park_timeout(Duration::from_millis(5));
        Ok(())
    }
    fn send(&mut self, frame: &Frame) -> io::Result<()> {
        self.protocol.accept(Peer::Host, frame)?;
        let mut bytes = Vec::new();
        motor_winagent::write_frame(&mut bytes, frame)?;
        let mut at = 0;
        while at < bytes.len() {
            self.entry.check()?;
            match self.socket.write(&bytes[at..]) {
                Ok(0) => return Err(invalid("macOS agent write returned zero")),
                Ok(n) => at += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.pause()?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    fn receive(&mut self) -> io::Result<Frame> {
        loop {
            self.entry.check()?;
            let wanted = if self.input.len() < 4 {
                4
            } else {
                let n = u32::from_be_bytes(self.input[..4].try_into().unwrap()) as usize;
                if n == 0 || n > motor_winagent::MAX_FRAME_BYTES {
                    return Err(invalid("invalid macOS frame length"));
                }
                n + 4
            };
            if wanted > 4 && self.input.len() == wanted {
                let frame = motor_winagent::read_frame(&mut io::Cursor::new(&self.input))?.unwrap();
                if let Some(acceptor) = self.acceptor.take() {
                    acceptor.authenticate(&frame)?;
                }
                self.protocol.accept(Peer::Agent, &frame)?;
                self.input.clear();
                return Ok(frame);
            }
            let mut buffer = [0; 16384];
            let count = (wanted - self.input.len()).min(buffer.len());
            match self.socket.read(&mut buffer[..count]) {
                Ok(0) => {
                    return Err(invalid(
                        "output_incomplete: macOS agent closed without Exit or Signal",
                    ))
                }
                Ok(n) => self.input.extend_from_slice(&buffer[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.pause()?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}
