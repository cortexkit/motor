//! What a registered host advertises in its heartbeat, and the storage refusal
//! latch that zeroes part of it. The broker places leases only on hosts whose
//! `free_vcpus` and `free_mem_mib` cover the job, so these values decide where
//! work goes, while [`Host::claim`] stays the real admission gate.
use super::{Host, LeaseState};
use crate::capacity::Capacity;
use crate::config::HostSettings;

/// A host memory sample older than this is not used (two heartbeat intervals).
pub const MEMORY_FRESH_MS: u64 = 30_000;

/// The storage refusal latch. While it is set, new leases are refused and the
/// heartbeat advertises no free vCPUs. It sets when free bytes fall below the
/// threshold or cannot be measured, and clears only when a successful probe
/// finds the threshold plus `storage_margin_bytes` free.
pub(crate) struct StorageLatch {
    /// Only a registered host started by `main` enforces the latch; tests
    /// and the provider sandbox construct hosts without it.
    enforced: bool,
    latched: bool,
    /// Set once per low period, so `host_storage_low` is logged once (only
    /// an enforcing host logs it).
    low_logged: bool,
}
impl Default for StorageLatch {
    fn default() -> Self {
        // A host starts latched, so a restart cannot skip the hysteresis.
        Self {
            enforced: false,
            latched: true,
            low_logged: false,
        }
    }
}

impl Host {
    /// Turns on the storage refusal for a registered host. The latch is
    /// already set, so nothing is admitted until a probe clears it.
    pub fn enforce_storage(&mut self) {
        self.storage.enforced = true;
    }
    /// Whether this host enforces the storage refusal at all.
    pub fn storage_enforced(&self) -> bool {
        self.storage.enforced
    }
    /// Whether new leases are refused because host storage is low or unknown.
    pub fn storage_refusing(&self) -> bool {
        self.storage.enforced && self.storage.latched
    }
    /// Records one probe of the capacity file and of free bytes on the host
    /// storage filesystem, and moves the latch. A failed probe, an unusable
    /// capacity file or free bytes below the threshold set it; it clears only
    /// at or above the threshold plus `storage_margin_bytes`.
    pub fn observe_storage(
        &mut self,
        capacity: Result<Capacity, String>,
        free_bytes: Result<u64, String>,
    ) {
        let measured = capacity.and_then(|capacity| {
            let free = free_bytes?;
            let threshold = capacity.storage_margin_bytes;
            let release = threshold
                .checked_add(capacity.storage_margin_bytes)
                .ok_or("storage release point overflows")?;
            Ok((free, threshold, release))
        });
        match measured {
            Err(detail) => self.storage_low(&detail),
            Ok((free, threshold, _)) if free < threshold => {
                self.storage_low(&format!("free_bytes={free} threshold_bytes={threshold}"))
            }
            Ok((free, threshold, release)) if self.storage.latched && free >= release => {
                self.storage.latched = false;
                self.storage.low_logged = false;
                if self.storage.enforced {
                    tracing::info!(
                        free_bytes = free,
                        threshold_bytes = threshold,
                        release_bytes = release,
                        "host_storage_recovered"
                    );
                }
            }
            Ok(_) => {}
        }
    }
    fn storage_low(&mut self, detail: &str) {
        self.storage.latched = true;
        if !self.storage.low_logged {
            self.storage.low_logged = true;
            if self.storage.enforced {
                tracing::warn!(detail, "host_storage_low");
            }
        }
    }

    pub(crate) fn warm_workspaces(&self) -> Vec<motor_lease::WarmVm> {
        match &self.settings {
            HostSettings::LocalRunner(settings) => self.local_runner_warm_workspaces(settings),
            HostSettings::PerJob(_) => self.job_warm_workspaces(),
            HostSettings::Sandbox { .. } => Vec::new(),
        }
    }

    fn local_runner_warm_workspaces(
        &self,
        settings: &crate::config::LocalRunnerSettings,
    ) -> Vec<motor_lease::WarmVm> {
        #[derive(Default)]
        struct Attribution<'a> {
            subject: Option<&'a str>,
            conflicting: bool,
            admitted: bool,
            busy: bool,
        }

        let Some(status) = &self.local_runner_status else {
            return Vec::new();
        };
        if status.warm.is_empty() {
            return Vec::new();
        }
        let mut owners: std::collections::BTreeMap<&str, Attribution<'_>> = status
            .warm
            .iter()
            .map(|hash| (hash.as_str(), Attribution::default()))
            .collect();
        for lease in self.snapshot.leases.values() {
            if !lease.delivered || lease.tenant != crate::local_runner::RUNNER_KEY {
                continue;
            }
            let Some(owner) = lease
                .claims
                .workspace_key_hash
                .as_deref()
                .and_then(|hash| owners.get_mut(hash))
            else {
                continue;
            };
            let sub = lease.claims.sub.as_str();
            // The runner knows only hashes, not broker subjects. A delivered
            // lease from another subject makes a hash ambiguous even if the
            // host hasn't yet seen whether the runner admitted that lease.
            owner.conflicting |= *owner.subject.get_or_insert(sub) != sub;
            let busy = matches!(lease.state, LeaseState::Admitted | LeaseState::Started);
            owner.busy |= busy;
            owner.admitted |= busy || lease.started_at_ms.is_some();
        }
        // Walk the runner's newest-first list, removing duplicate hashes.
        status
            .warm
            .iter()
            .filter_map(|hash| {
                let owner = owners.remove(hash.as_str())?;
                let subject = owner.subject?;
                (owner.admitted
                    && !owner.conflicting
                    && crate::wire::account(subject)
                    && settings.accounts.iter().any(|allowed| allowed == subject))
                .then(|| motor_lease::WarmVm {
                    tenant: subject.to_owned(),
                    workspace_key_hash: hash.clone(),
                    vm: "local-runner".into(),
                    busy: owner.busy,
                })
            })
            .collect()
    }
}
