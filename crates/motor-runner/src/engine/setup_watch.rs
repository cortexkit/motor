//! Ending a job's preparation, and noticing one that doesn't end.
//!
//! The preparation owns the job's permits and its workspace until its thread
//! returns. A cancel, any other end of the job, or the limit below therefore
//! only asks it to stop. The thread ends its running subprocess, returns, and
//! the start of the job gives permits and workspace back as it always does.
//!
//! A thread that hangs without a subprocess can't be ended from outside, and it
//! may still write to the workspace. The runner then keeps the permits and the
//! workspace taken and accepts no job until the thread returns.
use super::*;
use crate::setup_control::{SetupControl, StopReason};

/// How long one job's whole preparation may take, from the moment it got its
/// machine. Over ten days and 45,000 jobs, 99.9% were prepared in under six
/// minutes. The upload is over by then and has a stall limit of its own.
const SETUP_LIMIT: Duration = Duration::from_secs(15 * 60);

/// How long a stopped preparation may take to return. It normally needs less
/// than a second.
const SETUP_STOP_GRACE: Duration = Duration::from_secs(60);

/// How often motor-host is told again that a preparation didn't stop, because
/// a restarted motor-host has forgotten it.
const OVERDUE_REPORT_INTERVAL_MS: u64 = 60_000;

const WATCH_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
pub(crate) struct SetupLimits {
    pub(crate) total: Duration,
    pub(crate) stop_grace: Duration,
}

impl Default for SetupLimits {
    fn default() -> Self {
        Self {
            total: SETUP_LIMIT,
            stop_grace: SETUP_STOP_GRACE,
        }
    }
}

/// A preparation in flight, from its dispatch until its thread has returned.
pub(super) struct ActiveSetup {
    control: Arc<SetupControl>,
    since_ms: u64,
    stopped_ms: Option<u64>,
    /// When motor-host was last told that the preparation didn't stop.
    overdue_reported_ms: Option<u64>,
}

/// The preparation used up its time. The text is the caller's refusal detail.
#[derive(Debug)]
struct LimitReached(String);

impl std::fmt::Display for LimitReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LimitReached {}

/// The refusal detail if `error` says that a preparation used up its time.
pub(super) fn limit_detail(error: &io::Error) -> Option<String> {
    error
        .get_ref()
        .filter(|error| error.is::<LimitReached>())
        .map(ToString::to_string)
}

