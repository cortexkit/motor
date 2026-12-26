//! A disk stays quarantined after its job ends and across host restarts.
use super::*;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Recovery {
    pub id: String,
    pub memory_debit_mib: u64,
    pub guest_ram_mib: u64,
    pub started_at_ms: Option<u64>,
    pub phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    /// In `Deleting`: stop this check and start another one, and keep the disk. A
    /// version that doesn't know the field deletes it, which was its rule.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub again: bool,
}

/// How often a check that failed without the guest's verdict is repeated.
#[cfg(unix)]
const FAILED_CHECK_RETRIES: u32 = 3;
/// The pause before the first repetition. Each further one is three times as long.
#[cfg(unix)]
const FAILED_CHECK_PAUSE_MS: u64 = 10_000;

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Retries {
    /// Repeated because nobody could look at the disk.
    #[serde(skip_serializing_if = "is_zero")]
    pub failed: u32,
    /// Repeated because the check ran out of time.
    #[serde(skip_serializing_if = "is_zero")]
    pub timed_out: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_before_ms: Option<u64>,
}
fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Why a check of a disk ended without a usable disk.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Unchecked {
    /// The guest looked and can't repair the disk.
    Broken,
    TimedOut,
    /// There is no verdict on the disk, for example after a lost connection.
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Reserved,
    Running,
    Stopping,
    Deleting,
}

pub(crate) fn quarantine(snapshot: &mut super::super::Snapshot, job: &str) {
    let e = &snapshot.per_job.executions[job];
    if e.boot_started {
        let disk = snapshot.per_job.disks.get_mut(&e.disk_id).unwrap();
        if disk.deleted {
            return;
        }
        disk.quarantined = true;
        disk.have.clear();
    }
}

impl Host {
    pub(crate) fn recovery_permits(&self) -> u32 {
        self.snapshot
            .per_job
            .disks
            .open()
            .filter_map(|(_, d)| d.recovery.as_ref())
            .filter(|r| r.holds_vm_capacity())
            .count() as u32
    }

    pub(crate) fn job_free_vcpus(&self, now_ms: u64) -> u64 {
        let Some(sample) = self.fresh_host_resources(now_ms) else {
            return 0;
        };
        let used = self
            .snapshot
            .per_job
            .executions
            .open()
            .map(|(_, e)| e)
            .filter(|e| !e.ended)
            .fold(self.recovery_permits(), |n, e| {
                n.saturating_add(e.claims.vcpus)
            });
        u64::from(sample.permit_budget.saturating_sub(used))
    }

    /// Reserve recovery ahead of later claims, but never steal admitted permits.
    #[cfg(unix)]
    pub(crate) fn reserve_recovery(&mut self, disk_id: &str, now_ms: u64) -> Result<(), Error> {
        let Some(disk) = self.snapshot.per_job.disks.get(disk_id) else {
            return Ok(());
        };
        if !disk.quarantined
            || disk.recovery.is_some()
            || disk.attached_job.is_some()
            || self.recovery_must_wait(disk_id, disk, now_ms)
            || self.is_closed(&disk.sub)
        {
            return Ok(());
        }
        let Some(owner) = self
            .snapshot
            .per_job
            .executions
            .values()
            .filter(|e| e.disk_id == disk_id && e.boot_started)
            .max_by_key(|e| e.boot_started_at_ms)
        else {
            return Ok(());
        };
        if self.job_free_vcpus(now_ms) == 0
            || self.job_free_mem_mib(now_ms) < owner.memory_debit_mib
        {
            return Ok(());
        }
        let recovery = Recovery {
            id: recovery_id(now_ms),
            memory_debit_mib: owner.memory_debit_mib,
            guest_ram_mib: owner.guest_ram_mib,
            started_at_ms: None,
            phase: Phase::Reserved,
            retry_after_ms: None,
            again: false,
        };
        let mut next = self.snapshot.clone();
        let disk = next.per_job.disks.get_mut(disk_id).unwrap();
        disk.have.clear();
        disk.recovery = Some(recovery);
        self.reserve_job_storage(&mut next, disk_id, now_ms)
            .map_err(|e| e.error)?;
        self.save(next)
    }

