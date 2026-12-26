use super::*;
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::task::JoinHandle;

pub(super) struct Cleanup {
    tasks: Mutex<Option<HashMap<Uuid, JoinHandle<()>>>>,
    release_tasks: Mutex<Option<HashMap<Uuid, JoinHandle<()>>>>,
    pub(super) shutdown: watch::Sender<bool>,
    pub(super) booking_open: Arc<Mutex<bool>>,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self {
            tasks: Mutex::new(Some(HashMap::new())),
            release_tasks: Mutex::new(Some(HashMap::new())),
            shutdown: watch::channel(false).0,
            booking_open: Arc::new(Mutex::new(true)),
        }
    }
}

impl Motor {
    pub(super) fn retain_cancelled_before_run(&self, id: Uuid) -> io::Result<TerminalRecord> {
        let terminal = TerminalRecord::new(id, Outcome::Cancelled, 0, 0, 0)
            .with_ran(Ran::None)
            .with_refusal_detail("cancelled before the Run was sent");
        self.storage
            .hosted_update(id, |state| state.terminal = Some(terminal.clone()))?;
        self.storage.local_terminal(terminal.clone())?;
        if self.hosted_state(id).is_none() {
            // The configured server never heard of the job, so it needs no cancel.
            self.storage.cancel(id, false)?;
        }
        Ok(terminal)
    }

    pub(super) async fn cancel_hosted_before_run(
        &self,
        id: Uuid,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        // Only the submission owner calls this, before it can send any Run frame.
        let terminal = self.retain_cancelled_before_run(id)?;
        if let Some(state) = self.hosted_state(id).filter(|state| {
            state
                .placement
                .as_ref()
                .is_some_and(|placement| placement.host.starts_with("boat:"))
        }) {
            self.hosted_client(state)
                .finish(id, Some(&terminal), &self.storage)
                .await?;
        }
        let cleanup: JobFuture<'_, io::Result<bool>> =
            Box::pin(self.cleanup_hosted_once_with_deadline(id, false, None));
        if let Err(error) = cleanup.await {
            self.log_hosted_failure(id, "cancel_placement_settlement", error);
        }
        // Failed releases and finishes retain their durable retry owner.
        self.recover_hosted(id);
        emit(tx, StreamRecord::Terminal(terminal)).await
    }

    /// Makes futures that complete when the job is cancelled or ck-motor stops.
    pub(super) fn cancelled_or_stopping(
        &self,
        id: Uuid,
        wake: watch::Receiver<bool>,
    ) -> impl Fn() -> crate::packing::Ended + Send + 'static {
        let storage = self.storage.clone();
        let shutdown = self.hosted_cleanup.shutdown.subscribe();
        move || {
            let (storage, mut wake) = (storage.clone(), wake.clone());
            let mut shutdown = shutdown.clone();
            Box::pin(async move {
                let cancelled = async {
                    loop {
                        wake.borrow_and_update();
                        if storage.pending_cancel(id) {
                            return;
                        }
                        if wake.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                };
                tokio::select! {
                    () = cancelled => {},
                    _ = shutdown.wait_for(|stopping| *stopping) => {},
                }
            })
        }
    }

    pub(super) fn retire_unstarted_hosted(&self, id: Uuid, now: u64) -> io::Result<bool> {
        // Keep ownership gates closed until the terminal is durable. In
        // particular, settlement recovery and a submission waiting for capacity
        // still own the booking even when no caller stream is attached.
        let progress = self.health_progress.lock().unwrap();
        let submissions = self.submissions.lock().unwrap();
        let cleanup = self.hosted_cleanup.tasks.lock().unwrap();
        let deliveries = self.hosted_cancels.lock().unwrap();
        let cancels = self.cancels_in_flight.lock().unwrap();
        let owners = self.hosted_results.lock().unwrap();
        if owners.contains_key(&id)
            || progress.contains_key(&id)
            || submissions.contains_key(&id)
            || cleanup
                .as_ref()
                .and_then(|tasks| tasks.get(&id))
                .is_some_and(|task| !task.is_finished())
            || deliveries.contains_key(&id)
            || cancels.contains_key(&id)
        {
            return Ok(false);
        }
        self.storage.retire_unstarted_hosted_job(id, now)
    }

