//! Forgetting finished jobs: first what this process keeps in memory for a
//! job, and once its retention is over, its execution record and replay files.
use super::*;

/// At most this many records of each kind are deleted per pass, in one save,
/// so a server that starts with a large backlog works through it over many
/// passes instead of holding up one tick.
pub(super) const FORGET_BATCH: usize = 1024;

/// How long one pass may spend deleting replay files, whose cost depends on
/// the server's disk.
const ERASE_BUDGET: Duration = Duration::from_millis(250);

impl Runtime {
    /// Drops the open replay, launch state and stop lock of jobs that have
    /// ended and whose replay is closed. An open replay holds the index of
    /// every stored frame and a file descriptor, so keeping one for each
    /// finished job costs far more than the job's records. A later attach
    /// opens the replay from disk again.
    pub(super) fn unload_finished_jobs(&self) {
        let mut streams = self.job_streams.lock().expect("job streams");
        let mut host = self.host.lock().expect("host lock");
        host.unload_finished_vms();
        let executions = &host.snapshot.per_job.executions;
        let finished = |job: &str| {
            executions
                .get(job)
                .is_none_or(|e| e.ended && e.replay_completion.is_some())
        };
        // Every user of an entry holds a clone of its `Arc`, taken under the
        // map's lock. So an entry only the map holds has no user, and none
        // can appear while the lock is held. That is also why reading its
        // store below, with the host locked, cannot wait for anyone.
        let mut nothing_to_expire = Vec::new();
        streams.retain(|job, stream| {
            if Arc::strong_count(stream) > 1 || !finished(job) {
                return true;
            }
            if !stream.holds_returned_files() {
                nothing_to_expire.push(job.clone());
            }
            false
        });
        self.job_launches
            .lock()
            .expect("job launches")
            .retain(|job, launch| Arc::strong_count(launch) > 1 || !finished(job));
        self.job_stops
            .lock()
            .expect("job stops")
            .retain(|job, stop| Arc::strong_count(stop) > 1 || !finished(job));
        // Without this, the pass that expires returned files would open these
        // replays again an hour after the job, only to find none.
        self.finished_jobs
            .lock()
            .expect("finished jobs")
            .expired
            .extend(nothing_to_expire);
    }

    /// Deletes one batch of the records that finished jobs left and nothing
    /// needs any more; an execution's replay files go before it.
    pub(super) fn forget_finished_jobs(&self) -> Result<()> {
        let (after, candidates, mut more) = {
            let host = self.host.lock().expect("host lock");
            let mut finished = self.finished_jobs.lock().expect("finished jobs");
            let after = finished.forget_after.take();
            let candidates =
                host.forgettable_executions(after.as_deref(), FORGET_BATCH, &finished.released);
            let more = candidates.len() == FORGET_BATCH;
            let candidates: Vec<_> = candidates
                .into_iter()
                .map(|job| {
                    let execution = &host.snapshot.per_job.executions[&job];
                    let exit_unknown = execution.boot_started
                        && execution
                            .evidence
                            .as_ref()
                            .is_none_or(|evidence| evidence.exit.is_none());
                    (job, exit_unknown)
                })
                .collect();
            (after, candidates, more)
        };
        let mut failure = None;
        let mut erased = BTreeSet::new();
        let mut last = None;
        let began = std::time::Instant::now();
        for (job, exit_unknown) in candidates {
            if last.is_some() && began.elapsed() >= ERASE_BUDGET {
                more = true;
                break;
            }
            last = Some(job.clone());
            // Without an exit report, only a helper stop proves that the VM
            // is gone. That stop can still produce the report, and the helper
            // repeats a report until the host accepts it, which takes the
            // execution. So stop now and decide again in a later pass.
            let stopped = !exit_unknown
                || self
                    .helper_stopped_jobs
                    .lock()
                    .expect("helper stopped jobs")
                    .contains(&job);
            if !stopped {
                if let Err(error) = self.release_job_vm(&job) {
                    failure = Some(error.context(format!("release VM of finished job {job}")));
                    // The helper is probably unavailable. Do not wait for it
                    // once per job.
                    more = true;
                    break;
                }
                continue;
            }
            match self.unlink_fenced_replay(&job) {
                Ok(()) => drop(erased.insert(job)),
                Err(error) => {
                    failure = Some(error.context(format!("delete replay of finished job {job}")));
                }
            }
        }
        // An execution goes only after its replay is durably gone; one sync
        // covers the whole batch.
        let directory = self.host.lock().expect("host lock").journal_directory();
        if let Some(directory) = directory.filter(|_| !erased.is_empty()) {
            crate::replay::sync_unlinked(&directory)?;
        }
        // Continue past this batch next time, so that jobs which cannot be
        // deleted never keep the ones behind them from their turn.
        if more {
            self.finished_jobs
                .lock()
                .expect("finished jobs")
                .forget_after = last;
        }
        let reading_events = self.event_workers.lock().expect("event workers").clone();
        let mut host = self.host.lock().expect("host lock");
        let jobs = if erased.is_empty() {
            Vec::new()
        } else {
            // Something may have come to need one of them meanwhile.
            let finished = self.finished_jobs.lock().expect("finished jobs");
            host.forgettable_executions(after.as_deref(), FORGET_BATCH, &finished.released)
                .into_iter()
                .filter(|job| erased.contains(job))
                .collect()
        };
        let forgotten = host.forget_finished(&jobs, FORGET_BATCH, &reading_events)?;
        if forgotten != Default::default() {
            tracing::info!(
                executions = forgotten.executions,
                vms = forgotten.vms,
                disks = forgotten.disks,
                "finished_job_records_deleted"
            );
        }
        failure.map_or(Ok(()), Err)
    }

    /// Deletes the replay of a job nobody is attached to. The caller syncs.
    fn unlink_fenced_replay(&self, job: &str) -> Result<()> {
        // Opening a replay holds this lock from its check of the recorded
        // completion until the replay is in the map.
        let directory = self.replay_opens.with(job, || -> Result<_> {
            let open = self
                .job_streams
                .lock()
                .expect("job streams")
                .contains_key(job);
            ensure!(!open, "job replay is open");
            let mut host = self.host.lock().expect("host lock");
            host.job_replay_closed(job, ReplayCompletion::Quarantined)?;
            Ok(host.journal_directory())
        })?;
        match directory {
            Some(directory) => crate::replay::unlink(&directory, job),
            None => Ok(()),
        }
    }
}