    #[cfg(unix)]
    fn recovery_must_wait(&self, disk_id: &str, disk: &WorkspaceDisk, now_ms: u64) -> bool {
        // A clock that was set back must not hold the disk for long.
        let longest = FAILED_CHECK_PAUSE_MS * 3u64.pow(FAILED_CHECK_RETRIES);
        let retries = disk.recovery_retries.as_ref();
        if retries
            .and_then(|retries| retries.not_before_ms)
            .is_some_and(|at| at > now_ms && at - now_ms <= longest)
        {
            return true;
        }
        // A check that ran out of time once gets its second try without the load of
        // others. After a crash of the server many disks are checked at once. So it
        // waits for the others, and the others wait for it. A check whose VM is gone
        // puts no load on the server, however long its disk still takes to go.
        let mut others = self.snapshot.per_job.disks.open().filter(|(id, other)| {
            *id != disk_id
                && other
                    .recovery
                    .as_ref()
                    .is_some_and(|recovery| recovery.memory_debit_mib != 0)
        });
        if disk.second_try() {
            others.next().is_some()
        } else {
            others.any(|(_, other)| other.second_try())
        }
    }

    /// Records that a check ended without a usable disk, and decides whether to
    /// check once more or to delete the disk. Returns the recovery to end.
    #[cfg(unix)]
    pub(crate) fn recovery_unchecked(
        &mut self,
        disk_id: &str,
        id: &str,
        why: Unchecked,
        now_ms: u64,
    ) -> Result<Recovery, Error> {
        let mut next = self.snapshot.clone();
        let disk = next
            .per_job
            .disks
            .get_mut(disk_id)
            .ok_or(Error::Refused(Refusal::Auth))?;
        let recovery = disk
            .recovery
            .as_mut()
            .filter(|recovery| recovery.id == id)
            .ok_or(Error::Refused(Refusal::Auth))?;
        // A late answer doesn't change what was decided.
        if recovery.phase == Phase::Deleting {
            return Ok(recovery.clone());
        }
        let retries = disk.recovery_retries.get_or_insert_with(Default::default);
        recovery.again = match why {
            Unchecked::Broken => false,
            Unchecked::TimedOut => {
                retries.timed_out += 1;
                retries.not_before_ms = None;
                retries.timed_out == 1
            }
            Unchecked::Failed => {
                retries.failed += 1;
                let pause = FAILED_CHECK_PAUSE_MS * 3u64.pow(retries.failed.min(4) - 1);
                retries.not_before_ms = Some(now_ms.saturating_add(pause));
                retries.failed <= FAILED_CHECK_RETRIES
            }
        };
        recovery.phase = Phase::Deleting;
        let recovery = recovery.clone();
        tracing::warn!(
            disk_id,
            recovery = id,
            ?why,
            again = recovery.again,
            failed = retries.failed,
            timed_out = retries.timed_out,
            "workspace_recovery_without_result"
        );
        disk.have.clear();
        disk.recovery_result = Some(
            match why {
                Unchecked::TimedOut => "timeout",
                Unchecked::Broken | Unchecked::Failed => "failed",
            }
            .into(),
        );
        self.save(next)?;
        Ok(recovery)
    }

