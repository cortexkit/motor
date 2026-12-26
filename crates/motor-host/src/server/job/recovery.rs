use super::*;
use crate::state::jobs::recovery::{Phase, Recovery};
use crate::state::jobs::WorkspaceDisk;
use std::sync::mpsc::{self, Receiver};

pub(in crate::server) struct Worker {
    starting: Arc<AtomicBool>,
    result: Receiver<Result<String>>,
}

/// The right to work on one disk's recovery, for one thread at a time. Its
/// steps talk to the root helper, which can take a minute to answer. They run
/// on a thread of their own, so the tick goes on to the other disks and to its
/// memory checks. Given up when dropped, also by a thread that panics.
struct Work {
    runtime: Arc<Runtime>,
    disk_id: String,
}

impl Work {
    /// `None` while a thread is already working on this disk.
    fn begin(runtime: &Arc<Runtime>, disk_id: &str) -> Option<Self> {
        let begun = runtime
            .recovery_work
            .lock()
            .expect("recovery work")
            .insert(disk_id.to_owned());
        begun.then(|| Self {
            runtime: runtime.clone(),
            disk_id: disk_id.to_owned(),
        })
    }

    /// Runs `step` on its own thread. A failed step is tried again later.
    fn run(self, now_ms: u64, step: impl FnOnce(&Runtime, &str) -> Result<()> + Send + 'static) {
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        std::thread::spawn(move || {
            let _dispatch = tracing::dispatcher::set_default(&dispatch);
            let work = self;
            if let Err(error) = step(&work.runtime, &work.disk_id) {
                if let Err(error) = work.runtime.defer_recovery(&work.disk_id, now_ms, &error) {
                    tracing::error!(disk_id = work.disk_id, %error, "workspace_recovery_retry_unsaved");
                }
            }
        });
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        self.runtime
            .recovery_work
            .lock()
            .expect("recovery work")
            .remove(&self.disk_id);
    }
}

