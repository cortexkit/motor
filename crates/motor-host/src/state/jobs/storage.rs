//! Host-space promises. Filesystem free space already charges all physical
//! blocks, including shared checkout blocks and legacy tenant disks. Only exclusive
//! workspace extents reduce the promise: overwriting a shared extent needs a
//! new block. The filesystem, not an individual clone, owns that shared charge.
use super::*;
use crate::state::Snapshot;
use std::sync::Arc;
#[cfg(unix)]
use std::time::{Duration, Instant};

// Limit time under the host lock so heartbeats and reattaches can make progress.
#[cfg(unix)]
const WORKSPACE_EVICTION_BUDGET: Duration = Duration::from_secs(10);

/// A checkout disk that no job has used for this long is deleted, so that source
/// nobody builds any more doesn't stay on the server. A runner that lives on
/// between jobs does the same with its repositories.
#[cfg(unix)]
pub(crate) const UNUSED_DISK_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// A last use this far ahead of the clock was written by a wrong clock. Less is
/// only a job that ended while a tick was under way.
#[cfg(unix)]
const CLOCK_SLACK_MS: u64 = 60_000;

pub const REPLAY_BYTES: u64 = 64 * 1024 * 1024;
pub const RETURN_BYTES: u64 = 128 * 1024 * 1024;
/// Space for both copies of the atomic index, terminal frames and block rounding.
/// The replay store must bound output and index growth within these allowances;
/// admission accounting does not itself enforce the frame store's write limits.
pub const REPLAY_RECORD_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const REPLAY_SEGMENT_BYTES: u64 = 1024 * 1024;
pub const REPLAY_RESERVATION_BYTES: u64 =
    REPLAY_BYTES + REPLAY_SEGMENT_BYTES + REPLAY_RECORD_BYTES + RETURN_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayCompletion {
    Terminal,
    Quarantined,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Disk {
    pub cap_bytes: u64,
    pub last_used_ms: u64,
    pub growth_reservation_bytes: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub evicting: bool,
    /// Closure owns the retry schedule for this deletion intent, not eviction.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closure_deletion: bool,
}
impl Disk {
    pub fn new(cap_bytes: u64, last_used_ms: u64) -> Self {
        Self {
            cap_bytes,
            last_used_ms,
            growth_reservation_bytes: cap_bytes,
            evicting: false,
            closure_deletion: false,
        }
    }
}

impl WorkspaceDisk {
    pub(crate) fn workspace_deletion_pending(&self) -> bool {
        !self.deleted || self.storage.as_ref().is_some_and(|s| s.evicting)
    }

    pub(crate) fn workspace_deletion_idle(&self) -> bool {
        self.attached_job.is_none() && self.queue.is_empty() && self.recovery.is_none()
    }
}

#[cfg(unix)]
pub(crate) struct WorkspaceDeletion {
    account: String,
    disk_id: String,
}

#[cfg(unix)]
impl WorkspaceDeletion {
    pub(crate) fn delete(&self, control: &dyn crate::helper::Control) -> anyhow::Result<()> {
        control.delete_workspace(&self.account, &self.disk_id)
    }
}

#[derive(Serialize)]
#[cfg(unix)]
pub(crate) struct OperatorReservation {
    owner: String,
    bytes: u64,
    expires_at_ms: u64,
}

#[cfg(unix)]
pub(crate) enum StorageCheck {
    Available {
        free_bytes: u64,
        threshold_bytes: u64,
        reserved_bytes: u64,
    },
    Short(u64),
}

impl Host {
    #[cfg(unix)]
    pub(crate) fn job_relayed_run(&mut self, job: &str, has_returns: bool) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let execution = next
            .per_job
            .executions
            .get_mut(job)
            .ok_or(Error::Refused(crate::state::Refusal::Auth))?;
        if execution.relayed_return_paths.is_none() {
            execution.relayed_return_paths = Some(has_returns);
            self.save(next)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn job_run_accepted(&mut self, job: &str) -> Result<u64, Error> {
        let mut next = self.snapshot.clone();
        let execution = next
            .per_job
            .executions
            .get_mut(job)
            .ok_or(Error::Refused(crate::state::Refusal::Auth))?;
        let returns = if execution.relayed_return_paths == Some(false) {
            0
        } else {
            RETURN_BYTES
        };
        if !execution.ended {
            execution.replay_reservation_bytes =
                Some(REPLAY_RESERVATION_BYTES - RETURN_BYTES + returns);
        }
        self.save(next)?;
        Ok(returns)
    }
    pub fn set_job_storage(&mut self, control: Arc<dyn crate::helper::Control>) {
        self.job_storage = Some(control);
    }

    #[cfg(unix)]
    fn expire_operator_storage(&mut self, now_ms: u64) {
        self.operator_storage_reservations
            .retain(|_, reservation| reservation.expires_at_ms > now_ms);
    }

    #[cfg(unix)]
    pub(crate) fn operator_storage_reservations(
        &mut self,
        now_ms: u64,
    ) -> Vec<&OperatorReservation> {
        self.expire_operator_storage(now_ms);
        self.operator_storage_reservations.values().collect()
    }

    #[cfg(unix)]
    pub(crate) fn release_operator_storage(&mut self, owner: &str, now_ms: u64) {
        self.expire_operator_storage(now_ms);
        self.operator_storage_reservations.remove(owner);
    }

    #[cfg(unix)]
    pub(crate) fn reserve_operator_storage(
        &mut self,
        owner: &str,
        bytes: u64,
        ttl_s: u64,
        now_ms: impl Fn() -> u64,
    ) -> Result<StorageCheck, Error> {
        if !self.storage_enforced() {
            return Err(Error::Refused(crate::state::Refusal::HostFull));
        }
        let mut next = self.snapshot.clone();
        let check = self
            .check_storage(&mut next, "", now_ms(), Some((owner, bytes)), Instant::now)
            .map_err(|e| e.error)?;
        if matches!(check, StorageCheck::Available { .. }) {
            // Start the TTL after eviction: a slow helper must not consume
            // the time the operator asked to reserve for the build.
            self.operator_storage_reservations.insert(
                owner.into(),
                OperatorReservation {
                    owner: owner.into(),
                    bytes,
                    expires_at_ms: now_ms().saturating_add(ttl_s * 1000),
                },
            );
        }
        Ok(check)
    }

    #[cfg(unix)]
    pub(crate) fn quarantine_workspace(&mut self, job: &str) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        super::recovery::quarantine(&mut next, job);
        self.save(next)
    }

    #[cfg(unix)]
    pub(crate) fn job_replay_closed(
        &mut self,
        job: &str,
        completion: ReplayCompletion,
    ) -> Result<(), Error> {
        let Some(execution) = self.snapshot.per_job.executions.get(job) else {
            return Ok(());
        };
        if execution.replay_completion == Some(completion)
            && execution.final_replay_reservation_bytes.is_none()
        {
            return Ok(());
        }
        let mut next = self.snapshot.clone();
        let execution = next.per_job.executions.get_mut(job).unwrap();
        execution.replay_completion = Some(completion);
        execution.final_replay_reservation_bytes = None;
        self.save(next)
    }

    pub(super) fn reserve_job_storage(
        &mut self,
        next: &mut Snapshot,
        disk_id: &str,
        now_ms: u64,
    ) -> Result<(), ClaimError> {
        let HostSettings::PerJob(settings) = &self.settings else {
            unreachable!()
        };
        let default_cap = settings.workspace_disk_cap_bytes;
        let disk = next.per_job.disks.get_mut(disk_id).unwrap();
        let storage = disk
            .storage
            .get_or_insert_with(|| Disk::new(default_cap, now_ms));
        storage.last_used_ms = storage.last_used_ms.max(now_ms);
        // A disk made under a lower cap grows to the configured one when a job
        // claims it; the helper extends the file before boot. Caps never
        // shrink: the helper refuses a disk larger than the size it is asked
        // for, and the guest filesystem cannot shrink.
        storage.cap_bytes = storage.cap_bytes.max(default_cap);
        storage.growth_reservation_bytes = storage
            .cap_bytes
            .min(settings.workspace_growth_reservation_bytes);
        self.reserve_storage(next, disk_id, now_ms)
    }

    #[cfg(unix)]
    pub(crate) fn reserve_storage(
        &mut self,
        next: &mut Snapshot,
        protected: &str,
        now_ms: u64,
    ) -> Result<(), ClaimError> {
        // Sandboxes without the registered-host storage gate still persist the
        // same promises. Registered hosts never admit without trusted probes.
        if !self.storage_enforced() {
            return Ok(());
        }
        match self.check_storage(next, protected, now_ms, None, Instant::now)? {
            StorageCheck::Available { .. } => Ok(()),
            StorageCheck::Short(_) => Err(RefusalCause::Storage.into()),
        }
    }

    #[cfg(unix)]
    pub(crate) fn check_storage(
        &mut self,
        next: &mut Snapshot,
        protected: &str,
        now_ms: u64,
        replacement: Option<(&str, u64)>,
        monotonic_now: impl Fn() -> Instant,
    ) -> Result<StorageCheck, ClaimError> {
        let eviction_deadline = monotonic_now() + WORKSPACE_EVICTION_BUDGET;
        let HostSettings::PerJob(settings) = &self.settings else {
            return Err(RefusalCause::Storage.into());
        };
        let default_cap = settings.workspace_disk_cap_bytes;
        let growth_bound = settings.workspace_growth_reservation_bytes;
        self.expire_operator_storage(now_ms);
        // Count a replacement in place of the owner's old promise without
        // changing what is held if the new request cannot be admitted.
        let operator_bytes = self
            .operator_storage_reservations
            .iter()
            .filter(|(owner, _)| replacement.is_none_or(|(key, _)| *owner != key))
            .map(|(_, reservation)| u128::from(reservation.bytes))
            .sum::<u128>()
            + u128::from(replacement.map_or(0, |(_, bytes)| bytes));
        let control = self.job_storage.clone().ok_or(RefusalCause::Storage)?;
        let mut disk_and_image_bytes =
            super::images::reserved_bytes(&next.per_job).ok_or(RefusalCause::Storage)?;
        // Removing an idle disk can only increase active disks' exclusive
        // usage. A measurement before eviction can only over-reserve growth.
        // Idle records are left out before anything takes one mutably, because
        // that copies the record, with its list of up to 4,096 Git commits,
        // into the snapshot being checked.
        let active: Vec<String> = next
            .per_job
            .disks
            .open()
            .filter(|(_, disk)| {
                !disk.deleted
                    && (disk.attached_job.is_some()
                        || !disk.queue.is_empty()
                        || disk.recovery.is_some())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in active {
            let disk = &next.per_job.disks[&id];
            let cap = disk.storage.as_ref().map_or(default_cap, |s| s.cap_bytes);
            let exclusive = control
                .workspace_usage(&disk.sub, &id)
                .ok()
                .flatten()
                .unwrap_or(0)
                .min(cap);
            let growth = (cap - exclusive).min(growth_bound);
            if disk
                .storage
                .as_ref()
                .is_none_or(|s| s.growth_reservation_bytes != growth)
            {
                let disk = next.per_job.disks.get_mut(&id).unwrap();
                disk.storage
                    .get_or_insert_with(|| Disk::new(cap, now_ms))
                    .growth_reservation_bytes = growth;
            }
            disk_and_image_bytes = disk_and_image_bytes
                .checked_add(growth)
                .ok_or(RefusalCause::Storage)?;
        }
        let mut attempted = std::collections::BTreeSet::new();
        let mut zero_byte_evictions = 0;
        loop {
            let mut reserved = disk_and_image_bytes;
            for (job, execution) in &next.per_job.executions {
                if execution.ended {
                    reserved = reserved
                        .checked_add(execution.final_replay_reservation_bytes.unwrap_or(0))
                        .ok_or(RefusalCause::Storage)?;
                    continue;
                }
                let bound = execution
                    .replay_reservation_bytes
                    .unwrap_or(REPLAY_RESERVATION_BYTES);
                let allocated = self
                    .journal_directory()
                    .and_then(|root| crate::replay::allocated_bytes(&root, job).ok())
                    .unwrap_or(0);
                reserved = reserved
                    .checked_add(bound.saturating_sub(allocated))
                    .ok_or(RefusalCause::Storage)?;
                // Queued input is host-owned too and may coexist with replay.
                reserved = reserved
                    .checked_add(crate::jobs::SPOOL_LIMIT)
                    .ok_or(RefusalCause::Storage)?;
            }
            // Measure allocations before free space. Growth between probes then
            // only over-reserves; reversing the order could credit it twice.
            let capacity = control.capacity().map_err(|_| RefusalCause::Storage)?;
            let threshold = capacity.storage_margin_bytes;
            let free = control
                .available_bytes()
                .map_err(|_| RefusalCause::Storage)?;
            let reserved = u128::from(reserved) + operator_bytes;
            let required = u128::from(threshold) + reserved;
            if u128::from(free) >= required {
                return Ok(StorageCheck::Available {
                    free_bytes: free,
                    threshold_bytes: threshold,
                    reserved_bytes: reserved as u64,
                });
            }
            // Always make one eviction per check, so a check whose disk
            // measurements use up the budget still frees space.
            if !attempted.is_empty() && monotonic_now() >= eviction_deadline {
                tracing::info!(
                    attempted = attempted.len(),
                    zero_byte_evictions,
                    "workspace_disk_eviction_budget_exhausted"
                );
            } else if self.evict_job_storage(
                next,
                protected,
                &*control,
                &mut attempted,
                &mut zero_byte_evictions,
            )? {
                continue;
            }
            // A request can exceed the size representable by the reply
            // once the threshold and existing promises are added to it.
            let short = required - u128::from(free);
            return Ok(StorageCheck::Short(
                u64::try_from(short).unwrap_or(u64::MAX),
            ));
        }
    }

    #[cfg(windows)]
    pub(crate) fn reserve_storage(
        &mut self,
        _: &mut Snapshot,
        _: &str,
        _: u64,
    ) -> Result<(), ClaimError> {
        Err(RefusalCause::Storage.into())
    }

    #[cfg(unix)]
    fn evict_job_storage(
        &mut self,
        next: &mut Snapshot,
        protected: &str,
        control: &dyn crate::helper::Control,
        attempted: &mut std::collections::BTreeSet<String>,
        zero_byte_evictions: &mut usize,
    ) -> Result<bool, ClaimError> {
        let idle = self
            .snapshot
            .per_job
            .disks
            .iter()
            .filter(|(id, disk)| {
                id.as_str() != protected
                    && !attempted.contains(id.as_str())
                    && self.disk_deletable(id, disk)
            })
            .min_by_key(|(id, disk)| (disk.storage.as_ref().map_or(0, |s| s.last_used_ms), *id));
        let Some((id, _)) = idle else {
            return Ok(false);
        };
        let id = id.clone();
        attempted.insert(id.clone());
        let before = control
            .available_bytes()
            .map_err(|_| RefusalCause::Storage)?;
        let deletion = self.begin_workspace_deletion(&id, false)?;
        next.per_job
            .disks
            .insert(id.clone(), self.snapshot.per_job.disks[&id].clone());
        if let Err(error) = deletion.delete(control) {
            // The helper may still hold a VM the host has not re-adopted.
            // Try other safe victims, but keep this disk marked deleted and
            // evicting so deletion can be retried.
            tracing::warn!(disk_id = id, %error, "workspace_disk_eviction_deferred");
            return Ok(true);
        }
        self.finish_workspace_deletion(&deletion)?;
        next.per_job
            .disks
            .insert(id.clone(), self.snapshot.per_job.disks[&id].clone());
        let after = control
            .available_bytes()
            .map_err(|_| RefusalCause::Storage)?;
        let bytes_freed = after.saturating_sub(before);
        *zero_byte_evictions += usize::from(bytes_freed == 0);
        tracing::info!(disk_id = id, bytes_freed, "workspace_disk_evicted");
        Ok(true)
    }

    /// Whether nothing uses this checkout disk or waits for it, so that its
    /// files may go. A closed account's disks go with the account instead.
    #[cfg(unix)]
    fn disk_deletable(&self, id: &str, disk: &WorkspaceDisk) -> bool {
        disk.workspace_deletion_pending()
            && disk.workspace_deletion_idle()
            && !disk.storage.as_ref().is_some_and(|s| s.closure_deletion)
            && !disk.quarantined
            && !self
                .snapshot
                .per_job
                .executions
                .open()
                .any(|(_, e)| !e.ended && e.disk_id == id)
    }

    /// Moves the last use of every idle disk forward by the time in which this
    /// host did not see it idle. An unknown last use, or one in the future,
    /// becomes now.
    #[cfg(unix)]
    pub(crate) fn correct_last_disk_use(
        &mut self,
        unseen_ms: u64,
        now_ms: u64,
    ) -> Result<(), Error> {
        let HostSettings::PerJob(settings) = &self.settings else {
            return Ok(());
        };
        let cap = settings.workspace_disk_cap_bytes;
        let corrections: Vec<_> = self
            .snapshot
            .per_job
            .disks
            .iter()
            .filter(|(_, disk)| disk.workspace_deletion_pending() && disk.workspace_deletion_idle())
            .filter_map(|(id, disk)| {
                let last = disk.storage.as_ref().map_or(0, |s| s.last_used_ms);
                let moved = last.saturating_add(unseen_ms);
                let corrected = if last == 0 || moved > now_ms.saturating_add(CLOCK_SLACK_MS) {
                    now_ms
                } else {
                    moved
                };
                (corrected != last).then(|| (id.clone(), corrected))
            })
            .collect();
        if corrections.is_empty() {
            return Ok(());
        }
        let mut next = self.snapshot.clone();
        for (id, last_used_ms) in corrections {
            let disk = next.per_job.disks.get_mut(&id).expect("listed disk");
            disk.storage
                .get_or_insert_with(|| Disk {
                    growth_reservation_bytes: 0,
                    ..Disk::new(cap, last_used_ms)
                })
                .last_used_ms = last_used_ms;
        }
        self.save(next)
    }

    /// How long ago a job last used this disk, if that is long enough for the
    /// disk to go and nothing needs it, not even a copy being made from it.
    #[cfg(unix)]
    fn unused_disk_age_ms(&self, id: &str, now_ms: u64) -> Option<u64> {
        let disk = self.snapshot.per_job.disks.get(id)?;
        let last = disk.storage.as_ref()?.last_used_ms;
        let age = now_ms.saturating_sub(last);
        (last != 0
            && age >= UNUSED_DISK_MS
            && !self.fork_holds.contains_key(id)
            && self.disk_deletable(id, disk))
        .then_some(age)
    }

    /// The disks that no job has used for `UNUSED_DISK_MS`, oldest first.
    #[cfg(unix)]
    pub(crate) fn unused_disks(&self, now_ms: u64) -> Vec<String> {
        let mut unused: Vec<_> = self
            .snapshot
            .per_job
            .disks
            .keys()
            .filter_map(|id| Some((self.unused_disk_age_ms(id, now_ms)?, id)))
            .collect();
        unused.sort_by(|(a_age, a), (b_age, b)| b_age.cmp(a_age).then_with(|| a.cmp(b)));
        unused.into_iter().map(|(_, id)| id.clone()).collect()
    }

    /// Fences the disk from every job if it is still unused, and returns its age.
    #[cfg(unix)]
    pub(crate) fn begin_unused_workspace_deletion(
        &mut self,
        id: &str,
        now_ms: u64,
    ) -> Result<Option<(WorkspaceDeletion, u64)>, Error> {
        let Some(age) = self.unused_disk_age_ms(id, now_ms) else {
            return Ok(None);
        };
        Ok(Some((self.begin_workspace_deletion(id, false)?, age)))
    }

    #[cfg(unix)]
    pub(crate) fn begin_closed_workspace_deletion(
        &mut self,
        account: &str,
        id: &str,
    ) -> Result<Option<WorkspaceDeletion>, Error> {
        if !self.snapshot.per_job.disks.get(id).is_some_and(|d| {
            d.sub == account && d.workspace_deletion_pending() && d.workspace_deletion_idle()
        }) {
            return Ok(None);
        }
        self.begin_workspace_deletion(id, true).map(Some)
    }

    #[cfg(unix)]
    fn begin_workspace_deletion(
        &mut self,
        id: &str,
        closure_deletion: bool,
    ) -> Result<WorkspaceDeletion, Error> {
        let mut intent = self.snapshot.clone();
        let disk = intent.per_job.disks.get_mut(id).unwrap();
        let deletion = WorkspaceDeletion {
            account: disk.sub.clone(),
            disk_id: id.into(),
        };
        disk.deleted = true;
        disk.quarantined = false;
        disk.have.clear();
        let storage = disk.storage.get_or_insert_with(|| Disk::new(0, 0));
        storage.evicting = true;
        storage.closure_deletion = closure_deletion;
        storage.growth_reservation_bytes = 0;
        // Save this before the helper deletes anything, so neither placement
        // nor `have` replies can pick the disk again. A crash leaves an
        // idempotent deletion intent, never a reusable disk.
        self.save(intent)?;
        Ok(deletion)
    }

    #[cfg(unix)]
    pub(crate) fn finish_workspace_deletion(
        &mut self,
        deletion: &WorkspaceDeletion,
    ) -> Result<(), Error> {
        let mut done = self.snapshot.clone();
        let storage = done
            .per_job
            .disks
            .get_mut(&deletion.disk_id)
            .unwrap()
            .storage
            .as_mut()
            .unwrap();
        storage.evicting = false;
        storage.closure_deletion = false;
        self.save(done)
    }
}
