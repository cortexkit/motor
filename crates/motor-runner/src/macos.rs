//! Host-only macOS staging and dependency preparation, before VM admission.
//!
//! The scheduler must keep the job Queued until `Staging::prepare` returns. This
//! module owns no VM slots and exposes only per-job trees to its caller. Mirrors
//! must already contain the validated snapshot and dependency bundles.
use crate::{
    caller_path::{host, HostPath},
    go_modules, setup_log,
    storage::invalid,
    workspace::Trees,
};
use motor_protocol::Run;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
mod cargo_checkouts;
pub(crate) mod drain;
mod execution;
mod fs;
mod lifecycle;
mod preflight;
mod process;
mod source_seal;
#[cfg(test)]
pub(crate) use execution::tests::running_test_session;
pub(crate) use execution::MacosBackend;
pub(crate) use lifecycle::warm_disks;
pub(crate) use lifecycle::{evict, eviction_target, DISK_FLOOR_BYTES};
pub(crate) use lifecycle::{Runtime, VmConfig};
#[cfg(test)]
mod tests;
use fs::Dir;
#[cfg(test)]
pub(crate) use tests::capture_finished_workspace;
#[cfg(test)]
pub(crate) use tests::capture_finished_workspace_after_stop;

/// Maximum preparation runtime: ten minutes, including time spent waiting for locks.
pub const PREP_TIMEOUT: Duration = Duration::from_secs(600);
const NESTED_CARGO_FETCH_TIMEOUT: Duration = Duration::from_secs(120);
/// Largest `cargo metadata` document read when choosing a job's Git checkouts;
/// a larger one makes staging copy every checkout instead.
const CARGO_METADATA_LIMIT: u64 = 128 << 20;

/// Validate identifiers without inspecting or touching the corresponding host paths.
pub fn validate_paths(request: &Run) -> io::Result<()> {
    if request.siblings.len() > 62 {
        return Err(invalid(
            "macos_path_invalid: at most 62 sibling share destinations, including aliases (64 total entries)",
        ));
    }
    for path in [
        &request.repository_root,
        &request.workspace_key,
        &request.cwd,
    ]
    .into_iter()
    .chain(request.siblings.iter().map(|s| &s.canonical_path))
    {
        mapped(path)?;
    }
    if !Path::new(&request.cwd.to_ascii_lowercase())
        .starts_with(request.workspace_key.to_ascii_lowercase())
    {
        return Err(invalid("macos_path_invalid: cwd outside workspace"));
    }
    let mut roots = vec![request.workspace_key.clone()];
    roots.extend(
        sibling_destinations(
            &request.workspace_key,
            request.siblings.iter().map(|s| s.canonical_path.as_str()),
        )?
        .into_iter()
        .map(|(_, destination)| destination),
    );
    // Workspace and cargo-home reserve two of the boot map's 64 entries.
    if roots.len() > 63 {
        return Err(invalid(
            "macos_path_invalid: at most 62 sibling share destinations, including aliases (64 total entries)",
        ));
    }
    for (i, root) in roots.iter().enumerate() {
        for other in roots.iter().skip(i + 1) {
            let left = root.to_ascii_lowercase();
            let right = other.to_ascii_lowercase();
            if Path::new(&left).starts_with(&right) || Path::new(&right).starts_with(&left) {
                return Err(invalid(format!(
                    "macos_path_invalid: overlapping share destinations: {root} and {other}"
                )));
            }
        }
    }
    Ok(())
}

fn sibling_destinations<'a>(
    workspace: &str,
    siblings: impl IntoIterator<Item = &'a str>,
) -> io::Result<Vec<(usize, String)>> {
    mapped(workspace)?;
    let mut destinations = Vec::new();
    let mut aliases = Vec::new();
    for (index, canonical) in siblings.into_iter().enumerate() {
        mapped(canonical)?;
        let alias = Path::new(workspace)
            .parent()
            .unwrap()
            .join(Path::new(canonical).file_name().unwrap());
        destinations.push((index, canonical.to_owned()));
        if alias != Path::new(canonical) {
            let alias = alias.to_str().unwrap();
            mapped(alias)?;
            aliases.push((index, alias.to_owned()));
        }
    }
    // Keep canonical tags stable and number aliases afterward using the same
    // sibling-N role understood by the agent in the sealed guest image.
    destinations.extend(aliases);
    Ok(destinations)
}

