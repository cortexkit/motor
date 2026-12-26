//! Deleting checkout disks that no job has used for 30 days.
//!
//! Between jobs no runner lives on such a disk, so the host has to count. It
//! counts only time in which it was running and saw the disk idle: the server
//! may have been off, or its clock may have jumped, and neither may delete every
//! checkout at once.
use super::*;

/// How many disks one pass deletes. The helper starts no VM while it deletes one.
const PER_PASS: usize = 2;

/// Differences between the clock and the time that really passed only count from
/// here on. Restarting the host for an update takes minutes.
const UNSEEN_MS: u64 = 60 * 60 * 1000;

/// When a disk that the helper could not delete is tried again.
const RETRY_MS: u64 = 60 * 60 * 1000;

pub(crate) struct UnusedDisks {
    began: std::time::Instant,
    progress: Mutex<Progress>,
}

#[derive(Default)]
struct Progress {
    /// The server's clock at one moment, and how long this process had been
    /// running then.
    clock: Option<(u64, u64)>,
    /// Disks whose deletion failed, and the running time of the next attempt.
    retries: BTreeMap<String, u64>,
}

impl Default for UnusedDisks {
    fn default() -> Self {
        Self {
            began: std::time::Instant::now(),
            progress: Mutex::default(),
        }
    }
}

impl Runtime {
    pub(super) fn delete_unused_disks(&self, now_ms: u64) -> Result<()> {
        let running_ms = self.unused_disks.began.elapsed().as_millis() as u64;
        self.delete_unused_disks_at(now_ms, running_ms)
    }

    /// `running_ms` is how long this process has been running, by a clock that
    /// nobody can set.
    pub(super) fn delete_unused_disks_at(&self, now_ms: u64, running_ms: u64) -> Result<()> {
        // Another tick may be deleting a disk, which can take the helper long.
        let mut progress = match self.unused_disks.progress.try_lock() {
            Ok(progress) => progress,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(()),
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("unused disks"),
        };
        let due = {
            let mut host = self.host.lock().expect("host lock");
            let (clock, running) = progress.clock.unwrap_or_else(|| {
                // The time since the previous process was last alive is unseen.
                let alive = host.prior_alive_ms;
                (if alive == 0 { now_ms } else { alive }, running_ms)
            });
            let expected = clock.saturating_add(running_ms.saturating_sub(running));
            let unseen = now_ms.saturating_sub(expected);
            let unseen = if unseen < UNSEEN_MS { 0 } else { unseen };
            host.correct_last_disk_use(unseen, now_ms)?;
            if unseen > 0 {
                tracing::info!(unseen_ms = unseen, "unused_disk_clock_corrected");
            }
            let keep = unseen == 0 && expected.saturating_sub(now_ms) < UNSEEN_MS;
            progress.clock = Some(if keep {
                (clock, running)
            } else {
                (now_ms, running_ms)
            });
            host.unused_disks(now_ms)
        };
        progress.retries.retain(|id, _| due.contains(id));
        let due: Vec<_> = due
            .into_iter()
            .filter(|id| progress.retries.get(id).is_none_or(|at| running_ms >= *at))
            .take(PER_PASS)
            .collect();
        for id in due {
            let begun = self
                .host
                .lock()
                .expect("host lock")
                .begin_unused_workspace_deletion(&id, now_ms)?;
            let Some((deletion, age_ms)) = begun else {
                continue;
            };
            // The stored intent keeps jobs off the disk while the helper works
            // without the host lock.
            if let Err(error) = deletion.delete(&*self.control) {
                tracing::warn!(disk_id = id, error = %format_args!("{error:#}"), "unused_workspace_disk_kept");
                progress
                    .retries
                    .insert(id, running_ms.saturating_add(RETRY_MS));
                continue;
            }
            let mut host = self.host.lock().expect("host lock");
            // An eviction can have finished it meanwhile, and the record of a
            // deleted disk can be gone.
            if host.snapshot.per_job.disks.contains_key(&id) {
                host.finish_workspace_deletion(&deletion)?;
            }
            tracing::info!(
                disk_id = id,
                unused_days = age_ms / (24 * 60 * 60 * 1000),
                "unused_workspace_disk_deleted"
            );
        }
        Ok(())
    }
}