    #[cfg(test)]
    pub(super) async fn stop_hosted_cleanup_for_test(&self) {
        let tasks = self
            .hosted_cleanup
            .tasks
            .lock()
            .unwrap()
            .take()
            .unwrap_or_default();
        for (_, task) in tasks {
            task.abort();
            let _ = task.await;
        }
        let tasks = self
            .hosted_cleanup
            .release_tasks
            .lock()
            .unwrap()
            .take()
            .unwrap_or_default();
        for (_, task) in tasks {
            task.abort();
            let _ = task.await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_hosted_cleanup(&self, id: Uuid) {
        let task = self
            .hosted_cleanup
            .tasks
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|tasks| tasks.remove(&id));
        if let Some(task) = task {
            task.await.unwrap();
        }
        let task = self
            .hosted_cleanup
            .release_tasks
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|tasks| tasks.remove(&id));
        if let Some(task) = task {
            task.await.unwrap();
        }
        let owner = self.hosted_results.lock().unwrap().get(&id).cloned();
        if let Some(owner) = owner {
            owner.wait_stopped().await;
        }
    }

    /// Own settlement independently of the caller's stream. In particular, an
    /// error delivering a pre-Run cancel must not abandon a granted booking.
    pub(super) fn recover_hosted(&self, id: Uuid) {
        self.recover_hosted_releases(id);
        if self.resume_notice(id).is_some() && !*self.hosted_cleanup.shutdown.borrow() {
            return;
        }
        let Some(job) = self.storage.job(id) else {
            return;
        };
        if job.hosted_booking_complete() {
            return;
        }
        let active_route = job.hosted_route().is_some();
        let Some(state) = job.hosted else {
            return;
        };
        if !state.booked_or_attempted()
            && state.pending_finish.is_none()
            && state.terminal.is_none()
            && state.lease_request.is_none()
        {
            return;
        }
        if active_route && state.run_sent() && !*self.hosted_cleanup.shutdown.borrow() {
            if self.hosted_results.lock().unwrap().contains_key(&id) {
                return;
            }
            let direct_settlement = state
                .placement
                .as_ref()
                .is_some_and(|p| p.host.starts_with("boat:"))
                && (state.pending_finish.is_some()
                    || state.cancel_settlement_ready()
                    || state
                        .host_deadline_s()
                        .is_some_and(|deadline| crate::hosted::now_s() >= deadline));
            if !direct_settlement {
                if !self.submissions.lock().unwrap().contains_key(&id) {
                    self.ensure_hosted_result(id, None);
                }
                return;
            }
        }
        if active_route
            && state.run_sent()
            && state.pending_finish.is_none()
            && state
                .placement
                .as_ref()
                .is_some_and(|p| !p.host.starts_with("boat:"))
        {
            return; // First-party hosts own settlement after admission.
        }
        let mut tasks = self.hosted_cleanup.tasks.lock().unwrap();
        let Some(tasks) = tasks.as_mut() else {
            return;
        };
        tasks.retain(|_, task| !task.is_finished());
        if tasks.get(&id).is_some_and(|task| !task.is_finished()) {
            return;
        }
        let motor = self.clone();
        tasks.insert(
            id,
            tokio::spawn(async move { motor.cleanup_hosted(id).await }),
        );
    }