fn mapped(path: &str) -> io::Result<&Path> {
    if !path.starts_with("/Users/")
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
        || path[1..].split('/').any(|c| matches!(c, "" | "." | ".."))
    {
        return Err(invalid(format!("macos_path_invalid: {path}")));
    }
    Ok(Path::new(&path[1..]))
}

/// Path to a standalone tool binary and its expected SHA-256.
#[derive(Clone, serde::Deserialize)]
pub struct Tool {
    pub path: PathBuf,
    pub sha256: String,
}
#[derive(Clone, serde::Deserialize)]
pub struct Tools {
    pub cargo: Tool,
    pub rustc: Tool,
    pub bun: Tool,
    pub git: Tool,
}
impl Tools {
    fn verify(&self, control: &Control) -> io::Result<()> {
        for tool in [&self.cargo, &self.rustc, &self.bun, &self.git] {
            let parent = Dir::open(
                tool.path.parent().ok_or_else(|| invalid("tool parent"))?,
                false,
            )?;
            let mut file = parent.file(
                tool.path.file_name().ok_or_else(|| invalid("tool name"))?,
                false,
            )?;
            let mut hash = Sha256::new();
            let mut buffer = [0; 65536];
            loop {
                control.check()?;
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
            }
            if format!("{:x}", hash.finalize()) != tool.sha256 {
                return Err(invalid(format!(
                    "pinned tool hash mismatch: {}",
                    tool.path.display()
                )));
            }
        }
        Ok(())
    }
}

/// Cancellation is checked while acquiring locks and while any prep process runs.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);
impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}
struct Control {
    cancel: Cancellation,
    deadline: Instant,
}
/// Controller-only flock ownership ends here, not when the last forked copy
/// happens to exec. Slot leases are different: helpers intentionally share them.
struct ScopedLock {
    file: File,
    owner: libc::pid_t,
}
impl ScopedLock {
    fn new_locked(file: File) -> Self {
        Self {
            file,
            owner: unsafe { libc::getpid() },
        }
    }
    fn try_exclusive(file: File) -> io::Result<Self> {
        fs2::FileExt::try_lock_exclusive(&file)?;
        Ok(Self::new_locked(file))
    }
}
fn unlock_file(file: &File) -> io::Result<()> {
    loop {
        match fs2::FileExt::unlock(file) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}
impl Drop for ScopedLock {
    fn drop(&mut self) {
        // A fork-without-exec child must not unlock its still-live parent's
        // ownership if it happens to drop inherited Rust values.
        if self.owner == unsafe { libc::getpid() } {
            let _ = unlock_file(&self.file);
        }
    }
}
impl std::os::fd::AsRawFd for ScopedLock {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        std::os::fd::AsRawFd::as_raw_fd(&self.file)
    }
}
impl Control {
    fn check(&self) -> io::Result<()> {
        if self.cancel.0.load(Ordering::Acquire) {
            return Err(invalid("macOS preparation cancelled"));
        }
        if Instant::now() >= self.deadline {
            return Err(invalid("macOS preparation timed out"));
        }
        Ok(())
    }
    fn lock(&self, path: &Path) -> io::Result<ScopedLock> {
        let dir = Dir::open(path.parent().ok_or_else(|| invalid("lock parent"))?, true)?;
        let name = path.file_name().ok_or_else(|| invalid("lock name"))?;
        let file = match dir.file(name, true) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => dir.file(name, false)?,
            Err(e) => return Err(e),
        };
        loop {
            self.check()?;
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(ScopedLock::new_locked(file)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::park_timeout(Duration::from_millis(10))
                }
                Err(e) => return Err(e),
            }
        }
    }
    fn mutex<'a, T>(&self, lock: &'a Mutex<T>) -> io::Result<std::sync::MutexGuard<'a, T>> {
        loop {
            self.check()?;
            match lock.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::park_timeout(Duration::from_millis(10))
                }
                Err(e) => return Err(invalid(e)),
            }
        }
    }
}

