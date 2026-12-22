//! Undoing the dispatch of a job whose start failed, and when to try it again.
use super::*;

/// What `start` reserved for a job, owned by the job's setup thread until
/// the start is settled: the job is Running or refused, or its reservation
/// was released. If the thread unwinds before that and before the job's
/// unit may have been spawned (`Inner::launching`), dropping this puts the
/// job back in the queue, so a panic cannot hold a workspace, permits and
/// CPUs until restart. Once a unit may exist it keeps the reservation
/// instead, since requeuing could run the job twice.
pub(super) struct PendingStart {
    pub(super) runner: Runner,
    pub(super) id: Uuid,
    pub(super) workspace: String,
    pub(super) base: bool,
    /// The job as dispatch found it and the workspace's rotation before
    /// `start`. `None` once settled.
    pub(super) undo: Option<(Job, Option<u64>)>,
}

impl PendingStart {
    /// Undo the dispatch: release the reservation and put the job back in
    /// the queue with its CPUs, setup time and workspace rotation as they
    /// were and its queue clock running again, giving back the writer slot
    /// of a warm build.
    /// `reason` is why the start failed. The job is not dispatched again
    /// before a delay that doubles with each consecutive failure, up to
    /// `START_RETRY_MAX_MS` (see `StartRetry`), so a failure that persists (a full disk, say) does not
    /// redo the whole setup on every scheduler pass.
    pub(super) fn requeue(&mut self, inner: &mut Inner, reason: &str) {
        let Some((job, rotation)) = self.undo.take() else {
            return;
        };
        inner.starting.remove(&self.id);
        inner.setups.remove(&self.id);
        inner.reserved.remove(&self.workspace);
        match rotation {
            Some(previous) => inner.rotation.insert(self.workspace.clone(), previous),
            None => inner.rotation.remove(&self.workspace),
        };
        if self.base {
            if inner.writer == Some(self.id) {
                inner.writer = None;
            }
            #[cfg(target_os = "linux")]
            inner.cache_fills.remove(&self.id);
        }
        // `start` stopped the queue-wait clock, which this job shares with
        // its copies, keeping the wait accrued until then. It runs again
        // from now: the failed attempt's setup time is not queue wait.
        let now = self.runner.now();
        job.resume_queue_wait(now);
        inner.jobs.insert(self.id, job);
        let retry = inner.start_retries.entry(self.id).or_default();
        let first = retry.delay_ms == 0;
        retry.delay_ms = if first {
            START_RETRY_MS
        } else {
            retry.delay_ms.saturating_mul(2).min(START_RETRY_MAX_MS)
        };
        retry.not_before_ms = now.saturating_add(retry.delay_ms);
        // One warning when the job starts failing and whenever the reason
        // changes; repeats of the same failure are logged at debug.
        if first || retry.reason != reason {
            tracing::warn!(job_id = %self.id, reason, retry_in_ms = retry.delay_ms, "job start failed; the job stays queued and is retried");
            retry.reason = reason.to_owned();
        } else {
            tracing::debug!(job_id = %self.id, reason, retry_in_ms = retry.delay_ms, "job start failed again");
        }
    }
    /// The start is settled; there is nothing left to undo.
    pub(super) fn settled(&mut self) {
        self.undo = None;
    }
}

impl Drop for PendingStart {
    fn drop(&mut self) {
        if self.undo.is_none() {
            return;
        }
        let runner = self.runner.clone();
        let mut inner = runner
            .core
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !inner.starting.contains(&self.id) {
            return;
        }
        // Once its unit may have been spawned (`launching`), requeuing the
        // job could run it twice, so its reservation is kept instead.
        if inner.launching.contains(&self.id) {
            tracing::error!(job_id = %self.id, "job start unwound during launch; its reservation is kept");
            return;
        }
        if inner
            .jobs
            .get(&self.id)
            .is_some_and(|job| job.state == JobState::Queued)
        {
            self.requeue(&mut inner, "job start unwound");
            return;
        }
        // Cancelled or withdrawn while being set up (its terminal is saved),
        // then the setup unwound: there is nothing to requeue, but its
        // reservation goes, as when a launch finds the job ended.
        tracing::error!(job_id = %self.id, "job start unwound after the job ended; its reservation is released");
        inner.starting.remove(&self.id);
        inner.setups.remove(&self.id);
        inner.reserved.remove(&self.workspace);
        let request = self.undo.take().and_then(|(job, _)| job.request);
        if let (true, Some(request)) = (self.base, request) {
            if let Err(error) = runner.finish_base(&mut inner, &request, false, None) {
                tracing::error!(job_id = %self.id, %error, "warm build bookkeeping failed");
            }
        }
    }
}

/// The first delay before a job whose start failed is dispatched again; it
/// doubles with each consecutive failure up to `START_RETRY_MAX_MS`.
pub(super) const START_RETRY_MS: u64 = 1000;
pub(super) const START_RETRY_MAX_MS: u64 = 60_000;

/// The bounds on the `retry_after_ms` hint a capacity refusal carries, in
/// milliseconds. The hint reports the median recent queue wait, so a caller
/// waits as long as jobs are usually waiting instead of guessing.
///
/// The floor is one backoff step of a job whose start failed
/// (`START_RETRY_MS`): a job that arrives while another is still being set up
/// waits for that setup before it can start, so a hint below it would send the
/// caller back before anything could free the capacity it is waiting for. The
/// ceiling is `START_RETRY_MAX_MS`, the longest the runner itself backs off
/// before retrying a failed start: a median past it says the queue is not
/// clearing on any schedule the runner observes, and a longer hint would keep a
/// caller waiting while its own deadline drains instead of letting it decide.
pub(super) const CAPACITY_RETRY_MIN_MS: u64 = START_RETRY_MS;
pub(super) const CAPACITY_RETRY_MAX_MS: u64 = START_RETRY_MAX_MS;

/// Retry state of a queued job whose last start attempt failed.
#[derive(Default)]
pub(super) struct StartRetry {
    /// Runner clock time before which dispatch does not start the job.
    pub(super) not_before_ms: u64,
    pub(super) delay_ms: u64,
    pub(super) reason: String,
}