    pub(super) fn recover_hosted_releases(&self, id: Uuid) {
        if !self
            .storage
            .job(id)
            .and_then(|j| j.hosted)
            .is_some_and(|s| !s.pending_releases.is_empty())
        {
            return;
        }
        let mut tasks = self.hosted_cleanup.release_tasks.lock().unwrap();
        let Some(tasks) = tasks.as_mut() else { return };
        tasks.retain(|_, task| !task.is_finished());
        if tasks.contains_key(&id) {
            return;
        }
        let motor = self.clone();
        tasks.insert(
            id,
            tokio::spawn(async move {
                let mut shutdown = motor.hosted_cleanup.shutdown.subscribe();
                let mut backoff = 1;
                loop {
                    let stopping = *shutdown.borrow();
                    match motor.release_hosted_pending(id).await {
                        Ok(true) => {
                            let mut tasks = motor.hosted_cleanup.release_tasks.lock().unwrap();
                            if motor
                                .storage
                                .job(id)
                                .and_then(|j| j.hosted)
                                .is_none_or(|s| s.pending_releases.is_empty())
                            {
                                if let Some(tasks) = tasks.as_mut() {
                                    tasks.remove(&id);
                                }
                                return;
                            }
                        }
                        Ok(false) => {}
                        Err(error) => motor.log_hosted_failure(id, "release_recovery", error),
                    }
                    if stopping {
                        return;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(backoff)) => {},
                        _ = shutdown.changed() => {},
                    }
                    backoff = (backoff * 2).min(30);
                }
            }),
        );
    }

    async fn release_hosted_pending(&self, id: Uuid) -> io::Result<bool> {
        // Old releases have their own lane: a slow broker must not delay the
        // active booking's finish or the caller's terminal.
        let _release = self.storage.lock_pending_releases(id).await;
        loop {
            let Some(state) = self.storage.job(id).and_then(|j| j.hosted) else {
                return Ok(true);
            };
            let Some(old_id) = state.pending_releases.first().copied() else {
                return Ok(true);
            };
            match self.hosted_client(state).release_booking(old_id).await {
                Ok(())
                | Err(
                    crate::hosted::Error::NotGranted
                    | crate::hosted::Error::Released
                    | crate::hosted::Error::Finished,
                ) => {}
                Err(error) => return Err(io::Error::other(error.code())),
            }
            self.storage.hosted_update(id, |s| {
                s.pending_releases.retain(|pending| *pending != old_id)
            })?;
            if *self.hosted_cleanup.shutdown.borrow() {
                return Ok(self
                    .storage
                    .job(id)
                    .and_then(|j| j.hosted)
                    .is_none_or(|s| s.pending_releases.is_empty()));
            }
        }
    }

    async fn cleanup_hosted(&self, id: Uuid) {
        let mut shutdown = self.hosted_cleanup.shutdown.subscribe();
        let fence = self
            .submissions
            .lock()
            .unwrap()
            .get(&id)
            .map(|s| s.ready.subscribe());
        // A cancel retry must not release a booking its submission still owns.
        // Shutdown settles even a request whose grant has not arrived yet.
        if let Some(mut fence) = fence {
            while !*shutdown.borrow() {
                let expired = self
                    .storage
                    .job(id)
                    .and_then(|j| j.hosted)
                    .and_then(|s| s.host_deadline_s())
                    .is_some_and(|d| crate::hosted::now_s() >= d);
                if expired {
                    break;
                }
                tokio::select! {
                    _ = fence.changed() => break,
                    _ = shutdown.changed() => {},
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                }
            }
        }
        let mut backoff = 1;
        // Legacy records without an issued-token time get one conservative
        // process-local window. Older clients rewrite the store using only the
        // fields they know, so a new persisted deadline would disappear there.
        let legacy_deadline = self.storage.job(id).and_then(|j| j.hosted).map(|s| {
            crate::hosted::now_s()
                .saturating_add(s.max_runtime_s.unwrap_or(0))
                .saturating_add(crate::hosted::HOST_LOST_GRACE_S)
        });
        loop {
            let stopping = *shutdown.borrow();
            match self
                .cleanup_hosted_once_with_deadline(id, stopping, legacy_deadline)
                .await
            {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => self.log_hosted_failure(id, "settlement_recovery", error),
            }
            if stopping {
                // Any pending finish body is durable before HTTP; startup
                // retries it and resumes deadline watches for live jobs.
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(backoff)) => {},
                _ = shutdown.changed() => {},
            }
            backoff = (backoff * 2).min(30);
        }
    }

    #[cfg(test)]
    pub(super) async fn cleanup_hosted_once(&self, id: Uuid, stopping: bool) -> io::Result<bool> {
        self.cleanup_hosted_once_with_deadline(id, stopping, None)
            .await
    }

    async fn cleanup_hosted_once_with_deadline(
        &self,
        id: Uuid,
        stopping: bool,
        legacy_deadline: Option<u64>,
    ) -> io::Result<bool> {
        let Some(job) = self.storage.job(id) else {
            return Ok(true);
        };
        if job.hosted_booking_complete() {
            self.storage.record_hosted_settlement_terminal(id)?;
            return Ok(true);
        }
        let active_route = job.hosted_route().is_some();
        let interrupted_upload = job.interrupted_upload();
        let resume_saved = job.resume.is_some();
        let Some(state) = job.hosted else {
            return Ok(true);
        };
        let boat = state
            .placement
            .as_ref()
            .is_some_and(|p| p.host.starts_with("boat:"));
        if state.settlement_done() && (!state.run_sent() || state.has_real_terminal()) {
            self.storage.record_hosted_settlement_terminal(id)?;
            if active_route && (state.run_sent() || !resume_saved) {
                self.storage.cancel(id, false)?;
            }
            return Ok(true);
        }
        let client = self.hosted_client(state.clone());
        if interrupted_upload {
            // Shutdown may take over during a restart re-book. Finishing the
            // old Boat booking must not turn its refusal into the job's outcome.
            if boat || state.pending_finish.is_some() {
                client.finish_never_ran(id, &self.storage).await?;
                return Ok(self.hosted_state(id).is_none_or(|s| s.finish_done));
            }
            return Ok(true);
        }
        if !state.run_sent()
            && !state.lease_attempted
            && state.placement.is_none()
            && state.retry_iat.is_none()
        {
            // A re-book can be cancelled or interrupted before its first HTTP
            // request. Its refused predecessor belongs to the release lane.
            self.storage
                .hosted_settlement_update(id, true, |s| s.finish_done = true)?;
        } else if !state.run_sent() {
            tracing::info!(job_id = %id, step = "settlement_recovery", cause = "submission ended before Run", "settling unused hosted booking");
            if boat || state.pending_finish.is_some() {
                client.finish_unused(id, &self.storage).await?;
            } else {
                match client.release_unused(id, &self.storage).await {
                    Ok(())
                    | Err(
                        crate::hosted::Error::Released
                        | crate::hosted::Error::Finished
                        | crate::hosted::Error::NotGranted,
                    ) => {
                        self.storage
                            .hosted_settlement_update(id, true, |s| s.finish_done = true)?;
                    }
                    Err(crate::hosted::Error::Admitted) => {
                        client.finish_unused(id, &self.storage).await?;
                    }
                    Err(error) => {
                        return Err(io::Error::other(error.code()));
                    }
                }
            }
        } else {
            let mut terminal = state.terminal.clone().unwrap_or_else(|| {
                let mut terminal = TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                    .with_ran(Ran::Unknown("maybe".into()));
                terminal.wall_ms = state.elapsed_ms();
                terminal
            });
            let unknown =
                matches!(terminal.outcome, Outcome::OutcomeUnknown) && !state.has_real_terminal();
            if unknown && state.pending_finish.is_none() {
                let deadline = state
                    .host_deadline_s()
                    .or(legacy_deadline)
                    .unwrap_or_else(|| {
                        crate::hosted::now_s()
                            .saturating_add(state.max_runtime_s.unwrap_or(0))
                            .saturating_add(crate::hosted::HOST_LOST_GRACE_S)
                    });
                let expired = crate::hosted::now_s() >= deadline;
                // A restart is not evidence that the runner stopped. Keep the
                // booking attachable until its host deadline, even when a
                // cancellation could not be delivered before shutdown.
                if !expired && state.terminal.is_none() && (stopping || !job.pending_cancel) {
                    return Ok(stopping);
                }
                if !stopping
                    && !expired
                    && !state.awaiting_cancel_terminal()
                    && self.hosted_state(id).is_some()
                {
                    self.storage.cancel(id, true)?;
                    if let Err(error) = self.send_cancel(id).await {
                        self.log_hosted_failure(id, "settlement_cancel", error);
                        return Ok(false);
                    }
                }
                if state.awaiting_cancel_terminal() && self.hosted_state(id).is_some() {
                    self.storage.cancel_acknowledged(id)?;
                }
                if let Some(recorded) = self.storage.job(id).and_then(|j| j.hosted?.terminal) {
                    terminal = recorded;
                }
                tracing::info!(job_id = %id, step = "settlement_recovery", cause = if expired { "host deadline passed" } else { "cancellation acknowledged" }, outcome = ?terminal.outcome, "settling hosted outcome");
            }
            client.finish(id, Some(&terminal), &self.storage).await?;
            if unknown
                && state
                    .reattach_deadline_s()
                    .or(legacy_deadline)
                    .is_some_and(|deadline| crate::hosted::now_s() >= deadline)
            {
                let _ = self.storage.record_expired_hosted_history(id);
            }
        }
        let settled = self
            .storage
            .job(id)
            .and_then(|j| j.hosted)
            .is_none_or(|s| s.settlement_done());
        if settled {
            // An archived spill may now be cancelling its build-server ID.
            // Settling the old booking must not consume that newer intent.
            if self.storage.job(id).is_some_and(|j| {
                j.hosted_cancel_complete()
                    || j.hosted_route().is_some_and(|state| {
                        (!state.run_sent() && state.finish_done && j.resume.is_none())
                            || state
                                .host_deadline_s()
                                .or(legacy_deadline)
                                .is_some_and(|deadline| crate::hosted::now_s() >= deadline)
                    })
            }) {
                self.storage.cancel(id, false)?;
            }
        }
        let done = self
            .storage
            .job(id)
            .is_none_or(|job| job.hosted_booking_complete());
        Ok(done)
    }

    pub(crate) async fn shutdown_hosted(&self) {
        // A lease attempt is recorded under this gate before its HTTP request.
        // Close it before taking the inventory, so shutdown cannot miss a grant.
        *self.hosted_cleanup.booking_open.lock().unwrap() = false;
        self.hosted_cleanup.shutdown.send_replace(true);
        self.stop_hosted_results().await;
        for id in self.storage.unsettled_hosted() {
            self.recover_hosted(id);
        }
        let tasks = self
            .hosted_cleanup
            .tasks
            .lock()
            .unwrap()
            .take()
            .unwrap_or_default();
        for (_, task) in tasks {
            if let Err(error) = task.await {
                tracing::warn!(%error, "hosted settlement task failed during shutdown");
            }
        }
        let tasks = self
            .hosted_cleanup
            .release_tasks
            .lock()
            .unwrap()
            .take()
            .unwrap_or_default();
        for (_, task) in tasks {
            if let Err(error) = task.await {
                tracing::warn!(%error, "hosted release task failed during shutdown");
            }
        }
    }
}