/// Host-only cache layout. Construct this using the runner's existing mirror root.
pub struct Staging {
    state: PathBuf,
    trees: Trees,
    pub tools: Tools,
}
/// Only these paths may be passed to a VM share builder. Prep and canonical are absent.
pub struct Prepared {
    pub tree: PathBuf,
    pub workspace: PathBuf,
    pub siblings: Vec<(String, PathBuf)>,
    pub cargo_home: PathBuf,
    pub prepared_javascript_directories: Vec<PathBuf>,
    /// Dependency preparation advisories. The job's error output starts with them.
    warnings: String,
    /// Regular files enumerated from the requested workspace commit in the
    /// trusted mirror, before preparation. Siblings use read-only VM shares.
    pub source_files: Vec<PathBuf>,
}

/// Go needs the job's Cargo home before the other installers have been checked.
/// If staging fails, discard that entire home, even if Go wrote nothing.
struct UnsharedCargoHome(Option<Dir>);

impl Drop for UnsharedCargoHome {
    fn drop(&mut self) {
        if let Some(parent) = &self.0 {
            if let Err(error) = parent.remove("cargo-home".as_ref()) {
                tracing::warn!(kind = ?error.kind(), "could not discard the staged Cargo home");
            }
        }
    }
}

impl Staging {
    /// `state` holds staging's own prep folders. `tree_state` must be the
    /// engine's state directory: the engine imports uploaded Git dependency
    /// bundles into its `git-deps` mirrors and tells clients which commits it
    /// holds, so staging has to read the same mirrors.
    pub fn new(
        state: PathBuf,
        tree_state: PathBuf,
        mirrors: PathBuf,
        tools: Tools,
    ) -> io::Result<Self> {
        Dir::open(&state, true)?;
        Dir::open(&mirrors, false)?;
        Ok(Self {
            trees: Trees {
                mirrors,
                state: tree_state,
                compacting: Arc::new(Mutex::new(BTreeSet::new())),
                mirror_locks: Mutex::new(BTreeMap::new()),
            },
            state,
            tools,
        })
    }
    fn path_lock(&self, logical: &str) -> PathBuf {
        self.state.join("canonical-locks").join(format!(
            "{:x}.lock",
            Sha256::digest(logical.to_ascii_lowercase().as_bytes())
        ))
    }
    /// Eviction uses the same lock as materialization and cloning; active jobs use independent copies.
    pub fn evict_canonical(&self, logical: &str, cancel: Cancellation) -> io::Result<()> {
        let path = self.state.join("canonical").join(mapped(logical)?);
        let control = Control {
            cancel,
            deadline: Instant::now() + PREP_TIMEOUT,
        };
        let _lock = control.lock(&self.path_lock(logical))?;
        match Dir::open(path.parent().unwrap(), false) {
            Ok(dir) => dir.remove(path.file_name().unwrap())?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
    pub fn prepare(&self, request: &Run, cancel: Cancellation) -> io::Result<Prepared> {
        self.prepare_with_timeout(request, cancel, PREP_TIMEOUT, go_modules::prepare)
    }
    /// Delete host-only caches without racing fetch or cargo-home publication.
    pub fn evict_prep(&self, cancel: Cancellation) -> io::Result<()> {
        let control = Control {
            cancel,
            deadline: Instant::now() + PREP_TIMEOUT,
        };
        let _lock = control.lock(&self.state.join("prep.lock"))?;
        let dir = Dir::open(&self.state, false)?;
        dir.remove("prep-cargo".as_ref())?;
        dir.remove("prep-bun".as_ref())
    }
    /// Call only after the VM is proven stopped, or after failed pre-admission prep.
    pub fn remove_job_trees(&self, id: uuid::Uuid) -> io::Result<()> {
        source_seal::require_cleared(&source_seal::path(&self.state, id))?;
        for tree in ["jobs", "prep"] {
            match Dir::open(&self.state.join(tree), false) {
                Ok(dir) => dir.remove_job(id.to_string().as_ref())?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    fn prepare_with_timeout(
        &self,
        request: &Run,
        cancel: Cancellation,
        timeout: Duration,
        prepare_go: impl FnOnce(
            &go_modules::Control<'_>,
            HostPath<'_>,
            &str,
            &Path,
            HostPath<'_>,
        ) -> io::Result<go_modules::Outcome>,
    ) -> io::Result<Prepared> {
        validate_paths(request)?;
        let control = Control {
            cancel,
            deadline: Instant::now() + timeout,
        };
        let mut steps = StepClock::new(request.job_id);
        control.check()?;
        self.tools.verify(&control)?;
        steps.done("tool_check");
        let job = self.state.join("jobs").join(request.job_id.to_string());
        let prep = self.state.join("prep").join(request.job_id.to_string());
        // A job ID is single-use; never reuse a tree that may have been guest-written.
        for path in [&job, &prep] {
            let parent = Dir::open(path.parent().unwrap(), true)?;
            let name = path.file_name().unwrap();
            match parent.kind(name) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(invalid("job staging path already exists")),
            }
            parent.child(name, true)?;
        }
        let mut roots = vec![(
            request.workspace_key.clone(),
            request.repository_root.clone(),
            request.snapshot_commit.clone(),
            request
                .base_commit
                .clone()
                .unwrap_or_else(|| request.snapshot_commit.clone()),
            request.tree_hash.clone(),
        )];
        for s in &request.siblings {
            roots.push((
                s.canonical_path.clone(),
                s.canonical_path.clone(),
                s.commit.clone(),
                s.base_commit.clone().unwrap_or_else(|| s.commit.clone()),
                s.tree_hash.clone(),
            ));
        }
        let mut source_files = Vec::new();
        for (logical, repository, commit, caller, tree_hash) in &roots {
            control.check()?;
            let _lock = control.lock(&self.path_lock(logical))?;
            let canonical = self.state.join("canonical").join(mapped(logical)?);
            let parent = Dir::open(canonical.parent().unwrap(), true)?;
            parent.remove(canonical.file_name().unwrap())?;
            parent.child(canonical.file_name().unwrap(), true)?;
            steps.done("checkout_lock_and_clear");
            self.checkout(repository, &canonical, commit, caller, tree_hash, &control)?;
            if logical == &request.workspace_key {
                source_files = source_seal::regular_files(&crate::workspace::snapshot_tree(
                    &self.trees.mirror(repository),
                    commit,
                )?)?;
            }
            steps.done("checkout");
            let destination = job.join(mapped(logical)?);
            Dir::open(&canonical, false)?.clone_into(&Dir::open(&destination, true)?, &control)?;
            steps.done("clone_into_job");
        }
        let prep_roots: Vec<_> = roots
            .iter()
            .map(|(logical, ..)| Ok(prep.join(mapped(logical)?)))
            .collect::<io::Result<_>>()?;
        for ((logical, ..), dest) in roots.iter().zip(&prep_roots) {
            let source = Dir::open(&job.join(mapped(logical)?), false)?;
            let inputs = Dir::open(dest, true)?;
            source.copy_inputs(&inputs, &control)?;
            source.copy_patches(&inputs, &preflight::patch_files(&inputs), &control)?;
        }
        steps.done("copy_inputs");
        let preflight::Validated {
            routes,
            nested_cargo,
            nested_unreadable,
            nested_limit_reached,
        } = preflight::validate(
            &prep_roots,
            &request.git_dependencies,
            &self.trees,
            &control,
        )?;
        steps.done("preflight");

        let job_cargo = job.join("cargo-home");
        let job_dir = Dir::open(&job, false)?;
        let job_cargo_dir = job_dir.child("cargo-home".as_ref(), true)?;
        let mut unshared = UnsharedCargoHome(Some(job_dir));
        let mut warnings = String::new();
        if request.network.is_none() {
            // The workspace prefix was validated case-insensitively. Keep the
            // suffix's spelling for lookups in the case-sensitive Git tree.
            let paths = crate::caller_path::request(request);
            let cwd = crate::caller_path::run(request).caller_cwd.text();
            let cwd =
                Path::new(cwd[paths.caller_workspace_key.text().len()..].trim_start_matches('/'));
            let outcome = setup_log::phase("prepare Go dependencies", || {
                let check_setup = crate::setup_control::stop_check();
                let stop = || check_setup().and_then(|()| control.check());
                let download = go_modules::Control::new(&stop, control.deadline);
                prepare_go(
                    &download,
                    host(&self.trees.mirror(paths.caller_repository_root.text())),
                    // The checkout already listed this validated commit for source sealing.
                    &request.snapshot_commit,
                    cwd,
                    host(&job_cargo),
                )
            })?;
            if outcome.populated {
                // Confirm the proxy is under the directory we will share with the guest.
                job_cargo_dir.child("go-proxy".as_ref(), false)?;
            }
            if let Some(advisory) = outcome.advisory {
                writeln!(warnings, "warning: {advisory}").unwrap();
            }
            steps.done("go_dependencies");
        }

        let _lock = control.lock(&self.state.join("prep.lock"))?;
        steps.done("prep_lock_wait");
        let locks: Vec<_> = routes
            .values()
            .map(|path| self.trees.dependency_lock(path))
            .collect();
        let _guards: Vec<_> = locks
            .iter()
            .map(|lock| control.mutex(lock))
            .collect::<io::Result<_>>()?;
        let mut root_alias_locks = Vec::new();
        for root in &prep_roots {
            if let Ok(lock) = fs::read(&root.join("Cargo.lock")) {
                self.trees.refresh_dependency_aliases(&lock, &routes)?;
                root_alias_locks.push(lock);
            }
        }
        let cargo_home = self.state.join("prep-cargo");
        let bun_cache = self.state.join("prep-bun");
        let home = prep.join("home");
        for path in [&cargo_home, &bun_cache, &home] {
            Dir::open(path, true)?;
        }
        let fetch_cargo = |root: &Path, control: &Control| {
            let mut cmd = self.command(
                &self.tools.cargo.path,
                &prep,
                &home,
                &cargo_home,
                &bun_cache,
            );
            cmd.args(["fetch", "--locked", "--manifest-path"])
                .arg(root.join("Cargo.toml"))
                .args(["--config", "net.git-fetch-with-cli=true"]);
            crate::workspace::dependencies::configure_fetch_git(&mut cmd, &home, &routes)?;
            // Allow file transport for URLs rewritten to imported mirrors, not for
            // URLs declared in manifests (which preflight requires to be remote).
            cmd.env(
                "GIT_ALLOW_PROTOCOL",
                if routes.is_empty() {
                    "https"
                } else {
                    "file:https"
                },
            );
            process::run(&mut cmd, &prep, control)
        };
        // Cargo graphs whose Git checkouts the job needs, each with the control
        // that bounds its fetch; the bool marks a nested graph.
        let mut fetched_graphs = Vec::new();
        for root in &prep_roots {
            if Dir::open(root, false)?.contains("Cargo.toml".as_ref())? {
                fetch_cargo(root, &control)?;
                fetched_graphs.push((root.clone(), false));
            }
        }
        steps.done("cargo_fetch");
        // Quote untrusted folder names so even embedded newlines stay on one line.
        let mut warn_nested = |problem: &str, directory: &Path| {
            let folder = Path::new("/").join(directory.strip_prefix(&prep).map_err(invalid)?);
            writeln!(
                warnings,
                "warning: nested Cargo fetch {problem} in {folder:?}"
            )
            .map_err(invalid)
        };
        for directory in &nested_unreadable {
            warn_nested(
                "skipped because of a Cargo.toml that can't be read",
                directory,
            )?;
        }
        let mut nested_aliases_touched = false;
        // Fetch all Cargo graphs while the trees still contain only the inputs
        // preflight validated, before Bun adds packages and links.
        for directory in nested_cargo {
            control.check()?;
            let nested = Control {
                cancel: control.cancel.clone(),
                deadline: control
                    .deadline
                    .min(Instant::now() + NESTED_CARGO_FETCH_TIMEOUT),
            };
            let result = (|| {
                let lock = fs::read(&directory.join("Cargo.lock"))?;
                let nested_routes = crate::workspace::dependencies::locked_dependencies(&lock)?
                    .into_iter()
                    .filter_map(|dep| routes.get(&dep.url).map(|path| (dep.url, path.clone())))
                    .collect::<BTreeMap<_, _>>();
                if !nested_routes.is_empty() {
                    nested_aliases_touched = true;
                    self.trees
                        .refresh_dependency_aliases(&lock, &nested_routes)?;
                }
                fetch_cargo(&directory, &nested)
            })();
            if result.is_ok() {
                fetched_graphs.push((directory, true));
            } else {
                control.check()?;
                warn_nested("failed", &directory)?;
            }
        }
        steps.done("nested_cargo_fetch");
        // List the Git checkouts the fetched graphs use while the trees still
        // hold only the inputs preflight validated. A nested graph whose fetch
        // failed is left out: the job was already warned about it, and its
        // checkouts may not exist. `None` means every checkout is cloned.
        let canonical_cargo_home = std::fs::canonicalize(&cargo_home)?;
        let mut selected_checkouts = Some(BTreeSet::new());
        for (root, nested) in &fetched_graphs {
            control.check()?;
            let graph_control = Control {
                cancel: control.cancel.clone(),
                deadline: if *nested {
                    control
                        .deadline
                        .min(Instant::now() + NESTED_CARGO_FETCH_TIMEOUT)
                } else {
                    control.deadline
                },
            };
            // The same environment as the fetch, so metadata reads the store
            // the fetch just filled, with the network refused by `--offline`.
            let mut cmd = self.command(
                &self.tools.cargo.path,
                &prep,
                &home,
                &canonical_cargo_home,
                &bun_cache,
            );
            cmd.args(["metadata", "--locked", "--manifest-path"])
                .arg(root.join("Cargo.toml"))
                .args(["--offline", "--format-version", "1"]);
            let selected =
                process::data_output(&mut cmd, &prep, &graph_control, CARGO_METADATA_LIMIT)
                    .and_then(|metadata| {
                        cargo_checkouts::git_checkouts(&metadata, &canonical_cargo_home)
                    });
            match selected {
                Ok(checkouts) => selected_checkouts.as_mut().unwrap().extend(checkouts),
                Err(error) => {
                    control.check()?;
                    // The fetch succeeded, so this is unexpected. Copying every
                    // checkout, as before, keeps the job working.
                    tracing::warn!(
                        job_id = %request.job_id,
                        error = ?error.to_string(),
                        "macOS staging could not list the Git checkouts a Cargo graph uses; copying every checkout"
                    );
                    selected_checkouts = None;
                    break;
                }
            }
        }
        steps.done("cargo_checkout_select");
        if nested_limit_reached {
            writeln!(
                warnings,
                "warning: skipped nested Cargo fetches beyond the limit of {} per job",
                preflight::MAX_NESTED_CARGO_FETCHES,
            )
            .unwrap();
        }
        for ((logical, ..), root) in roots.iter().zip(&prep_roots) {
            let inputs = Dir::open(root, false)?;
            if inputs.contains("package.json".as_ref())? {
                // A nested lock can pin a different commit of the same branch.
                // Restore the root preparation's aliases before running Bun.
                // Replay every root lock in the original order, so the aliases
                // match what the root loop left even when several roots name
                // the same dependency.
                if std::mem::take(&mut nested_aliases_touched) {
                    for lock in &root_alias_locks {
                        self.trees.refresh_dependency_aliases(lock, &routes)?;
                    }
                }
                let mut cmd =
                    self.command(&self.tools.bun.path, root, &home, &cargo_home, &bun_cache);
                cmd.args(["install", "--frozen-lockfile", "--ignore-scripts"]);
                crate::workspace::dependencies::configure_fetch_git(&mut cmd, &home, &routes)?;
                cmd.env(
                    "GIT_ALLOW_PROTOCOL",
                    if routes.is_empty() {
                        "https"
                    } else {
                        "file:https"
                    },
                );
                if let Err(error) = process::run(&mut cmd, &prep, &control) {
                    // Only Bun's own failure is a warning, because a job can use
                    // its sources without dependencies. Cancellation and the
                    // setup deadline still end the preparation.
                    control.check()?;
                    if !process::is_command_failure(&error) {
                        return Err(error);
                    }
                    for installation in preflight::installations(root, &control)? {
                        fs::remove(&installation)?;
                    }
                    let lockfile = if inputs.contains("bun.lock".as_ref())? {
                        "bun.lock"
                    } else {
                        "package.json"
                    };
                    warnings.push_str(&crate::javascript::install_failure_warning(
                        logical,
                        Path::new(lockfile),
                        &error.to_string(),
                    ));
                }
            }
        }
        steps.done("bun_install");
        // Validate all installations before publishing any of them.
        for root in &prep_roots {
            preflight::validate_links(root, &prep_roots, &control)?;
        }
        let mut prepared_javascript_directories = Vec::new();
        for ((logical, ..), root) in roots.iter().zip(&prep_roots) {
            for installation in preflight::installations(root, &control)? {
                if logical == &request.workspace_key {
                    prepared_javascript_directories.push(
                        installation
                            .parent()
                            .unwrap()
                            .strip_prefix(root)
                            .map_err(invalid)?
                            .to_path_buf(),
                    );
                }
                Dir::open(&installation, false)?.clone_into(
                    &Dir::open(
                        &job.join(mapped(logical)?)
                            .join(installation.strip_prefix(root).map_err(invalid)?),
                        true,
                    )?,
                    &control,
                )?;
            }
        }
        steps.done("javascript_publish");
        let whole = [
            "registry/index",
            "registry/cache",
            "git/db",
            "git/checkouts",
        ];
        let whole = if selected_checkouts.is_some() {
            &whole[..3]
        } else {
            &whole[..]
        };
        for relative in whole {
            let path = cargo_home.join(relative);
            match Dir::open(&path, false) {
                Ok(dir) => {
                    dir.clone_into(&Dir::open(&job_cargo.join(relative), true)?, &control)?
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        for relative in selected_checkouts.iter().flatten() {
            if let Some(source) = real_directory(&canonical_cargo_home, relative)? {
                source.clone_into(&Dir::open(&job_cargo.join(relative), true)?, &control)?;
            }
        }
        steps.done("cargo_home_clone");
        control.check()?;
        let prepared = Prepared {
            workspace: job.join(mapped(&request.workspace_key)?),
            siblings: request
                .siblings
                .iter()
                .map(|s| {
                    Ok((
                        s.canonical_path.clone(),
                        job.join(mapped(&s.canonical_path)?),
                    ))
                })
                .collect::<io::Result<_>>()?,
            cargo_home: job_cargo,
            prepared_javascript_directories,
            warnings,
            source_files,
            tree: job,
        };
        unshared.0 = None;
        Ok(prepared)
    }

    fn command(&self, tool: &Path, cwd: &Path, home: &Path, cargo: &Path, bun: &Path) -> Command {
        let mut cmd = Command::new(tool);
        cmd.env_clear()
            .current_dir(cwd)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env("CARGO_HOME", cargo)
            .env("BUN_INSTALL_CACHE_DIR", bun)
            .env("RUSTC", &self.tools.rustc.path)
            .env("RUSTC_WRAPPER", "")
            .env("CARGO_BUILD_RUSTC_WRAPPER", "")
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin",
                    self.tools.git.path.parent().unwrap().display()
                ),
            );
        cmd
    }
    fn checkout(
        &self,
        repository: &str,
        path: &Path,
        commit: &str,
        caller: &str,
        tree_hash: &str,
        control: &Control,
    ) -> io::Result<()> {
        for oid in [commit, caller] {
            if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err(invalid("invalid snapshot commit"));
            }
        }
        let mirror = self.trees.mirror(repository);
        Dir::open(&mirror, false)?;
        let home = self.state.join("git-home");
        Dir::open(&home, true)?;
        let git = |cwd: &Path, args: &[&std::ffi::OsStr]| -> io::Result<String> {
            let mut cmd = Command::new(&self.tools.git.path);
            cmd.env_clear()
                .env("HOME", &home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ALLOW_PROTOCOL", "file")
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "core.fsmonitor=false",
                ])
                .args(args)
                .current_dir(cwd);
            process::output(&mut cmd, &self.state, control)
        };
        git(
            path,
            &[
                "clone".as_ref(),
                "--shared".as_ref(),
                "--no-checkout".as_ref(),
                "--template=".as_ref(),
                mirror.as_os_str(),
                ".".as_ref(),
            ],
        )?;
        git(
            path,
            &[
                "checkout".as_ref(),
                "--force".as_ref(),
                "--detach".as_ref(),
                commit.as_ref(),
            ],
        )?;
        if !tree_hash.is_empty() {
            let computed = git(
                path,
                &["rev-parse".as_ref(), format!("{commit}^{{tree}}").as_ref()],
            )?;
            if computed.trim() != tree_hash {
                return Err(Trees::tree_hash_mismatch(
                    &mirror,
                    tree_hash,
                    computed.trim(),
                ));
            }
        }
        // The job's `target` becomes a link to the guest build disk
        // (`execution::target_in`). A `.gitignore` rule written `/target/`
        // matches only directories, so git in the job would list that link as
        // an untracked file, unlike on Linux where `target` is a directory.
        // The canonical clone is made fresh for every job and copied whole
        // into the job's tree, so the job inherits this exclude file.
        std::fs::create_dir_all(path.join(".git/info"))?;
        std::fs::write(path.join(".git/info/exclude"), "/target\n")?;
        let repack = Instant::now();
        git(path, &["repack".as_ref(), "-a".as_ref(), "-d".as_ref()])?;
        tracing::info!(
            path = %path.display(),
            elapsed_ms = u64::try_from(repack.elapsed().as_millis()).unwrap_or(u64::MAX),
            "macOS staging repacked the job's own Git history"
        );
        fs::remove(&path.join(".git/objects/info/alternates"))?;
        git(
            path,
            &["remote".as_ref(), "remove".as_ref(), "origin".as_ref()],
        )?;
        if caller != commit {
            git(
                path,
                &["update-ref".as_ref(), "HEAD".as_ref(), caller.as_ref()],
            )?;
        }
        Ok(())
    }
}

/// Opens `relative` below `base` only when each of its parts is a real
/// directory, never a symlink. Returns `None` when a part is missing or is not
/// a directory, so a checkout Cargo listed but did not leave is skipped.
fn real_directory(base: &Path, relative: &Path) -> io::Result<Option<Dir>> {
    let mut dir = Dir::open(base, false)?;
    for part in relative.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(invalid("checkout path is not a plain relative path"));
        };
        match dir.kind(name) {
            Ok(libc::S_IFDIR) => dir = dir.child(name, false)?,
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(Some(dir))
}

/// Logs how long each step of a macOS job's workspace staging took, so a slow
/// staging phase can be attributed to checkout, the shared preparation lock,
/// dependency fetches or the cargo-home copy.
struct StepClock {
    job_id: uuid::Uuid,
    last: Instant,
}

impl StepClock {
    fn new(job_id: uuid::Uuid) -> Self {
        Self {
            job_id,
            last: Instant::now(),
        }
    }

    fn done(&mut self, step: &str) {
        let now = Instant::now();
        tracing::info!(
            job_id = %self.job_id,
            step,
            elapsed_ms = u64::try_from(now.duration_since(self.last).as_millis()).unwrap_or(u64::MAX),
            "macOS staging step finished"
        );
        self.last = now;
    }
}