fn spelled(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match (seconds / 60, seconds % 60) {
        (1, 0) => "1 minute".into(),
        (minutes, 0) if minutes > 0 => format!("{minutes} minutes"),
        _ => format!("{seconds} seconds"),
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Forgets a preparation whose thread unwound. One that returned was already
/// taken out by `finish_setup`.
pub(super) struct WatchedSetup {
    runner: Runner,
    id: Uuid,
}

impl Drop for WatchedSetup {
    fn drop(&mut self) {
        self.runner.setup_returned(self.id);
    }
}

impl Runner {
    pub(super) fn begin_setup(&self, inner: &mut Inner, id: Uuid, since_ms: u64) {
        // Give blocking calls a monotonic upper bound before starting the
        // setup thread. The watchdog still handles cancellations and clock jumps.
        let now = std::time::Instant::now();
        let elapsed = Duration::from_millis(self.now().saturating_sub(since_ms));
        let deadline = now + self.core.config.setup_limits.total.saturating_sub(elapsed);
        inner.setups.insert(
            id,
            ActiveSetup {
                control: Arc::new(SetupControl::with_deadline(deadline)),
                since_ms,
                stopped_ms: None,
                overdue_reported_ms: None,
            },
        );
    }

    /// Asks the preparation of an ended job to stop. Any other job has none.
    pub(super) fn stop_setup(&self, inner: &mut Inner, id: Uuid) {
        let now = self.now();
        if let Some(setup) = inner.setups.get_mut(&id) {
            setup.stop(id, StopReason::JobEnded, now);
        }
    }

    /// Runs a job's preparation so that it can be stopped, and settles a stop.
    /// The checkout of a stopped preparation is marked before this returns,
    /// while the job still holds it.
    pub(super) fn controlled_setup(&self, setup: &mut Setup) -> io::Result<Prepared> {
        self.run_controlled_setup(setup, |setup| self.setup(setup))
    }

    fn run_controlled_setup(
        &self,
        setup: &mut Setup,
        prepare: impl FnOnce(&mut Setup) -> io::Result<Prepared>,
    ) -> io::Result<Prepared> {
        let id = setup.id;
        let control = self
            .core
            .inner
            .lock()
            .unwrap()
            .setups
            .get(&id)
            .map(|setup| setup.control.clone())
            .unwrap_or_else(|| Arc::new(SetupControl::new()));
        let watched = WatchedSetup {
            runner: self.clone(),
            id,
        };
        let prepared = crate::setup_control::scope(control.clone(), || prepare(setup));
        // From here on a cancel finds no preparation. The start itself sees
        // that the job ended and gives everything back.
        drop(watched);
        let Some(stopped) = control.stopped() else {
            return prepared;
        };
        if !self.core.config.vm_instance() {
            let checkout = paths::host_run(&self.core.config, &setup.request).host_workspace;
            if let Err(error) = self.core.trees.mark_interrupted(&checkout) {
                tracing::error!(job_id = %id, checkout = %checkout.display(), %error, "cannot mark a checkout whose preparation was stopped; its next preparation reuses it as it is");
            }
        }
        match stopped.reason {
            StopReason::JobEnded => prepared,
            StopReason::Limit => {
                if let Ok(prepared) = prepared {
                    self.release_prepared(prepared);
                }
                Err(io::Error::other(LimitReached(self.limit_refusal(stopped))))
            }
        }
    }

    fn limit_refusal(&self, stopped: crate::setup_control::Stopped) -> String {
        format!(
            "preparing the checkout stopped after {} in the step \"{}\"",
            spelled(self.core.config.setup_limits.total),
            stopped.step.label()
        )
    }

    fn setup_returned(&self, id: Uuid) {
        let mut inner = self
            .core
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(setup) = inner.setups.remove(&id) else {
            return;
        };
        let Some(stopped_ms) = setup.stopped_ms else {
            return;
        };
        tracing::info!(job_id = %id, returned_after_ms = self.now().saturating_sub(stopped_ms), "stopped preparation returned");
        if setup.overdue_reported_ms.is_some() {
            self.refresh_overdue(&inner);
            drop(inner);
            tracing::warn!(job_id = %id, "overdue preparation returned");
            self.report_overdue(id, &setup.report(), false);
        }
    }

    /// What a waiting caller is told about the preparation of its job.
    pub(super) fn setup_progress(
        &self,
        inner: &Inner,
        id: Uuid,
    ) -> Option<motor_protocol::SetupProgress> {
        let setup = inner.setups.get(&id)?;
        // A stopped preparation belongs to a job that has ended or is about
        // to be refused.
        setup
            .stopped_ms
            .is_none()
            .then(|| motor_protocol::SetupProgress {
                step: setup.control.step().label().into(),
                elapsed_ms: self.now().saturating_sub(setup.since_ms),
            })
    }

    /// Why this runner accepts no job: a preparation that was stopped is still
    /// running.
    pub(crate) fn setup_overdue(&self) -> Option<String> {
        self.core
            .setup_overdue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn refresh_overdue(&self, inner: &Inner) {
        let detail = inner
            .setups
            .values()
            .find(|setup| setup.overdue_reported_ms.is_some())
            .map(|setup| {
                format!(
                    "runner accepts no jobs: preparing an earlier job did not end within {} of its stop, in the step \"{}\"",
                    spelled(self.core.config.setup_limits.stop_grace),
                    setup.control.step().label()
                )
            });
        *self
            .core
            .setup_overdue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = detail;
    }

    pub(super) fn start_setup_watch(&self) {
        let weak = Arc::downgrade(&self.core);
        std::thread::spawn(move || loop {
            std::thread::sleep(WATCH_INTERVAL);
            let Some(core) = weak.upgrade() else {
                break;
            };
            (Runner { core }).watch_setups();
        });
    }

    /// One pass over the preparations in flight: stops the ones whose job
    /// ended or whose time is up, and closes the runner while one doesn't stop.
    pub(super) fn watch_setups(&self) {
        let now = self.now();
        let limits = self.core.config.setup_limits;
        let mut limited = Vec::new();
        let mut overdue = Vec::new();
        let mut first_report = false;
        {
            let mut guard = self.core.inner.lock().unwrap();
            let inner = &mut *guard;
            for (id, setup) in &mut inner.setups {
                let Some(stopped_ms) = setup.stopped_ms else {
                    // Every way a queued job can end reaches its preparation
                    // here; a cancel doesn't wait for this pass.
                    if inner.jobs.get(id).is_none_or(|job| job.terminal.is_some()) {
                        setup.stop(*id, StopReason::JobEnded, now);
                    } else if now.saturating_sub(setup.since_ms) >= millis(limits.total) {
                        setup.stop(*id, StopReason::Limit, now);
                        limited.push(*id);
                    }
                    continue;
                };
                if now.saturating_sub(stopped_ms) < millis(limits.stop_grace) {
                    continue;
                }
                let report = setup
                    .overdue_reported_ms
                    .is_none_or(|at| now.saturating_sub(at) >= OVERDUE_REPORT_INTERVAL_MS);
                if report {
                    first_report |= setup.overdue_reported_ms.is_none();
                    setup.overdue_reported_ms = Some(now);
                }
                overdue.push((*id, report.then(|| setup.report())));
            }
            if first_report {
                self.refresh_overdue(inner);
            }
        }
        for id in limited {
            self.stop_job_vm_setup(id);
        }
        if overdue.is_empty() {
            return;
        }
        if first_report {
            tracing::error!(jobs = ?overdue.iter().map(|(id, _)| id).collect::<Vec<_>>(), "a stopped preparation is still running; the runner accepts no jobs until it returns");
            #[cfg(target_os = "linux")]
            if self.core.config.boat_profile {
                if let Err(error) = (self.core.config.boat_readiness_withdraw)() {
                    tracing::error!(%error, "failed to withdraw Boat readiness while a preparation doesn't stop");
                }
            }
        }
        for (id, report) in overdue {
            // The caller gets its answer before motor-host stops the job's VM.
            if let Err(error) = self.refuse_overdue(id) {
                tracing::error!(job_id = %id, %error, "cannot save the refusal of a job whose preparation doesn't stop");
            }
            if let Some(report) = report {
                self.report_overdue(id, &report, true);
            }
        }
        if let Err(error) = self.refuse_queued_while_overdue() {
            tracing::error!(%error, "cannot save the refusals of queued jobs");
        }
    }

    /// A VM backend prepares inside the job's VM and ends with it.
    fn stop_job_vm_setup(&self, id: Uuid) {
        if !self.core.config.vm_instance() {
            return;
        }
        #[cfg(unix)]
        if self.core.config.macos_instance() {
            self.core.config.macos_runtime.interrupt(id);
        }
        let Some(job) = self.core.inner.lock().unwrap().jobs.get(&id).cloned() else {
            return;
        };
        if let Err(error) = self.core.backend.cancel(&self.core.config, &job, true) {
            tracing::error!(job_id = %id, %error, "cannot stop the VM of a job whose preparation used up its time");
        }
    }

    /// Tells the caller of a job at its limit, although its preparation still
    /// runs. A cancelled job already has its terminal.
    fn refuse_overdue(&self, id: Uuid) -> io::Result<()> {
        let log = self.job_log(id);
        let _write = log.lock_write();
        let mut inner = self.core.inner.lock().unwrap();
        let Some(stopped) = inner
            .setups
            .get(&id)
            .and_then(|setup| setup.control.stopped())
            .filter(|stopped| stopped.reason == StopReason::Limit)
        else {
            return Ok(());
        };
        let detail = self.limit_refusal(stopped);
        self.refuse_queued(&mut inner, id, RefusalReason::WorkspaceSetupFailed, &detail)
    }

    fn refuse_queued_while_overdue(&self) -> io::Result<()> {
        let Some(detail) = self.setup_overdue() else {
            return Ok(());
        };
        let queued: Vec<Uuid> = {
            let inner = self.core.inner.lock().unwrap();
            inner
                .jobs
                .values()
                .filter(|job| {
                    !inner.starting.contains(&job.id) && !inner.terminal_saves.contains(&job.id)
                })
                .map(|job| job.id)
                .collect()
        };
        for id in queued {
            let log = self.job_log(id);
            let Some(_write) = log.try_lock_write() else {
                continue;
            };
            let mut inner = self.core.inner.lock().unwrap();
            if !inner.starting.contains(&id) && !inner.terminal_saves.contains(&id) {
                self.refuse_queued(&mut inner, id, RefusalReason::RunnerFull, &detail)?;
            }
        }
        Ok(())
    }

    fn refuse_queued(
        &self,
        inner: &mut Inner,
        id: Uuid,
        reason: RefusalReason,
        detail: &str,
    ) -> io::Result<()> {
        let Some(job) = inner.jobs.get(&id).filter(|job| {
            job.state == JobState::Queued
                && job.terminal.is_none()
                && job.started_ms.is_none()
                && job.process.is_none()
        }) else {
            return Ok(());
        };
        let mut refused = job.clone();
        refuse_before_start(
            &self.core.health,
            &mut refused,
            reason,
            detail,
            Some(detail.to_owned()),
            None,
            self.now(),
        );
        refused.state = JobState::Tombstone;
        self.save(&refused)?;
        inner.jobs.insert(id, refused);
        Ok(())
    }

    fn report_overdue(&self, id: Uuid, report: &Report, overdue: bool) {
        let Some(events) = &self.core.tenant_events else {
            return;
        };
        let phase = motor_protocol::TenantSetupPhase {
            phase: report.step.into(),
            finished: !overdue,
            elapsed_ms: self.now().saturating_sub(report.since_ms),
            overdue: Some(overdue),
        };
        if let Err(error) = events.setup(id, phase) {
            tracing::warn!(job_id = %id, kind = ?error.kind(), "cannot report a preparation that doesn't stop");
        }
    }
}

struct Report {
    step: &'static str,
    since_ms: u64,
}

impl ActiveSetup {
    fn stop(&mut self, id: Uuid, reason: StopReason, now: u64) {
        if self.stopped_ms.is_some() {
            return;
        }
        tracing::info!(job_id = %id, ?reason, step = self.control.step().label(), elapsed_ms = now.saturating_sub(self.since_ms), "stopping preparation");
        self.stopped_ms = Some(now);
        self.control.stop(reason);
    }

    fn report(&self) -> Report {
        Report {
            step: self.control.step().label(),
            since_ms: self.since_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backend, go_modules, setup_control};
    use cortexkit_test_support::ScratchDir;
    use std::{sync::atomic::AtomicBool, time::Instant};

    struct ReapProbe(Arc<AtomicBool>);

    impl backend::Execution for ReapProbe {
        fn release(&mut self) -> io::Result<()> {
            panic!("a timed-out execution must not start");
        }

        fn output(&self) -> io::Result<backend::Output> {
            panic!("a timed-out execution must not produce output");
        }

        fn wait(&mut self) -> io::Result<backend::ExecutionOutcome> {
            panic!("a timed-out execution must be reaped");
        }

        fn reap(&self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn a_dispatch_limit_seen_by_go_marks_the_checkout_and_reaps_prepared_work() {
        let scratch = ScratchDir::new("go-dispatch-limit");
        let mut config = Config::new(scratch.join("state"), "go-dispatch-limit");
        config.manual_tick = true;
        let runner = Runner::open(config).unwrap();
        let id = Uuid::now_v7();
        let checkout = scratch.join("checkout");
        let mut setup = Setup {
            id,
            cache_write_account: None,
            cpus: Vec::new(),
            memory_mib: None,
            request: serde_json::from_value(serde_json::json!({
                "job_id": id,
                "workspace_key": checkout,
                "repository_root": checkout,
                "cwd": checkout,
                "command": "exit 0",
                "env": {},
                "queue_wait_limit_s": 300,
                "snapshot_commit": "",
                "tree_hash": "",
                "integration_tip": "",
                "siblings": [],
                "bundles": [],
            }))
            .unwrap(),
            recorded: BTreeMap::new(),
            snapshots: None,
            #[cfg(target_os = "linux")]
            previous_snapshot: None,
        };
        let now = Instant::now();
        let control = Arc::new(SetupControl::with_deadline(now - Duration::from_secs(1)));
        runner.core.inner.lock().unwrap().setups.insert(
            id,
            ActiveSetup {
                control,
                since_ms: runner.now(),
                stopped_ms: None,
                overdue_reported_ms: None,
            },
        );

        let reaped = Arc::new(AtomicBool::new(false));
        assert!(!runner.core.trees.is_interrupted(&checkout));
        let result = runner.run_controlled_setup(&mut setup, |_| {
            let _step = setup_control::enter("prepare Go dependencies");
            let stop = setup_control::stop_check();
            let go = go_modules::Control::new(&stop, now + Duration::from_secs(600));
            assert!(go.check().is_err());

            // Return a prepared result so the stop must win even if preparation
            // returns successfully.
            Ok(Prepared {
                host_cwd: checkout.clone(),
                target: checkout.join("target"),
                wrapper: None,
                sandbox: None,
                vm: Some(Mutex::new(Some(Box::new(ReapProbe(reaped.clone()))))),
            })
        });
        let Err(error) = result else {
            panic!("the dispatch limit did not refuse the prepared job");
        };
        assert_eq!(
            limit_detail(&error).as_deref(),
            Some("preparing the checkout stopped after 15 minutes in the step \"installing packages\"")
        );
        assert!(runner.core.trees.is_interrupted(&checkout));
        assert!(reaped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!runner.core.inner.lock().unwrap().setups.contains_key(&id));
    }
}
