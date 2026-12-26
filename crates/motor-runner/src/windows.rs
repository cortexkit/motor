//! Each job executes in a disposable Hyper-V VM, not in a host shell. The host
//! saves the Started job record on disk before asking the guest to run the
//! command, so a failed record write or a crash before that request starts nothing.
//!
//! Only the Windows runner has this module. Tests on Unix compile it with
//! `windows/test_vm.rs` in place of Hyper-V.
use crate::{backend::*, engine::Config, platform, storage::*, workspace::Trees};
use motor_protocol::{RefusalReason, Uuid, WindowsGuestAgentReadiness};
use serde::Deserialize;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

mod agent;
mod bun;
mod caches;
mod evidence;
#[cfg(windows)]
#[path = "windows/hyperv_host.rs"]
mod host;
#[cfg(windows)]
mod hvsock;
mod local_path;
mod memory;
pub(crate) mod prep;
pub(crate) mod prep_error;
mod processors;
#[cfg(test)]
pub(crate) mod returned_tests;
mod slot;
use crate::source_mtimes;
#[cfg(test)]
mod staging;
#[cfg(windows)]
mod trusted_prep;
#[cfg(not(windows))]
#[path = "windows/test_vm.rs"]
pub(crate) mod vm;
#[cfg(windows)]
#[path = "windows/hyperv.rs"]
pub(crate) mod vm;
pub(crate) use agent::Runtime;
#[cfg(test)]
pub(crate) fn probe_slot(config: &Config) -> io::Result<()> {
    slot::Slot::acquire(config, Uuid::now_v7()).map(drop)
}
pub(crate) use caches::CacheDisks;
pub(crate) use memory::vm_start_wait;
#[cfg(not(windows))]
pub(crate) use vm::{PrepareHook, UsageHook, VmHook};

#[cfg(windows)]
static SERVICE_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
pub(crate) fn request_service_stop() {
    SERVICE_STOP_REQUESTED.store(true, Ordering::Release);
}
#[cfg(windows)]
pub(crate) fn service_stop_requested() -> bool {
    SERVICE_STOP_REQUESTED.load(Ordering::Acquire)
}