impl Runtime {
    pub(super) fn tick_recoveries(self: &Arc<Self>, now_ms: u64) -> Result<()> {
        let disks: Vec<_> = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .disks
            .open()
            .filter(|(_, d)| d.quarantined)
            .map(|(id, _)| id.clone())
            .collect();
        let mut failure = None;
        for disk_id in disks {
            if let Err(error) = self.tick_recovery(&disk_id, now_ms) {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn tick_recovery(self: &Arc<Self>, disk_id: &str, now_ms: u64) -> Result<()> {
        // Taken before the disk's record is read, which the thread that had it
        // may have changed.
        let Some(work) = Work::begin(self, disk_id) else {
            return Ok(());
        };
        let (disk, timeout) = {
            let mut host = self.host.lock().expect("host lock");
            host.reserve_recovery(disk_id, now_ms)?;
            let crate::config::HostSettings::PerJob(settings) = &host.settings else {
                return Ok(());
            };
            let Some(disk) = host.snapshot.per_job.disks.get(disk_id) else {
                return Ok(());
            };
            (disk.clone(), settings.recovery_timeout_ms)
        };
        let Some(mut recovery) = disk.recovery.clone() else {
            return Ok(());
        };
        if recovery.retry_after_ms.is_some_and(|at| now_ms < at) {
            return Ok(());
        }
        let workers = self.job_recoveries.lock().expect("recovery workers");
        if !matches!(recovery.phase, Phase::Stopping | Phase::Deleting)
            && recovery
                .started_at_ms
                .is_some_and(|at| now_ms >= at.saturating_add(timeout))
        {
            self.host.lock().expect("host lock").recovery_phase(
                disk_id,
                &recovery.id,
                Phase::Deleting,
                now_ms,
                Some("timeout"),
            )?;
            recovery.phase = Phase::Deleting;
        }
        if let Some(worker) = workers.get(&recovery.id) {
            if let Ok(result) = worker.result.try_recv() {
                let (phase, result) = match result {
                    Ok(result) => (Phase::Stopping, result),
                    Err(error) => {
                        tracing::warn!(disk_id, recovery = recovery.id, %error, "workspace_recovery_failed");
                        (Phase::Deleting, "failed".into())
                    }
                };
                self.host.lock().expect("host lock").recovery_phase(
                    disk_id,
                    &recovery.id,
                    phase,
                    now_ms,
                    Some(&result),
                )?;
                if recovery.phase != Phase::Deleting {
                    recovery.phase = phase;
                }
            }
        }
        if matches!(recovery.phase, Phase::Stopping | Phase::Deleting) {
            // A start request may still be inside the helper. Its reply must
            // precede stop/deletion, including when the timeout already fired.
            if workers
                .get(&recovery.id)
                .is_some_and(|w| w.starting.load(Ordering::Acquire))
            {
                return Ok(());
            }
            drop(workers);
            work.run(now_ms, move |runtime, disk_id| {
                runtime.end_recovery(disk_id, &disk, &recovery)
            });
            return Ok(());
        }
        if workers.contains_key(&recovery.id) {
            return Ok(());
        }
        drop(workers);
        work.run(now_ms, move |runtime, disk_id| {
            runtime.start_recovery(disk_id, &disk, recovery, timeout, now_ms)
        });
        Ok(())
    }

    /// Stops the recovery's VM and returns the disk to its queue, or deletes it.
    fn end_recovery(&self, disk_id: &str, disk: &WorkspaceDisk, recovery: &Recovery) -> Result<()> {
        if let Err(error) = self.control.stop_job(&recovery.id) {
            // A failed start may have no VM, even if helper cleanup
            // still needs retrying. Absence is not release.
            if matches!(self.control.adopt_job(&recovery.id), Ok(false)) {
                self.host
                    .lock()
                    .expect("host lock")
                    .recovery_vm_released(disk_id)?;
            }
            return Err(error);
        }
        self.host
            .lock()
            .expect("host lock")
            .recovery_vm_released(disk_id)?;
        // Older hosts could detach a finished job without releasing
        // its helper record. Repair those holders before deletion too.
        self.release_recovery_holders(disk_id)?;
        for report in self.control.job_exits()? {
            if report.job_id == recovery.id {
                self.control.ack_job_exit(&report)?;
            }
        }
        let deleting = recovery.phase == Phase::Deleting;
        if deleting {
            self.control.delete_workspace(&disk.sub, disk_id)?;
        }
        self.job_resources.release(&recovery.id)?;
        self.host
            .lock()
            .expect("host lock")
            .recovery_finished(disk_id, deleting)?;
        self.job_recoveries
            .lock()
            .expect("recovery workers")
            .remove(&recovery.id);
        Ok(())
    }

    /// Frees the disk, then starts or adopts the recovery's VM. `now_ms` is the
    /// time of the tick that asked for it.
    fn start_recovery(
        &self,
        disk_id: &str,
        disk: &WorkspaceDisk,
        recovery: Recovery,
        timeout: u64,
        now_ms: u64,
    ) -> Result<()> {
        let began = std::time::Instant::now();
        self.release_recovery_holders(disk_id)?;
        let fresh = recovery.phase == Phase::Reserved;
        // A reservation manager can be unavailable temporarily. There
        // has been no VM start, so its recovery clock has not begun.
        let assignment = self
            .job_resources
            .acquire_recovery(disk_id, disk, &recovery)?;
        // Freeing the disk can take long and is not part of the recovery's time.
        let now_ms = now_ms.saturating_add(began.elapsed().as_millis() as u64);
        if fresh {
            let result = self.host.lock().expect("host lock").recovery_phase(
                disk_id,
                &recovery.id,
                Phase::Running,
                now_ms,
                None,
            );
            if let Err(error) = result {
                self.job_resources.release(&recovery.id)?;
                return Err(error.into());
            }
        }
        let control = self.control.clone();
        let start = recovery_start(disk_id, &disk.sub, &recovery, &assignment);
        let starting = Arc::new(AtomicBool::new(fresh));
        let flag = starting.clone();
        let (tx, rx) = mpsc::channel();
        let remaining =
            timeout.saturating_sub(now_ms.saturating_sub(recovery.started_at_ms.unwrap_or(now_ms)));
        std::thread::spawn(move || {
            let result = (|| {
                if fresh {
                    control.start_job(&start)?;
                } else {
                    ensure!(control.adopt_job(&start.job_id)?, "recovery VM gone");
                }
                flag.store(false, Ordering::Release);
                let reply = control.job_admin_after_start(
                    &start.job_id,
                    &json!({"op":"recover_workspace", "budget_ms":remaining}),
                    Duration::from_millis(remaining),
                )?;
                ensure!(reply["ok"] == true, "guest recovery refused");
                let result = reply["recovery"]
                    .as_str()
                    .filter(|r| matches!(*r, "clean" | "repaired" | "reformatted"))
                    .ok_or_else(|| anyhow::anyhow!("missing guest recovery result"))?;
                Ok(result.into())
            })();
            flag.store(false, Ordering::Release);
            let _ = tx.send(result);
        });
        self.job_recoveries
            .lock()
            .expect("recovery workers")
            .insert(
                recovery.id,
                Worker {
                    starting,
                    result: rx,
                },
            );
        Ok(())
    }

    fn release_recovery_holders(&self, disk_id: &str) -> Result<()> {
        let holders: Vec<_> = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions
            .values()
            .filter(|e| e.disk_id == disk_id && e.boot_started && e.ended)
            // The helper has answered for every other one already. A disk can
            // have hundreds of them.
            .filter(|e| !e.vm_release_proved())
            .map(|e| e.claims.jti.clone())
            .collect();
        for holder in holders {
            self.release_job_vm(&holder)?;
        }
        Ok(())
    }

    fn defer_recovery(&self, disk_id: &str, now_ms: u64, error: &anyhow::Error) -> Result<()> {
        self.host
            .lock()
            .expect("host lock")
            .recovery_retry(disk_id, now_ms)?;
        tracing::warn!(disk_id, %error, "workspace_recovery_wait");
        Ok(())
    }
}

fn recovery_start(
    disk_id: &str,
    account: &str,
    recovery: &Recovery,
    assignment: &Assignment,
) -> motor_vm_helper::job::Start {
    motor_vm_helper::job::Start {
        cache_write_blocked: false,
        kind: motor_vm_helper::job::VmKind::Recovery,
        job_id: recovery.id.clone(),
        account: account.into(),
        workspace_disk_id: disk_id.into(),
        image_generation_id: assignment.image_generation_id.clone(),
        vcpus: 1,
        memory_mib: recovery.guest_ram_mib,
        burst_mib: None,
    }
}