    /// The VM of a check that gave no answer is gone. The disk stays quarantined,
    /// and the next free place starts a new check.
    #[cfg(unix)]
    pub(crate) fn recovery_again(&mut self, disk_id: &str) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        next.per_job.disks.get_mut(disk_id).unwrap().recovery = None;
        self.save(next)
    }

    #[cfg(unix)]
    pub(crate) fn recovery_phase(
        &mut self,
        disk_id: &str,
        id: &str,
        phase: Phase,
        at_ms: u64,
        result: Option<&str>,
    ) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let disk = next
            .per_job
            .disks
            .get_mut(disk_id)
            .ok_or(Error::Refused(Refusal::Auth))?;
        let r = disk
            .recovery
            .as_mut()
            .ok_or(Error::Refused(Refusal::Auth))?;
        if r.id != id {
            return Err(Error::Refused(Refusal::Auth));
        }
        if phase == Phase::Running
            && r.phase == Phase::Reserved
            && (self.job_free_vcpus(at_ms) == 0
                || self.job_free_mem_mib(at_ms) < r.memory_debit_mib)
        {
            return Err(Error::Refused(Refusal::HostFull));
        }
        // A late guest reply may not reverse a timeout or deletion decision.
        if r.phase == Phase::Deleting && phase != Phase::Deleting {
            return Ok(());
        }
        r.phase = phase;
        if phase == Phase::Running {
            r.started_at_ms.get_or_insert(at_ms);
        }
        disk.have.clear();
        if let Some(result) = result {
            disk.recovery_result = Some(result.into());
        }
        self.save(next)
    }

    #[cfg(unix)]
    pub(crate) fn recovery_retry(&mut self, disk_id: &str, now_ms: u64) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        next.per_job
            .disks
            .get_mut(disk_id)
            .unwrap()
            .recovery
            .as_mut()
            .unwrap()
            .retry_after_ms = Some(now_ms.saturating_add(5000));
        self.save(next)
    }

    /// A stopped recovery may still have filesystem cleanup to retry. Its VM
    /// cannot consume memory or CPU while a different holder blocks deletion.
    #[cfg(unix)]
    pub(crate) fn recovery_vm_released(&mut self, disk_id: &str) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let recovery = next
            .per_job
            .disks
            .get_mut(disk_id)
            .unwrap()
            .recovery
            .as_mut()
            .unwrap();
        if recovery.memory_debit_mib == 0 {
            return Ok(());
        }
        recovery.memory_debit_mib = 0;
        self.save(next)
    }

    #[cfg(unix)]
    pub(crate) fn recovery_finished(&mut self, disk_id: &str, deleted: bool) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let disk = next.per_job.disks.get_mut(disk_id).unwrap();
        disk.have.clear();
        disk.recovery = None;
        disk.recovery_retries = None;
        disk.quarantined = false;
        disk.deleted = deleted;
        if let Some(storage) = &mut disk.storage {
            if disk.queue.is_empty() {
                storage.growth_reservation_bytes = 0;
            }
        }
        if deleted && !disk.queue.is_empty() {
            let mut fresh = disk.clone();
            fresh.deleted = false;
            fresh.recovery_result = None;
            if let Some(storage) = &mut fresh.storage {
                storage.growth_reservation_bytes = storage.cap_bytes;
            }
            let queued = std::mem::take(&mut disk.queue);
            if let Some(storage) = &mut disk.storage {
                storage.growth_reservation_bytes = 0;
            }
            let fresh_id = format!("ws-{:032x}", rand::random::<u128>());
            for job in queued {
                next.per_job.executions.get_mut(&job).unwrap().disk_id = fresh_id.clone();
            }
            next.per_job.disks.insert(fresh_id, fresh);
        }
        self.save(next)
    }
}

impl WorkspaceDisk {
    /// Whether this disk's check has run out of time once.
    #[cfg(unix)]
    fn second_try(&self) -> bool {
        self.recovery_retries
            .as_ref()
            .is_some_and(|retries| retries.timed_out > 0)
    }
}

impl Recovery {
    pub(crate) fn holds_vm_capacity(&self) -> bool {
        self.phase != Phase::Reserved && self.memory_debit_mib != 0
    }
}

#[cfg(unix)]
fn recovery_id(now_ms: u64) -> String {
    let mut bytes = rand::random::<[u8; 16]>();
    bytes[..6].copy_from_slice(&now_ms.to_be_bytes()[2..]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}