#[cfg(windows)]
pub(crate) fn probe_peers() -> io::Result<()> {
    hvsock::probe_peers()
}
#[cfg(windows)]
pub(crate) fn qualify_prep(config: &Config) -> io::Result<()> {
    trusted_prep::qualify_prep_system(config)
}
#[cfg(windows)]
pub(crate) fn qualify_prep_offline_cargo(config: Config) -> io::Result<()> {
    trusted_prep::offline_cargo_entry(config)
}
#[cfg(windows)]
pub(crate) fn qualify_prep_local_registry(config: Config) -> io::Result<()> {
    trusted_prep::local_registry_entry(config)
}
#[cfg(windows)]
pub(crate) fn qualify_disconnect(config: &Config) -> io::Result<()> {
    if let Some((_, detail)) =
        guest_agent_refusal(config.windows_runtime.guest_agent_readiness().as_ref())
    {
        return Err(io::Error::other(detail));
    }
    vm::qualify_disconnect(config)
}
#[cfg(windows)]
pub(crate) fn ensure_parent_guard(config: &Config) -> io::Result<()> {
    host::ensure_parent_guard(config)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VmConfig {
    #[serde(default)]
    pub bun: bun::RegistryConfig,
    pub layout_root: PathBuf,
    pub baseline: String,
    #[serde(default = "default_quota")]
    pub overlay_growth_quota_bytes: u64,
    pub memory_mib: u64,
    /// Processors of the Hyper-V job VM; absent means 4. A job still books and
    /// pays for 4 vCPUs whatever this says: status, leases, slots and billing
    /// use the fixed booked size. The extra processors are the machine's own
    /// idle capacity, lent to the one job that runs, so don't derive the booked
    /// size from this field.
    pub vm_processors: Option<u32>,
    pub cpu_set: Vec<u32>,
    pub toolchain_version: String,
    #[cfg(windows)]
    pub parent_sha256: String,
    #[cfg(windows)]
    pub prep_cargo_sha256: String,
    #[cfg(windows)]
    #[serde(default)]
    pub guest_agent_sha256: Option<String>,
    #[serde(default = "one_slot")]
    pub concurrent_jobs: u32,
    pub hold_window: Option<crate::hold::Window>,
}
/// Whether the sealed parent image holds this release's guest agent.
pub(crate) fn guest_agent_readiness(
    parent_agent_sha256: Option<&str>,
    release_agent_sha256: &str,
) -> WindowsGuestAgentReadiness {
    let valid_hash =
        |hash: &str| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    let release = release_agent_sha256.to_ascii_uppercase();
    let parent = parent_agent_sha256
        .filter(|hash| valid_hash(hash))
        .map(str::to_ascii_uppercase);
    let detail = if !valid_hash(&release) {
        Some(format!(
            "windows_guest_agent_release_hash_invalid release_agent_sha256={release}"
        ))
    } else if parent.is_none() {
        Some(format!("windows_guest_agent_identity_missing parent_agent_sha256=missing release_agent_sha256={release}"))
    } else if parent.as_deref() != Some(release.as_str()) {
        Some(format!(
            "windows_guest_agent_mismatch parent_agent_sha256={} release_agent_sha256={release}",
            parent.as_deref().unwrap()
        ))
    } else {
        None
    };
    WindowsGuestAgentReadiness {
        ready: detail.is_none(),
        parent_agent_sha256: parent,
        release_agent_sha256: release,
        detail,
    }
}

fn one_slot() -> u32 {
    1
}
fn default_quota() -> u64 {
    40 << 30
}

impl VmConfig {
    /// The rules that need no Windows host: names, sizes, processors and slots.
    pub(crate) fn check(&self) -> io::Result<()> {
        use memory::{hyperv_memory_mib_allowed, MAX_MEMORY_MIB, MEMORY_STEP_MIB, MIN_MEMORY_MIB};
        if self.baseline.is_empty()
            || !self
                .baseline
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_ .".contains(&b))
            || Path::new(&self.baseline).components().count() != 1
            || !hyperv_memory_mib_allowed(self.memory_mib)
            || self.cpu_set != [0, 1, 2, 3]
            || !(1..=2).contains(&self.concurrent_jobs)
            || self.toolchain_version.trim().is_empty()
        {
            return Err(invalid(format!("invalid Hyper-V configuration: baseline file name, toolchain version, cpu_set [0, 1, 2, 3], {MIN_MEMORY_MIB}–{MAX_MEMORY_MIB} MiB in {MEMORY_STEP_MIB} MiB increments and at most two slots required; deploy one slot until native concurrency qualification is approved")));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        let vm: Self = toml::from_str(&fs::read_to_string(path)?).map_err(invalid)?;
        vm.check()?;
        Ok(vm)
    }
    #[cfg(windows)]
    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        host::load(path)
    }
    #[cfg(windows)]
    pub(crate) fn baseline_path(&self) -> PathBuf {
        self.layout_root.join("baselines").join(&self.baseline)
    }
    pub(crate) fn caches(&self) -> CacheDisks {
        CacheDisks::new(self)
    }
}

/// Converts one member of the stored Windows collection to the form the Linux
/// backend reports in `workspace_changes`: a '/'-separated path relative to the
/// job's checkout root (the workspace key).
///
/// The guest sees host path P at `C:\m` + P, so a collection member is
/// `m/` followed by the host path without its leading '/'. The guest collects
/// everything under `C:\m`, which also holds sibling checkouts. The Linux
/// backend runs `git status` in the checkout root, and sibling checkouts sit
/// beside the checkout rather than inside it, so Linux never reports them.
/// Members outside the checkout root are therefore left out here too.
/// The stored collection keeps the `m/` form because other readers of the
/// job directory depend on it; only the reported list is converted.
fn checkout_relative(key: &str, member: &str) -> Option<String> {
    let host = member.strip_prefix("m/")?;
    let root = key.trim_matches('/');
    let relative = if root.is_empty() {
        host
    } else {
        host.strip_prefix(root)?.strip_prefix('/')?
    };
    (!relative.is_empty()).then(|| relative.to_owned())
}

pub(crate) struct WindowsBackend;
impl Backend for WindowsBackend {
    #[cfg(windows)]
    fn validate(&self, config: &Config) -> io::Result<()> {
        host::validate(config)
    }
    fn materialize(&self, config: &Config, trees: &Trees, setup: &Setup) -> io::Result<Prepared> {
        agent::materialize(config, trees, setup)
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
            .ok_or_else(|| invalid("Windows VM was not prepared"))?
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| invalid("Windows VM ownership already transferred"))?;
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
    fn cancel(&self, config: &Config, job: &Job, hard: bool) -> io::Result<()> {
        if job.pending() {
            config.windows_runtime.abort_setup(job.id);
            return Ok(());
        }
        config.windows_runtime.cancel(job.id, hard);
        Ok(())
    }
    fn unit_alive(
        &self,
        config: &Config,
        process: Option<platform::ProcessIdentity>,
    ) -> io::Result<Option<bool>> {
        Ok(process
            .and_then(|process| process.unit)
            .and_then(|unit| config.windows_runtime.alive(unit)))
    }
    fn command_ended(&self, config: &Config, process: Option<platform::ProcessIdentity>) -> bool {
        process
            .and_then(|process| process.unit)
            .is_some_and(|unit| config.windows_runtime.command_ended(unit))
    }
    fn collect_changes(
        &self,
        _config: &Config,
        trees: &Trees,
        job: &Job,
    ) -> io::Result<Option<Vec<String>>> {
        let path = trees
            .state
            .join("jobs")
            .join(job.id.to_string())
            .join("windows-changes.json");
        if !path.exists() {
            return Ok(None);
        }
        let collected: Vec<String> = read_json(&path)?;
        Ok(Some(
            collected
                .iter()
                .filter_map(|member| checkout_relative(job.key(), member))
                .collect(),
        ))
    }
    fn reconcile(&self, config: &Config, _interrupted: &[Job]) -> io::Result<Vec<Uuid>> {
        vm::cleanup_orphans(config)?;
        config
            .windows
            .as_ref()
            .expect("validated Windows config")
            .caches()
            .reconcile()?;
        Ok(Vec::new())
    }
}

pub(crate) fn guest_agent_refusal(
    readiness: Option<&WindowsGuestAgentReadiness>,
) -> Option<(RefusalReason, String)> {
    match readiness {
        Some(readiness) if !readiness.ready => Some((
            RefusalReason::RequestRejected,
            readiness
                .detail
                .clone()
                .unwrap_or_else(|| "windows guest agent is not ready".into()),
        )),
        None => Some((
            RefusalReason::RequestRejected,
            "windows_guest_agent_not_ready identity_check_missing".into(),
        )),
        Some(_) => None,
    }
}

#[cfg(test)]
mod guest_agent_readiness_tests {
    use super::*;

    #[test]
    fn guest_agent_readiness_covers_match_mismatch_and_missing_record() {
        let release = "A".repeat(64);
        let matched = guest_agent_readiness(Some(&release), &release);
        assert!(matched.ready);
        assert_eq!(
            matched.parent_agent_sha256.as_deref(),
            Some(release.as_str())
        );
        assert_eq!(matched.release_agent_sha256, release);
        assert!(matched.detail.is_none());

        let parent = "B".repeat(64);
        let mismatch = guest_agent_readiness(Some(&parent), &"A".repeat(64));
        assert!(!mismatch.ready);
        let detail = mismatch.detail.unwrap();
        assert!(detail.contains(&format!("parent_agent_sha256={parent}")));
        assert!(detail.contains(&format!("release_agent_sha256={}", "A".repeat(64))));

        let missing = guest_agent_readiness(None, &"A".repeat(64));
        assert!(!missing.ready);
        let detail = missing.detail.unwrap();
        assert!(detail.contains("parent_agent_sha256=missing"));
        assert!(detail.contains(&format!("release_agent_sha256={}", "A".repeat(64))));
    }

    #[test]
    fn guest_agent_mismatch_refuses_before_job_start_with_both_hashes() {
        let parent = "B".repeat(64);
        let release = "A".repeat(64);
        let readiness = guest_agent_readiness(Some(&parent), &release);
        let refusal = guest_agent_refusal(Some(&readiness)).unwrap();
        assert_eq!(refusal.0, RefusalReason::RequestRejected);
        assert!(refusal.1.contains(&parent));
        assert!(refusal.1.contains(&release));
        assert!(
            guest_agent_refusal(Some(&guest_agent_readiness(Some(&release), &release))).is_none()
        );
        assert!(guest_agent_refusal(None).is_some());
    }
}
