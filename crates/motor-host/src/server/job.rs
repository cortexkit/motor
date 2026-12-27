//! A caller negotiates while its runner boots or waits for a busy workspace.
//! The host answers from the assigned image's capabilities and spools the input,
//! then replays it once both the runner Hello and a validated Run are present.
use super::*;
use crate::jobs::{Assignment, SPOOL_LIMIT};
use crate::state::jobs::{billing_window, storage::ReplayCompletion, Execution};
use tokio::io::AsyncSeekExt;

mod runner_diagnostics;

/// How long the first `have` of a new workspace waits for the copy of a warm
/// disk. A copy normally takes well under a second; past this limit the caller
/// is better off sending its whole history than waiting.
const HAVE_COPY_WAIT: Duration = Duration::from_secs(3);

/// What a job gets, on top of its queue-wait limit, from the start of its VM's
/// boot until its command starts. Boot, upload and preparation are not a wait
/// for room: a job that waited long elsewhere brings a limit of a few seconds
/// and still has to be prepared. The runner ends a preparation by itself after
/// 15 minutes and says why, so this comes later.
const PREPARATION_ALLOWANCE_MS: u64 = 20 * 60 * 1000;

/// The longest queue-wait limit a caller may ask for. Until its command starts, a
/// job can hold memory and a checkout here without being billed, so the caller
/// alone must not decide for how long. ck-motor asks for 12 hours unless a person
/// names another limit.
const MAX_QUEUE_WAIT_S: u64 = 24 * 60 * 60;

/// How long a guest may take to end its VM once it knows that its result is
/// stored. These are its steps, each with the longest time it can take by itself:
///
/// - the last requests to the compile cache: 2 minutes;
/// - reports that motor-host has not confirmed yet: 10 seconds;
/// - the shutdown by systemd, which waits 90 seconds twice for the services, for
///   the disks and for the processes that are left: 9 minutes.
const GUEST_END_MS: u64 = 12 * 60 * 1000;

#[derive(Default)]
pub(super) struct Launch {
    started: AtomicBool,
    /// Blocking steps now running for this launch. Preparing the account's
    /// image and copying a warm disk can overlap; only the last one to end may
    /// settle a job that was cancelled meanwhile.
    in_flight: AtomicUsize,
    cancelled: AtomicBool,
    pending: AtomicBool,
    prestart_limit_ms: Mutex<Option<u64>>,
    boot_ready_at_ms: Mutex<Option<u64>>,
    /// When the VM last took a new part of the caller's upload. A large upload
    /// over a slow line can take longer than the preparation may, so the time
    /// until the start counts from here. The runner ends an upload that stalls.
    upload_moved_at_ms: Mutex<Option<u64>>,
    /// When it took the first part.
    upload_began_at_ms: Mutex<Option<u64>>,
    #[cfg(test)]
    relay_result_gate: Mutex<Option<Arc<RelayResultGate>>>,
}

impl Launch {
    fn record_prestart_limit(&self, run: &motor_protocol::Run) -> u64 {
        let limit_ms = run.queue_wait_limit_s.saturating_mul(1000);
        *self.prestart_limit_ms.lock().expect("prestart limit") = Some(limit_ms);
        limit_ms
    }

    /// How long the job may take to start its command, once its Run is known.
    fn start_limit_ms(&self, boot_started: bool) -> Option<u64> {
        let queue_limit = (*self.prestart_limit_ms.lock().expect("prestart limit"))?;
        // Before its boot, a job whose disk is ready waits for memory, and only
        // its queue-wait limit counts.
        let allowance = if boot_started {
            PREPARATION_ALLOWANCE_MS
        } else {
            0
        };
        Some(queue_limit.saturating_add(allowance))
    }

    /// When the time for `start_limit_ms` began.
    fn start_limit_from_ms(&self) -> Option<u64> {
        let ready = *self.boot_ready_at_ms.lock().expect("boot ready time");
        let moved = *self.upload_moved_at_ms.lock().expect("upload time");
        ready.max(moved)
    }

    fn upload_ms(&self) -> u64 {
        let began = *self.upload_began_at_ms.lock().expect("upload time");
        let moved = *self.upload_moved_at_ms.lock().expect("upload time");
        moved
            .zip(began)
            .map_or(0, |(moved, began)| moved.saturating_sub(began))
    }
}

#[cfg(test)]
#[derive(Default)]
struct RelayResultGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

struct LaunchSession(Arc<Launch>);
impl Drop for LaunchSession {
    fn drop(&mut self) {
        self.0.pending.store(false, Ordering::SeqCst);
    }
}

pub(super) fn error_cause(error: &anyhow::Error) -> String {
    typed_error_cause(error)
        .or_else(|| {
            error
                .downcast_ref::<SessionRefusal>()
                .map(ToString::to_string)
        })
        .or_else(|| {
            let join = error.downcast_ref::<tokio::task::JoinError>()?;
            Some(
                if join.is_panic() {
                    "task panicked"
                } else {
                    "task cancelled"
                }
                .to_owned(),
            )
        })
        .unwrap_or_else(|| "host error".to_owned())
}

fn tick_step<T, E: Into<anyhow::Error>>(
    failure: &mut Option<anyhow::Error>,
    step: &'static str,
    result: std::result::Result<T, E>,
) {
    if let Err(error) = result {
        let error = error.into();
        tracing::warn!(step, cause = %error_cause(&error), "job_tick_step_failed");
        failure.get_or_insert(error);
    }
}

/// How often the tick reads every finished job it still keeps, rather than
/// only the unfinished ones. A server keeps thousands of finished jobs, and
/// what this pass does for them (dropping returned files an hour after the job
/// ended, repeating a missed release) can wait.
const FINISHED_PASS_MS: u64 = 10_000;

/// What this process has already done for finished jobs. Lost on restart,
/// which costs one more (idempotent) release and expiry of each.
#[derive(Default)]
pub(super) struct FinishedJobs {
    /// When the last pass over every finished job ran.
    pass_at_ms: Option<u64>,
    /// Jobs whose resources may still have to be released: every job an
    /// earlier tick saw unfinished, so the tick after its end releases it
    /// without waiting for the next pass.
    unreleased: BTreeSet<String>,
    released: BTreeSet<String>,
    /// Jobs whose returned files have expired, or that returned none.
    expired: BTreeSet<String>,
    /// The last job of the previous batch of deleted executions, while more
    /// may follow it.
    forget_after: Option<String>,
}

struct ExpiredDeadline {
    reason: &'static str,
    limit_source: &'static str,
    detail: String,
    measured_from_ms: Option<u64>,
    deadline_ms: Option<u64>,
    /// The job ends as never started, and ck-motor books it again.
    never_started: bool,
}

/// A length of time as a person reads it.
fn minutes(ms: u64) -> String {
    match ms / 60_000 {
        0 => "less than a minute".into(),
        1 => "1 minute".into(),
        n => format!("{n} minutes"),
    }
}

impl Runtime {
    pub(super) fn job_admin(&self, job: &str, request: &Value) -> Result<Value> {
        let id = uuid::Uuid::parse_str(job)?;
        ensure!(id.to_string() == job, "invalid execution id");
        ensure!(
            self.host
                .lock()
                .expect("host lock")
                .snapshot
                .per_job
                .executions
                .contains_key(job),
            "unknown execution"
        );
        // Preserve the provisioning boundary of tenant administration: local
        // operators can inspect or cancel this VM, never change its identity,
        // disks, or admission policy through this route.
        let fields: &[&str] = match request["op"].as_str() {
            Some("status") => &["op"],
            Some("cancel") => &["op", "job_id"],
            Some("diagnostics") => &["op", "https", "since_unix_s", "until_unix_s", "jti"],
            _ => anyhow::bail!("invalid job admin operation"),
        };
        ensure!(
            request
                .as_object()
                .is_some_and(|map| map.keys().all(|key| fields.contains(&key.as_str()))),
            "unknown job admin field"
        );
        let request: motor_protocol::TenantAgentRequest = serde_json::from_value(request.clone())?;
        match &request {
            motor_protocol::TenantAgentRequest::Cancel { job_id } => {
                ensure!(*job_id == id, "foreign job cancellation")
            }
            motor_protocol::TenantAgentRequest::Diagnostics { jti, .. } => {
                ensure!(jti.is_none_or(|jti| jti == id), "foreign job diagnostics")
            }
            _ => {}
        }
        self.control.job_admin(job, &serde_json::to_value(request)?)
    }

    fn launch_phase(&self, job: &str, starts_vm: bool) -> Result<Arc<Launch>> {
        let operations = self
            .job_stops
            .lock()
            .expect("job stops")
            .entry(job.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _operation = operations.lock().expect("job stop");
        ensure!(
            self.host.lock().expect("host lock").snapshot.leases[job].state != LeaseState::Ended,
            "job cancelled before launch"
        );
        let launch = self.job_launches.lock().expect("job launches")[job].clone();
        if starts_vm {
            launch.started.store(true, Ordering::Release);
        }
        launch.in_flight.fetch_add(1, Ordering::SeqCst);
        Ok(launch)
    }

    /// Ends a step begun by `launch_phase`. A cancel that arrived during the
    /// step left the job for the last running step to settle.
    fn end_launch_phase(&self, job: &str, launch: &Launch, unclean: bool) -> Result<()> {
        launch.in_flight.fetch_sub(1, Ordering::SeqCst);
        if launch.cancelled.load(Ordering::SeqCst) {
            self.stop_job(job, true, unclean)?;
        }
        Ok(())
    }

    fn note_upload_moved(&self, job: &str, now_ms: u64) {
        let launches = self.job_launches.lock().expect("job launches");
        if let Some(launch) = launches.get(job) {
            launch
                .upload_began_at_ms
                .lock()
                .expect("upload time")
                .get_or_insert(now_ms);
            *launch.upload_moved_at_ms.lock().expect("upload time") = Some(now_ms);
        }
    }

    pub(super) fn per_job(&self) -> bool {
        matches!(
            self.host.lock().expect("host lock").settings,
            crate::config::HostSettings::PerJob(_)
        )
    }

    pub(super) fn stop_job(&self, job: &str, failed: bool, unclean: bool) -> Result<()> {
        let operations = self
            .job_stops
            .lock()
            .expect("job stops")
            .entry(job.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _operation = operations.lock().expect("job stop");
        let execution = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions
            .get(job)
            .cloned();
        let Some(execution) = execution else {
            return Ok(());
        };
        if !execution.ended {
            let delivered = self.host.lock().expect("host lock").snapshot.leases[job].delivered;
            if failed && !delivered {
                // End the lease before answering the caller. Host::delivered
                // cannot authorize any Run once this durable record is ended.
                self.host
                    .lock()
                    .expect("host lock")
                    .job_boot_failed(job, unix_ms())?;
            }
            let launch = self
                .job_launches
                .lock()
                .expect("job launches")
                .get(job)
                .cloned();
            if let Some(launch) = &launch {
                launch.cancelled.store(true, Ordering::SeqCst);
                if launch.in_flight.load(Ordering::SeqCst) != 0 {
                    return Ok(());
                }
            }
            if execution.boot_started
                && launch
                    .as_ref()
                    .is_none_or(|l| l.started.load(Ordering::Acquire))
            {
                self.host
                    .lock()
                    .expect("host lock")
                    .job_stop_intent(job, unclean)?;
                self.release_job_vm(job)?;
                self.collect_exits(unix_ms(), true, Some(job))?;
                // A successful stop call alone is not the durable exit receipt.
                // Retain reservations until receipt/ack, or the evidence bound.
                return Ok(());
            }
            let mut host = self.host.lock().expect("host lock");
            host.job_stopped_at(job, unclean, unix_ms())?;
        }
        self.publish_job_settlement(job)?;
        self.job_resources.release(job)
    }

    fn publish_job_settlement(&self, job: &str) -> Result<()> {
        if self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions[job]
            .replay_completion
            == Some(crate::state::jobs::storage::ReplayCompletion::Quarantined)
        {
            return Ok(());
        }
        let stream = self.job_stream(job)?;
        stream::publish_settlement(self, job, &stream)
    }

    /// Lease settlement does not release the helper's durable disk ownership.
    /// Retry unfinished release after a restart, but not on every tick in one process.
    fn release_job_vm(&self, job: &str) -> Result<()> {
        let stopped = || {
            self.helper_stopped_jobs
                .lock()
                .expect("helper stopped jobs")
        };
        if stopped().contains(job) {
            return Ok(());
        }
        // The helper can take a minute to answer. Only this job waits for it.
        self.vm_releases.with(job, || {
            if stopped().contains(job) {
                return Ok(());
            }
            self.control.stop_job(job)?;
            stopped().insert(job.to_owned());
            Ok(())
        })
    }

    pub(super) fn recover_jobs(self: &Arc<Self>) -> Result<()> {
        self.collect_job_exits(unix_ms())?;
        let executions: Vec<_> = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions
            .values()
            .cloned()
            .collect();
        for execution in executions {
            let job = &execution.claims.jti;
            if execution.ended {
                if let Ok(stream) = self.job_stream(job) {
                    if let Err(error) = stream::publish_settlement(self, job, &stream) {
                        tracing::warn!(jti = job, cause = %error_cause(&error), "job_final_replay_unavailable");
                    } else if let Err(error) = self.expire_stream(job, &stream, unix_ms()) {
                        // The replay is open now; expiring its returned files
                        // later would mean opening it again.
                        tracing::warn!(jti = job, cause = %error_cause(&error), "job_replay_expiry_failed");
                    }
                }
                self.job_resources.release(job)?;
                // A server can hold thousands of finished jobs. Close each
                // replay before opening the next.
                self.unload_finished_jobs();
                continue;
            }
            let assignment = self.job_resources.acquire(&execution)?;
            remove_spool(&assignment.spool)?;
            // The host saves `delivered` before it sends the first byte of
            // the Run. Only the connection that uploaded the Run can send
            // it, and that ended with the previous process. So a job
            // without the mark never started and never will: end it now,
            // rather than hold its VM and checkout for its whole time limit.
            let undelivered = {
                let mut host = self.host.lock().expect("host lock");
                let undelivered = host
                    .snapshot
                    .leases
                    .get(job)
                    .is_some_and(|lease| !lease.delivered && lease.started_at_ms.is_none());
                if undelivered {
                    // ck-motor takes this reason, with `ran: none`, as leave to
                    // ask for another server and send its upload again. A lease
                    // that ended before the restart keeps its own result.
                    let cut = refusal(
                        job,
                        "transfer_interrupted",
                        "the server's agent restarted before the command was sent",
                    );
                    host.job_refused(job, cut, unix_ms())?;
                }
                undelivered
            };
            if !execution.boot_started {
                self.stop_job(job, true, false)?;
            } else {
                // Never issue start_job for a boot-marked execution, including
                // one whose host died before the helper's reply arrived.
                let running = self.control.adopt_job(job)?;
                if undelivered {
                    if running {
                        // Like a cancel before delivery, this stop leaves the
                        // disk clean: no command ever wrote to it.
                        self.stop_job(job, true, false)?;
                    } else {
                        let mut host = self.host.lock().expect("host lock");
                        let now_ms = unix_ms();
                        host.job_boot_failed(job, now_ms)?;
                        host.job_vmm_gone(job, now_ms)?;
                    }
                    continue;
                }
                let cancelled = self
                    .host
                    .lock()
                    .expect("host lock")
                    .snapshot
                    .leases
                    .get(job)
                    .is_some_and(|lease| lease.state == LeaseState::Ended);
                let stored_terminal = cancelled
                    && self.job_stream(job).is_ok_and(|stream| {
                        stream
                            .with_store(|store| Ok(store.ended()))
                            .unwrap_or(false)
                    });
                if !running {
                    self.host
                        .lock()
                        .expect("host lock")
                        .job_vmm_gone(job, unix_ms())?;
                } else if execution
                    .evidence
                    .as_ref()
                    .is_some_and(crate::state::settlement::Evidence::hard_stop_pending)
                    || (cancelled && !stored_terminal)
                    || (!execution.runner_hello
                        && Self::boot_remaining(
                            &self.host.lock().expect("host lock"),
                            &execution,
                            unix_ms(),
                        )
                        .is_zero())
                {
                    self.stop_job(job, true, running)?;
                } else {
                    self.start_job_events(job.clone());
                    if execution.runner_hello
                        && self.host.lock().expect("host lock").snapshot.leases[job].delivered
                    {
                        if let Err(error) = self.resume_job_stream(&execution) {
                            tracing::error!(jti = job, cause = %error_cause(&error), "job_replay_resume_failed");
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn start_job_events(self: &Arc<Self>, job: String) {
        if !self
            .event_workers
            .lock()
            .expect("event workers")
            .insert(job.clone())
        {
            return;
        }
        let runtime = self.clone();
        std::thread::spawn(move || {
            while runtime
                .host
                .lock()
                .expect("host lock")
                .snapshot
                .per_job
                .executions
                .get(&job)
                .is_some_and(|e| !e.ended)
            {
                // The guest closes this channel when it shuts down, some time
                // before the helper reports the VM's exit. Reconnecting then
                // is expected to fail, so it warns nobody and tries less often.
                // A guest that still answers may have a last report to deliver
                // before it shuts down, and is asked as often as before.
                let ending = runtime
                    .host
                    .lock()
                    .expect("host lock")
                    .snapshot
                    .leases
                    .get(&job)
                    .is_none_or(|lease| lease.state == LeaseState::Ended);
                let mut refused = true;
                let result = (|| -> Result<()> {
                    let mut stream = if ending {
                        runtime.control.ending_job_events(&job)?
                    } else {
                        runtime.control.job_relay(&job, 53)?
                    };
                    refused = false;
                    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
                    let mut observation = LifecycleStream::default();
                    loop {
                        let frame = read_json(&mut stream)?;
                        if frame["type"] == "memory_sample" {
                            let sample: motor_protocol::MemorySample =
                                serde_json::from_value(frame)?;
                            ensure!(sample.jti.to_string() == job, "foreign job memory sample");
                            runtime
                                .host
                                .lock()
                                .expect("host lock")
                                .job_memory_sample(sample)?;
                            continue;
                        }
                        if observation.boundary(&frame)? {
                            let mut host = runtime.host.lock().expect("host lock");
                            let seq = host.snapshot.vms.get(&job).map_or(0, |vm| vm.event_seq);
                            if observation.caught_up(seq) {
                                host.job_observed_again(&job)?;
                            }
                            continue;
                        }
                        ensure!(frame["type"] == "event", "invalid job lifecycle frame");
                        let event: motor_protocol::TenantEvent = serde_json::from_value(frame)?;
                        ensure!(
                            event.jti.is_none_or(|id| id.to_string() == job),
                            "foreign job lifecycle frame"
                        );
                        {
                            let mut host = runtime.host.lock().expect("host lock");
                            host.event_observed(
                                &job,
                                &event,
                                unix_ms(),
                                observation.is_live(event.event_seq),
                            )?;
                            if observation.caught_up(event.event_seq) {
                                host.job_observed_again(&job)?;
                            }
                        }
                        runtime.observe_overdue_setup(&job, &event, unix_ms());
                        write_json(
                            &mut stream,
                            &json!({"type":"ack","event_seq":event.event_seq}),
                        )?;
                    }
                })();
                if let Err(error) = result {
                    tracing::debug!(jti = job, cause = %error_cause(&error), "job_lifecycle_detached");
                    std::thread::sleep(if ending && refused {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_millis(100)
                    });
                }
            }
            runtime
                .event_workers
                .lock()
                .expect("event workers")
                .remove(&job);
        });
    }

    /// A job that could not boot, run its whole limit and report before the
    /// broker gives up on it (see `billing_window`) is refused here as never
    /// started, so a long wait on this host never turns into unbilled work. An
    /// upload that takes long after this check is judged again at the start.
    /// Returns true when it refused.
    fn refuse_job_past_billing_window(
        &self,
        host: &mut Host,
        job: &str,
        now_ms: u64,
    ) -> Result<bool> {
        let crate::config::HostSettings::PerJob(settings) = &host.settings else {
            return Ok(false);
        };
        let lease = &host.snapshot.leases[job];
        if lease.delivered || lease.state == LeaseState::Ended {
            return Ok(false);
        }
        let deadline_ms = billing_window::window_end_ms(lease);
        let latest_finish_ms = now_ms
            .saturating_add(settings.boot_deadline_ms)
            .saturating_add(lease.claims.max_s.saturating_mul(1000))
            .saturating_add(billing_window::REPORT_MS);
        if latest_finish_ms <= deadline_ms {
            return Ok(false);
        }
        let detail = self.never_started_detail(host, job, now_ms);
        host.job_refused(job, refusal(job, "transfer_interrupted", &detail), now_ms)?;
        tracing::info!(
            jti = job,
            deadline_ms,
            latest_finish_ms,
            "job_billing_window_refused"
        );
        Ok(true)
    }

    /// Why a job could not start in time. ck-motor books it again a few times
    /// and then gives up, so a person with a slow line has to see the reason.
    fn never_started_detail(&self, host: &Host, job: &str, now_ms: u64) -> String {
        let uploaded = self
            .job_launches
            .lock()
            .expect("job launches")
            .get(job)
            .map_or(0, |launch| launch.upload_ms());
        let rest = "too little time was left to run it on this server, so it never started";
        if uploaded >= 60_000 {
            return format!(
                "the upload took {}; {rest}; on a slow connection a smaller upload helps",
                minutes(uploaded)
            );
        }
        let issued_ms = host.snapshot.per_job.executions[job]
            .claims
            .iat
            .saturating_mul(1000);
        let waited = minutes(now_ms.saturating_sub(issued_ms));
        format!("the job waited {waited}; {rest}")
    }

    /// Ends a job whose upload can no longer complete in time as never started,
    /// and returns whether it did. Only the task that passes the upload on to the
    /// runner may call this, before the last part, and it must not pass on more
    /// afterwards: that proves that the runner can't have started the command.
    fn end_unfinished_upload(&self, job: &str, now_ms: u64) -> Result<bool> {
        let mut host = self.host.lock_for("judge upload time").expect("host lock");
        let lease = &host.snapshot.leases[job];
        if lease.state == LeaseState::Ended
            || lease.started_at_ms.is_some()
            || now_ms <= billing_window::last_start_ms(lease)
        {
            return Ok(false);
        }
        let detail = self.never_started_detail(&host, job, now_ms);
        let terminal = refusal(job, "transfer_interrupted", &detail);
        host.receive_terminal_observed(job, terminal, now_ms, false)?;
        tracing::info!(jti = job, detail, "job_never_started");
        Ok(true)
    }

    fn authorize_job_boot(
        &self,
        job: &str,
        launch: &Launch,
        now_ms: impl Fn() -> u64,
    ) -> Result<Option<(Execution, tokio::time::Instant)>> {
        let mut host = self.host.lock_for("authorize VM boot").expect("host lock");
        if !launch.pending.load(Ordering::SeqCst) || !host.job_boot_disk_ready(job) {
            return Ok(None);
        }
        let now = now_ms();
        launch
            .boot_ready_at_ms
            .lock()
            .expect("boot ready time")
            .get_or_insert(now);
        if self.refuse_job_past_billing_window(&mut host, job, now)? {
            drop(host);
            self.stop_job(job, false, false)?;
            return Ok(None);
        }
        Ok(host.begin_job_boot_at(job, now)?.map(|execution| {
            let deadline =
                tokio::time::Instant::now() + Self::boot_remaining(&host, &execution, now_ms());
            (execution, deadline)
        }))
    }

    fn boot_remaining(host: &Host, execution: &Execution, now_ms: u64) -> Duration {
        let crate::config::HostSettings::PerJob(settings) = &host.settings else {
            return Duration::ZERO;
        };
        Duration::from_millis(execution.boot_started_at_ms.map_or(0, |at| {
            at.saturating_add(settings.boot_deadline_ms)
                .saturating_sub(now_ms)
        }))
    }

    fn poll_job_adoption(&self, job: &str, now_ms: u64) -> Result<bool> {
        let mut polls = self.job_adoptions.lock().expect("job adoptions");
        if let Some(last) = polls.get(job) {
            if now_ms >= last.at_ms && now_ms - last.at_ms < 2000 {
                return Ok(last.running);
            }
        }
        // Failed requests consume the interval too, without claiming the VM
        // disappeared. Deadlines and the evidence window are checked every tick.
        let running = self.control.adopt_job(job);
        if matches!(running, Ok(false)) {
            tracing::info!(jti = job, "job_vmm_gone");
        }
        let stop_retry_after_ms = polls.get(job).and_then(|last| last.stop_retry_after_ms);
        polls.insert(
            job.to_owned(),
            Adoption {
                at_ms: now_ms,
                running: running.as_ref().copied().unwrap_or(true),
                stop_retry_after_ms,
            },
        );
        running
    }

    fn expired_job_deadline(
        &self,
        host: &Host,
        e: &Execution,
        now_ms: u64,
    ) -> Option<ExpiredDeadline> {
        let crate::config::HostSettings::PerJob(settings) = &host.settings else {
            return None;
        };
        if e.ended {
            return None;
        }
        if e.boot_started && !e.runner_hello {
            let deadline_ms = e
                .boot_started_at_ms
                .map(|at| at.saturating_add(settings.boot_deadline_ms));
            if deadline_ms.is_none_or(|deadline| now_ms >= deadline) {
                return Some(ExpiredDeadline {
                    reason: "boot_deadline",
                    limit_source: "host_boot_deadline",
                    detail: "server stopped the job at its VM boot deadline".into(),
                    measured_from_ms: e.boot_started_at_ms,
                    deadline_ms,
                    never_started: false,
                });
            }
        }
        // The command is over, so its time limits no longer matter.
        let ending = self.guest_ends.lock().expect("guest ends");
        if let Some(&told) = ending.get(&e.claims.jti) {
            let deadline = told.saturating_add(GUEST_END_MS);
            return (now_ms >= deadline).then(|| ExpiredDeadline {
                reason: "guest_end",
                limit_source: "guest_end_limit",
                detail: "server stopped the VM: it did not end after its job".into(),
                measured_from_ms: Some(told),
                deadline_ms: Some(deadline),
                never_started: false,
            });
        }
        drop(ending);
        let lease = &host.snapshot.leases[&e.claims.jti];
        let Some(started) = lease.started_at_ms else {
            return [
                self.expired_start_window(host, e, now_ms),
                self.expired_start_limit(e, now_ms),
            ]
            .into_iter()
            .flatten()
            .min_by_key(|expired| expired.deadline_ms);
        };
        let finish = started.saturating_add(e.claims.max_s.saturating_mul(1000));
        let last_finish = billing_window::last_finish_ms(lease);
        let (deadline, limit_source, detail) = if last_finish < finish {
            let waited = started.saturating_sub(e.claims.iat.saturating_mul(1000));
            let detail = format!(
                "server stopped the job: its time limit was shortened to {}, because it waited or uploaded for {} before it started",
                minutes(last_finish.saturating_sub(started)),
                minutes(waited),
            );
            (last_finish, "billing_window", detail)
        } else {
            let detail = "server stopped the job at its runtime limit".to_owned();
            let deadline = finish.saturating_add(crate::billing::BACKSTOP_CANCEL_GRACE_MS);
            (deadline, "claim_runtime_limit", detail)
        };
        (now_ms >= deadline).then_some(ExpiredDeadline {
            reason: "runtime_limit",
            limit_source,
            detail,
            measured_from_ms: Some(started),
            deadline_ms: Some(deadline),
            never_started: false,
        })
    }

    /// The end of the billing window for a job whose start isn't known.
    fn expired_start_window(
        &self,
        host: &Host,
        e: &Execution,
        now_ms: u64,
    ) -> Option<ExpiredDeadline> {
        let crate::config::HostSettings::PerJob(settings) = &host.settings else {
            return None;
        };
        let lease = &host.snapshot.leases[&e.claims.jti];
        // The runner starts a command without asking the host, and its report can
        // still be on the way. So a job whose Run was passed on is only given up
        // at the last moment, and without a word on whether it ran. An upload that
        // can't complete in time ends earlier, see `end_unfinished_upload`.
        let deadline = if lease.delivered {
            billing_window::last_finish_ms(lease)
        } else {
            // Before the Run is passed on, the job is refused as soon as it
            // can't have its full time any more.
            billing_window::last_full_start_ms(lease).saturating_sub(settings.boot_deadline_ms)
        };
        (now_ms > deadline).then(|| ExpiredDeadline {
            reason: "billing_window",
            limit_source: "billing_window",
            detail: "server stopped the job: no time was left in which the broker accepts its usage report".into(),
            measured_from_ms: Some(e.claims.iat.saturating_mul(1000)),
            deadline_ms: Some(deadline),
            never_started: !lease.delivered,
        })
    }

    /// The caller's own limit for the time before the start.
    fn expired_start_limit(&self, e: &Execution, now_ms: u64) -> Option<ExpiredDeadline> {
        let launch = self
            .job_launches
            .lock()
            .expect("job launches")
            .get(&e.claims.jti)
            .cloned();
        // Waiting for another job to release the checkout disk does not
        // spend the caller's queue budget. Recovery handles unbooted jobs separately.
        let (limit, limit_source) = match &launch {
            // A reused checkout can boot before Run arrives. Until
            // then the boot deadline and lease expiry bound the launch.
            Some(launch) => (
                launch.start_limit_ms(e.boot_started)?,
                "run_queue_wait_limit",
            ),
            None => (
                e.claims.max_s.saturating_mul(1000),
                "restart_claim_runtime_limit",
            ),
        };
        let at = launch
            .as_ref()
            .and_then(|launch| launch.start_limit_from_ms())
            .or(e.boot_started_at_ms)
            .or_else(|| e.boot_started.then(|| e.claims.iat.saturating_mul(1000)))?;
        let deadline = at
            .saturating_add(limit)
            .saturating_add(crate::billing::BACKSTOP_CANCEL_GRACE_MS);
        (now_ms >= deadline).then(|| ExpiredDeadline {
            reason: "prestart_limit",
            limit_source,
            detail: "server stopped the job at its pre-start limit".into(),
            measured_from_ms: Some(at),
            deadline_ms: Some(deadline),
            never_started: false,
        })
    }

    /// Stops the jobs that the broker no longer counts on this server: it has
    /// settled them, or given them to another one. Its contract asks for that.
    /// The host's own entries, for jobs past their time limit, only go away: the
    /// deadlines above have stopped those jobs already.
    fn stop_disowned_jobs(&self, now_ms: u64) -> Result<()> {
        let pending: Vec<_> = {
            let host = self.host.lock().expect("host lock");
            let running = |job: &str| {
                let lease = host.snapshot.leases.get(job).filter(|lease| {
                    lease.state != LeaseState::Ended
                        && lease.refusal == Some(crate::state::Refusal::Auth)
                });
                let execution = host.snapshot.per_job.executions.get(job);
                lease
                    .and(execution)
                    .filter(|execution| !execution.ended)
                    .map(|e| {
                        let gone = e.evidence.as_ref().is_some_and(|e| e.gone_at_ms.is_some());
                        (e.runner_hello, gone)
                    })
            };
            let jobs = host.snapshot.pending_cancels.keys();
            jobs.map(|job| (job.clone(), running(job))).collect()
        };
        let mut failure = None;
        for (job, running) in pending {
            let result = (|| -> Result<()> {
                // A VM that is gone needs no stop, and the helper may still say
                // how it ended.
                let gone = running.is_some_and(|(hello, gone)| {
                    gone || (hello && matches!(self.poll_job_adoption(&job, now_ms), Ok(false)))
                });
                if gone {
                    self.host
                        .lock()
                        .expect("host lock")
                        .job_vmm_gone(&job, now_ms)?;
                } else if running.is_some() {
                    let detail = "server stopped the job: the CortexKit service no longer counts it on this server";
                    let mut host = self.host.lock().expect("host lock");
                    let booted = host.snapshot.per_job.executions[&job].boot_started;
                    if booted {
                        host.job_deadline_stop(&job, detail, now_ms)?;
                    } else {
                        let refused = refusal(&job, "transfer_interrupted", detail);
                        host.job_refused(&job, refused, now_ms)?;
                    }
                    tracing::info!(jti = job, "job_disowned_by_broker");
                    drop(host);
                    self.stop_job(&job, true, booted)?;
                }
                // The end of the job is stored. A stop that failed is repeated
                // for as long as the VM lives.
                self.host
                    .lock()
                    .expect("host lock")
                    .cancel_delivered(&job)?;
                Ok(())
            })();
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Starts the time in which a finished job's guest has to end its VM, also
    /// for guests that were told by an earlier motor-host.
    fn watch_guest_ends(&self, now_ms: u64) {
        let host = self.host.lock().expect("host lock");
        let executions = &host.snapshot.per_job.executions;
        let mut ends = self.guest_ends.lock().expect("guest ends");
        ends.retain(|job, _| executions.get(job).is_some_and(|e| !e.ended));
        for (job, execution) in executions.open() {
            if execution.evidence.as_ref().is_some_and(|evidence| {
                evidence.winner == Some(crate::state::settlement::Winner::Guest)
                    && evidence.unclean_stop == Some(false)
                    && evidence.exit.is_none()
            }) {
                ends.entry(job.clone()).or_insert(now_ms);
            }
        }
    }

    pub(super) fn tick_jobs(self: &Arc<Self>, now_ms: u64) -> Result<()> {
        if !self.per_job() {
            return Ok(());
        }
        self.probe_storage_at(now_ms);
        let mut failure = None;
        tick_step(
            &mut failure,
            "exits",
            self.collect_job_exits_at(now_ms, false),
        );
        {
            let host = self.host.lock().expect("host lock");
            self.job_adoptions
                .lock()
                .expect("job adoptions")
                .retain(|job, _| {
                    host.snapshot.per_job.executions.get(job).is_some_and(|e| {
                        !e.ended && e.evidence.as_ref().is_none_or(|e| e.exit.is_none())
                    })
                });
        }
        self.watch_guest_ends(now_ms);
        let due: Vec<_> = {
            let host = self.host.lock().expect("host lock");
            host.snapshot
                .per_job
                .executions
                .open()
                .filter(|(_, e)| self.expired_job_deadline(&host, e, now_ms).is_some())
                .map(|(_, e)| (e.claims.jti.clone(), e.runner_hello))
                .collect()
        };
        for (job, hello) in due {
            // If a VM disappeared while the host was down, still allow time
            // for a delayed helper exit report. The execution deadline alone
            // cannot prove how the VM ended.
            let known_gone = self
                .host
                .lock()
                .expect("host lock")
                .snapshot
                .per_job
                .executions[&job]
                .evidence
                .as_ref()
                .is_some_and(|e| e.gone_at_ms.is_some());
            if hello && (known_gone || matches!(self.poll_job_adoption(&job, now_ms), Ok(false))) {
                tick_step(
                    &mut failure,
                    "expired_vmm_gone",
                    self.host
                        .lock()
                        .expect("host lock")
                        .job_vmm_gone(&job, now_ms),
                );
                continue;
            }
            let stop = (|| -> Result<()> {
                let mut host = self
                    .host
                    .lock_for("settle job deadline")
                    .expect("host lock");
                let execution = &host.snapshot.per_job.executions[&job];
                // Hello or Started may have arrived while the helper checked
                // liveness. Use the clocks that still apply when settling.
                let Some(deadline) = self.expired_job_deadline(&host, execution, now_ms) else {
                    return Ok(());
                };
                if deadline.never_started {
                    self.refuse_job_past_billing_window(&mut host, &job, now_ms)?;
                    drop(host);
                    self.publish_job_settlement(&job)?;
                    // No command wrote to the disk of a job without its Run.
                    return self.stop_job(&job, false, false);
                }
                if !execution.boot_started {
                    host.job_refused(
                        &job,
                        refusal(
                            &job,
                            "queue_wait_exceeded",
                            "queue-wait budget expired before VM boot and Run delivery",
                        ),
                        now_ms,
                    )?;
                } else if host.job_deadline_stop(&job, &deadline.detail, now_ms)? {
                    tracing::info!(
                        jti = job,
                        reason = deadline.reason,
                        limit_source = deadline.limit_source,
                        deadline_ms = deadline.deadline_ms,
                        measured_from_ms = deadline.measured_from_ms,
                        "job_deadline_stop"
                    );
                    if deadline.reason == "guest_end" {
                        tracing::warn!(jti = job, "job_vm_did_not_end");
                    }
                }
                drop(host);
                self.stop_job(&job, true, true)
            })();
            tick_step(&mut failure, "stop_expired", stop);
        }
        tick_step(
            &mut failure,
            "stop_disowned_jobs",
            self.stop_disowned_jobs(now_ms),
        );
        tick_step(
            &mut failure,
            "stop_overdue_setups",
            self.stop_overdue_setups(now_ms),
        );
        let active: Vec<_> = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions
            .open()
            .map(|(_, e)| e)
            .filter(|e| {
                e.boot_started && !e.ended && e.evidence.as_ref().is_none_or(|e| e.exit.is_none())
            })
            .cloned()
            .collect();
        for execution in active {
            let job = &execution.claims.jti;
            // A local launch can be between blocking preparation/start calls
            // or still initializing the guest. Only a completed launch, or
            // restart recovery with no local launch, can be adopted safely.
            if self
                .job_launches
                .lock()
                .expect("job launches")
                .get(job)
                .is_some_and(|launch| {
                    launch.pending.load(Ordering::SeqCst)
                        || launch.in_flight.load(Ordering::SeqCst) != 0
                })
            {
                continue;
            }
            let gone = if execution
                .evidence
                .as_ref()
                .and_then(|e| e.gone_at_ms)
                .is_some()
            {
                true
            } else {
                match self.poll_job_adoption(job, now_ms) {
                    Ok(running) => !running,
                    Err(error) => {
                        tick_step(&mut failure, "adopt", Err::<(), _>(error));
                        false
                    }
                }
            };
            if !gone
                && execution
                    .evidence
                    .as_ref()
                    .is_some_and(crate::state::settlement::Evidence::hard_stop_pending)
            {
                tick_step(&mut failure, "stop", self.stop_job(job, false, true));
            }
            if gone {
                // Only absence detection is paced. Once observed, the evidence
                // window is checked every tick, not once per adoption interval.
                let result = self
                    .host
                    .lock()
                    .expect("host lock")
                    .job_vmm_gone(job, now_ms);
                if result.is_err() {
                    tick_step(&mut failure, "vmm_gone", result);
                    continue;
                }
                let expired = {
                    let host = self.host.lock().expect("host lock");
                    let crate::config::HostSettings::PerJob(s) = &host.settings else {
                        unreachable!()
                    };
                    host.snapshot.per_job.executions[job]
                        .evidence
                        .as_ref()
                        .and_then(|e| e.gone_at_ms)
                        .is_some_and(|first| {
                            now_ms >= first.saturating_add(s.exit_evidence_bound_ms)
                        })
                };
                if expired {
                    // The durable lost outcome is deliverable even while the
                    // helper still holds the disk. Publishing commits that
                    // outcome; only successful stop permits disk detachment.
                    tick_step(&mut failure, "gap_replay", self.publish_job_settlement(job));
                    if self
                        .job_adoptions
                        .lock()
                        .expect("job adoptions")
                        .get(job)
                        .and_then(|last| last.stop_retry_after_ms)
                        .is_some_and(|at| now_ms < at)
                    {
                        continue;
                    }
                    // Keep the disk attached until the helper has released it.
                    // Absence and even a durable receipt prove no such release.
                    if let Err(error) = self.release_job_vm(job) {
                        self.job_adoptions
                            .lock()
                            .expect("job adoptions")
                            .entry(job.clone())
                            .or_insert(Adoption {
                                at_ms: now_ms,
                                running: false,
                                stop_retry_after_ms: None,
                            })
                            .stop_retry_after_ms = Some(now_ms.saturating_add(5000));
                        tick_step(&mut failure, "release_gone_vm", Err::<(), _>(error));
                        continue;
                    }
                    let result = self
                        .host
                        .lock()
                        .expect("host lock")
                        .job_stopped_at(job, true, now_ms);
                    tick_step(&mut failure, "stopped", result);
                }
            }
        }
        let full_pass = self.settle_finished_jobs(now_ms, &mut failure);
        tick_step(
            &mut failure,
            "billing",
            self.host.lock().expect("host lock").billing_tick(now_ms),
        );
        if full_pass {
            self.expire_open_streams(now_ms, &mut failure);
        }
        let result = self.host.lock().expect("host lock").retention_tick(now_ms);
        tick_step(&mut failure, "retention", result);
        if full_pass {
            self.unload_finished_jobs();
            tick_step(&mut failure, "forget_jobs", self.forget_finished_jobs());
            tick_step(
                &mut failure,
                "remove_images",
                self.job_resources.remove_unused(),
            );
            tick_step(
                &mut failure,
                "unused_disks",
                self.delete_unused_disks(now_ms),
            );
        }
        tick_step(&mut failure, "recoveries", self.tick_recoveries(now_ms));
        tick_step(
            &mut failure,
            "account_removals",
            self.start_removals(now_ms),
        );
        self.tick_balloon(now_ms);
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    }

    /// Finishes jobs whose VM is gone: closes their replay, releases their
    /// resources and drops expired returned files. A tick handles the jobs that
    /// can need it now; every `FINISHED_PASS_MS` it goes over all finished
    /// jobs instead, and returns true.
    fn settle_finished_jobs(&self, now_ms: u64, failure: &mut Option<anyhow::Error>) -> bool {
        let full_pass;
        let mut due = Vec::new();
        let mut expiring = Vec::new();
        {
            // One lock for all of them: taking the host lock reads the clock
            // twice, which for thousands of jobs costs more than the work.
            let host = self.host.lock().expect("host lock");
            let executions = &host.snapshot.per_job.executions;
            let mut finished = self.finished_jobs.lock().expect("finished jobs");
            let finished = &mut *finished;
            full_pass = finished
                .pass_at_ms
                .is_none_or(|at| now_ms < at || now_ms - at >= FINISHED_PASS_MS);
            for (job, execution) in executions.open() {
                if !finished.released.contains(job) {
                    finished.unreleased.insert(job.clone());
                } else if execution.ended && execution.replay_completion.is_none() {
                    due.push(job.clone());
                }
            }
            if full_pass {
                finished.pass_at_ms = Some(now_ms);
                for jobs in [
                    &mut finished.unreleased,
                    &mut finished.released,
                    &mut finished.expired,
                ] {
                    jobs.retain(|job| executions.contains_key(job));
                }
                self.helper_stopped_jobs
                    .lock()
                    .expect("helper stopped jobs")
                    .retain(|job| executions.contains_key(job));
                for (job, execution) in executions.iter().filter(|(_, e)| e.ended) {
                    if !finished.released.contains(job) {
                        finished.unreleased.insert(job.clone());
                    }
                    // A quarantined replay keeps its files as evidence.
                    if execution.replay_completion != Some(ReplayCompletion::Quarantined)
                        && !finished.expired.contains(job)
                        && crate::billing::chunk_retention_over(&host.snapshot, job, now_ms)
                    {
                        expiring.push(job.clone());
                    }
                }
            }
            due.extend(
                finished
                    .unreleased
                    .iter()
                    .filter(|job| executions.get(job).is_some_and(|e| e.ended))
                    .cloned(),
            );
        }
        due.sort_unstable();
        for job in due {
            let open_replay = self
                .host
                .lock()
                .expect("host lock")
                .snapshot
                .per_job
                .executions
                .get(&job)
                .is_some_and(|e| e.replay_completion.is_none());
            if open_replay {
                tick_step(
                    failure,
                    "settlement_replay",
                    self.publish_job_settlement(&job),
                );
            }
            // Release is durable and idempotent, including across host
            // restarts, so once is enough. A failed release is retried on
            // every tick.
            let released = self
                .finished_jobs
                .lock()
                .expect("finished jobs")
                .released
                .contains(&job);
            if !released {
                let result = self.job_resources.release(&job);
                if result.is_ok() {
                    let mut finished = self.finished_jobs.lock().expect("finished jobs");
                    finished.unreleased.remove(&job);
                    finished.released.insert(job);
                }
                tick_step(failure, "release", result);
            }
        }
        for job in expiring {
            let terminal = self
                .host
                .lock()
                .expect("host lock")
                .snapshot
                .per_job
                .executions
                .get(&job)
                .is_some_and(|e| e.replay_completion == Some(ReplayCompletion::Terminal));
            if terminal {
                let result = self
                    .job_stream(&job)
                    .and_then(|stream| self.expire_stream(&job, &stream, now_ms));
                tick_step(failure, "expire_job_replay", result);
                self.unload_finished_jobs();
            }
        }
        full_pass
    }

    /// Expires returned files of replays whose execution has not ended or
    /// whose completion is not recorded, which `settle_finished_jobs` skips.
    fn expire_open_streams(&self, now_ms: u64, failure: &mut Option<anyhow::Error>) {
        let streams: Vec<_> = {
            let streams = self.job_streams.lock().expect("job streams");
            let finished = self.finished_jobs.lock().expect("finished jobs");
            streams
                .iter()
                .filter(|(job, _)| !finished.expired.contains(*job))
                .map(|(job, stream)| (job.clone(), stream.clone()))
                .collect()
        };
        for (job, stream) in streams {
            let result = self.expire_stream(&job, &stream, now_ms);
            tick_step(failure, "expire_replay", result);
        }
    }

    fn expire_stream(&self, job: &str, stream: &stream::Stream, now_ms: u64) -> Result<()> {
        if stream.expire_chunks(now_ms)? {
            self.finished_jobs
                .lock()
                .expect("finished jobs")
                .expired
                .insert(job.to_owned());
        }
        Ok(())
    }

    /// Runs one sampling pass. Helper reads may block behind VM startup, so
    /// callers must run this off the host's maintenance tick.
    pub fn sample_job_residents(&self, now_ms: u64) {
        let due = self
            .host
            .lock()
            .expect("host lock")
            .resident_samples_due(now_ms);
        for job in due {
            let result = self.control.job_memory(&job);
            self.host
                .lock()
                .expect("host lock")
                .record_job_resident(&job, now_ms, result);
        }
    }

    fn collect_job_exits(&self, now_ms: u64) -> Result<()> {
        self.collect_job_exits_at(now_ms, true)
    }

    fn collect_job_exits_at(&self, now_ms: u64, force: bool) -> Result<()> {
        self.collect_exits(now_ms, force, None)
    }

    /// Settles jobs whose VM has exited. A caller that needs the outcome of one
    /// job names it: this then waits for another thread that is already at that
    /// job, and leaves the other jobs to the next tick. Without a name it skips
    /// a job that another thread is settling. So one job whose VM the helper
    /// is slow to stop holds up no caller of another.
    fn collect_exits(&self, now_ms: u64, force: bool, only: Option<&str>) -> Result<()> {
        let mut failure = None;
        let settle = |job: &str, work: &dyn Fn() -> Result<()>| match only {
            Some(_) => self.exit_work.with(job, work),
            None => self.exit_work.try_with(job, work).unwrap_or(Ok(())),
        };
        // Idle ticks run more often than helper polling needs to. A stopping
        // or gone VM still needs prompt exit evidence for settlement. Explicit
        // stop/restart polls and acknowledgement of stored helper exit reports
        // remain immediate.
        let awaiting_exit = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions
            .open()
            .any(|(_, e)| {
                !e.ended
                    && e.evidence.as_ref().is_some_and(|e| {
                        e.exit.is_none() && (e.gone_at_ms.is_some() || e.stop.is_some())
                    })
            });
        let poll = {
            let mut last_poll = self.job_exits.lock().expect("job exit collection");
            let poll = force
                || awaiting_exit
                || last_poll.is_none_or(|last| now_ms < last || now_ms - last >= 1000);
            if poll {
                *last_poll = Some(now_ms);
            }
            poll
        };
        let reports = match poll.then(|| self.control.job_exits()).transpose() {
            Ok(None) => Vec::new(),
            Ok(Some(reports)) => reports,
            Err(error) => {
                tick_step(&mut failure, "poll_exits", Err::<(), _>(error));
                Vec::new()
            }
        };
        let asked = |job: &str| only.is_none_or(|only| only == job);
        for report in reports.iter().filter(|report| asked(&report.job_id)) {
            let result = settle(&report.job_id, &|| {
                let accepted = self
                    .host
                    .lock_for("record VM exit")
                    .expect("host lock")
                    .job_exit_received(report, now_ms)?;
                if accepted {
                    tracing::info!(jti = %report.job_id, oom_kill = report.oom_kill, "job_exit_received");
                    self.finish_job_exit(report)?;
                }
                Ok(())
            });
            tick_step(&mut failure, "exit_receipt", result);
        }
        // A crash after helper acknowledgement can remove the report from its
        // next poll. The host's durable receipt remains enough to finish release.
        let receipts: Vec<_> = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions
            .open()
            .map(|(_, e)| e)
            // Normal receipt settlement commits ended only after helper stop
            // succeeds. Do not replay that completed cleanup just because the
            // process-local stop cache is empty after restart. Older hosts could
            // end an execution while still awaiting its exit receipt, so preserve
            // release retries when that wait expired.
            .filter(|e| asked(&e.claims.jti) && !e.vm_release_proved())
            .filter(|e| {
                !e.ended
                    || !self
                        .helper_stopped_jobs
                        .lock()
                        .expect("helper stopped jobs")
                        .contains(&e.claims.jti)
            })
            .filter_map(|e| e.evidence.as_ref()?.exit.as_ref().map(|r| r.report()))
            .collect();
        for report in receipts {
            let result = settle(&report.job_id, &|| self.finish_job_exit(&report));
            tick_step(&mut failure, "finish_exit", result);
        }
        failure.map_or(Ok(()), Err)
    }

    /// The caller holds the job's `exit_work` lock.
    fn finish_job_exit(&self, report: &motor_vm_helper::job::ExitReport) -> Result<()> {
        let already_ended = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions[&report.job_id]
            .ended;
        let acknowledged = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions[&report.job_id]
            .evidence
            .as_ref()
            .is_some_and(|e| e.acknowledged);
        if !acknowledged {
            self.control.ack_job_exit(report)?;
            self.host
                .lock()
                .expect("host lock")
                .job_exit_acknowledged(report)?;
        }
        // A late receipt may belong to a lease already ended through the
        // evidence bound. It still needs the helper's disk release.
        self.release_job_vm(&report.job_id)?;
        {
            let mut host = self
                .host
                .lock_for("release checkout after VM exit")
                .expect("host lock");
            let unclean = host.snapshot.per_job.executions[&report.job_id]
                .evidence
                .as_ref()
                .and_then(|e| e.unclean_stop)
                .unwrap_or(true);
            host.job_stopped_at(&report.job_id, unclean, unix_ms())?;
        }
        if !already_ended {
            self.publish_job_settlement(&report.job_id)?;
        }
        self.job_resources.release(&report.job_id)
    }

    /// Record pressure before the helper can remove any VM evidence.
    pub fn stop_job_pressure(&self, job: &str, now_ms: u64) -> Result<()> {
        self.host.lock().expect("host lock").job_host_stop(
            job,
            crate::state::settlement::StopCause::HostPressure,
            now_ms,
        )?;
        self.stop_job(job, false, true)
    }

    fn observe_job_frame(&self, job: &str, frame: &Value) -> Result<Option<Value>> {
        let mut host = self.host.lock().expect("host lock");
        match frame["type"].as_str() {
            Some("started") => host.job_started(job, unix_ms())?,
            Some("refusal")
                if matches!(
                    frame["reason"].as_str(),
                    Some("transfer_interrupted" | "bundle_rejected")
                ) =>
            {
                host.job_transfer_refused(job)?;
            }
            Some("terminal") => {
                host.receive_terminal(job, frame.clone(), unix_ms())?;
                // Relay the recorded winner, including removal of unauthenticated
                // host-stop claims, rather than a later guest terminal.
                return Ok(host.snapshot.billing[job].terminal.clone());
            }
            _ => {}
        }
        Ok(None)
    }
}

fn remove_spool(path: &std::path::Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub(super) struct Adoption {
    at_ms: u64,
    running: bool,
    // Failed gap cleanup must not hammer the helper or log on every idle tick.
    stop_retry_after_ms: Option<u64>,
}

struct Spool {
    path: std::path::PathBuf,
    file: tokio::fs::File,
    bytes: u64,
}
impl Spool {
    fn create(path: &std::path::Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        Ok(Self {
            path: path.to_owned(),
            file: tokio::fs::File::from_std(file),
            bytes: 0,
        })
    }
    /// Whether the largest frame still fits. While it doesn't, the queued
    /// session stops reading the client, so TCP pauses the upload until the
    /// job's VM is ready to take it. A first job in a new workspace uploads
    /// the repository's whole history, often more than the spool, and must
    /// wait for its VM rather than be refused.
    fn has_room(&self) -> bool {
        self.bytes.saturating_add(FRAME_LIMIT as u64 + 4) <= SPOOL_LIMIT
    }
    async fn append(&mut self, frame: &Raw) -> Result<()> {
        let bytes = self.bytes.saturating_add(frame.bytes.len() as u64);
        ensure!(bytes <= SPOOL_LIMIT, "queued upload exceeds reserved spool");
        self.file.write_all(&frame.bytes).await?;
        self.bytes = bytes;
        Ok(())
    }
}
impl Drop for Spool {
    fn drop(&mut self) {
        let _ = remove_spool(&self.path);
    }
}

/// A frame as it travels to the job's runner, into the spool and into the
/// replay: length-prefixed JSON.
#[derive(Clone)]
struct Raw {
    bytes: Vec<u8>,
    value: Value,
    /// Set for a chunk that the client sent as a payload record.
    chunk: Option<UploadChunk>,
}

/// Where an uploaded chunk belongs, and how many file bytes it has. Known from
/// the payload record, so that nobody has to decode the chunk's base64 for it.
#[derive(Clone, Copy)]
struct UploadChunk {
    index: u32,
    offset: u64,
    length: u64,
}

impl Raw {
    /// A frame that a client sent, with its length prefix. A payload record
    /// becomes the JSON frame it stands for, because the job's runner and the
    /// spool know only that one.
    fn from_client(bytes: Vec<u8>) -> Result<Self> {
        let record = motor_protocol::decode_payload_record(&bytes[4..])
            // An I/O error would say that the connection broke. This client is
            // still there and sent a malformed frame.
            .map_err(|error| anyhow::anyhow!("malformed payload record: {error}"))?;
        let Some(frame) = record else {
            let value = serde_json::from_slice(&bytes[4..])?;
            return Ok(Self {
                bytes,
                value,
                chunk: None,
            });
        };
        let motor_protocol::Frame::BundleChunk {
            index,
            offset,
            data,
        } = &frame
        else {
            anyhow::bail!("a client uploads only bundle chunks as payload records");
        };
        let chunk = UploadChunk {
            index: *index,
            offset: *offset,
            length: data.0.len() as u64,
        };
        let value = serde_json::to_value(&frame)?;
        let body = serde_json::to_vec(&value)?;
        // The record can be within the limit and its JSON over it. The runner
        // would refuse such a frame, and the spool has no room set aside for it.
        ensure!(body.len() <= FRAME_LIMIT, "bundle chunk too large");
        Ok(Self {
            bytes: [(body.len() as u32).to_be_bytes().as_slice(), &body].concat(),
            value,
            chunk: Some(chunk),
        })
    }
}

#[derive(Debug)]
enum SessionRefusal {
    CapabilitiesChanged,
    QueueWaitTooLong,
    TransferInterrupted,
    SpoolExceeded,
}
impl SessionRefusal {
    fn reason(&self) -> &'static str {
        match self {
            Self::CapabilitiesChanged | Self::QueueWaitTooLong => "request_rejected",
            Self::TransferInterrupted | Self::SpoolExceeded => "transfer_interrupted",
        }
    }
}
impl std::fmt::Display for SessionRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::CapabilitiesChanged => "assigned image capabilities changed",
            Self::QueueWaitTooLong => {
                "the queue-wait limit (queue_wait_limit_s) is longer than 24 hours"
            }
            Self::TransferInterrupted => "queued upload interrupted",
            Self::SpoolExceeded => "queued upload exceeds reserved spool",
        })
    }
}
impl std::error::Error for SessionRefusal {}

fn client_io(error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<std::io::Error>().is_some() {
        error.context(SessionRefusal::TransferInterrupted)
    } else {
        error
    }
}

/// Reads one client connection.
#[derive(Default)]
struct Reader {
    buffered: Vec<u8>,
    /// This client's Hello said that it reads payload records. False until its
    /// Hello was read, and never taken over from another connection of the job:
    /// a client that doesn't know the record would drop the connection.
    payload_records: bool,
}

#[derive(Debug)]
struct CleanClientEof;
impl std::fmt::Display for CleanClientEof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("client cleanly closed input at a frame boundary")
    }
}
impl std::error::Error for CleanClientEof {}

impl Reader {
    fn note_hello(&mut self, hello: &Value) {
        self.payload_records = hello["payload_records"] == true;
    }

    // `read` is cancellation-safe; already consumed bytes stay here when a
    // heartbeat or the boot future wins a select while a frame is fragmented.
    async fn next<S: AsyncRead + Unpin>(&mut self, stream: &mut S) -> Result<Raw> {
        loop {
            if self.buffered.len() >= 4 {
                let len = u32::from_be_bytes(self.buffered[..4].try_into().unwrap()) as usize;
                ensure!(len > 0 && len <= FRAME_LIMIT, "invalid frame length");
                if self.buffered.len() >= len + 4 {
                    let bytes: Vec<_> = self.buffered.drain(..len + 4).collect();
                    return Raw::from_client(bytes);
                }
            }
            let mut buffer = [0; 8192];
            let n = stream.read(&mut buffer).await?;
            if n == 0 {
                let error = std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "client closed before delivery",
                );
                if self.buffered.is_empty() {
                    return Err(anyhow::Error::new(error).context(CleanClientEof));
                }
                return Err(error.into());
            }
            self.buffered.extend_from_slice(&buffer[..n]);
        }
    }
}
async fn raw<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Raw> {
    let mut header = [0; 4];
    stream.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    ensure!(len > 0 && len <= FRAME_LIMIT, "invalid frame length");
    let mut bytes = vec![0; len + 4];
    bytes[..4].copy_from_slice(&header);
    stream.read_exact(&mut bytes[4..]).await?;
    let value = serde_json::from_slice(&bytes[4..])?;
    Ok(Raw {
        bytes,
        value,
        chunk: None,
    })
}

fn refusal(job: &str, reason: &str, detail: &str) -> Value {
    json!({"type":"terminal","job_id":job,"outcome":{"type":"refused_before_start","reason":reason},
        "wall_ms":0,"queue_wait_ms":0,"bundle_bytes":0,"ran":"none","tree_hash":null,
        "workspace_changes":null,"refusal_detail":detail})
}

fn is_internal_failure_refusal(frame: &Value) -> bool {
    frame["type"] == "terminal"
        && frame["ran"] == "none"
        && frame["outcome"]["reason"] == "internal_failure"
}

struct QueueClock {
    at: tokio::time::Instant,
    elapsed_ms: u64,
}

fn queue_status(runtime: &Runtime, claims: &Claims) -> Option<motor_protocol::QueueStatus> {
    let host = runtime.host.lock().expect("host lock");
    queue_status_from(&host, claims)
}

fn queue_status_from(host: &Host, claims: &Claims) -> Option<motor_protocol::QueueStatus> {
    let execution = host.snapshot.per_job.executions.get(&claims.jti)?;
    let disk = host.snapshot.per_job.disks.get(&execution.disk_id)?;
    if execution.ended
        || execution.claims.sub != claims.sub
        || disk.sub != claims.sub
        || execution.claims.workspace_key_hash != claims.workspace_key_hash
        || Some(&disk.workspace_key_hash) != claims.workspace_key_hash.as_ref()
    {
        return None;
    }
    let (waiting_on, holder) = if execution.boot_started {
        ("workspace setup", None)
    } else if !host.job_boot_disk_ready(&claims.jti) {
        (
            "checkout disk",
            disk.attached_job
                .as_ref()
                .or_else(|| disk.queue.first().filter(|id| **id != claims.jti)),
        )
    } else if host.job_free_mem_mib_except(unix_ms(), Some(&claims.jti))
        < execution.memory_debit_mib
    {
        ("memory", None)
    } else {
        ("workspace setup", None)
    };
    let blocker = holder
        .and_then(|id| host.snapshot.per_job.executions.get(id))
        .filter(|holder| {
            // Placement hints cannot select a disk. Name a holder only from the
            // authenticated account's recorded workspace disk, never a foreign job.
            holder.disk_id == execution.disk_id
                && holder.claims.sub == claims.sub
                && holder.claims.workspace_key_hash == claims.workspace_key_hash
        })
        .and_then(|holder| {
            Some(motor_protocol::QueueBlocker {
                job_id: holder.claims.jti.parse().ok()?,
                started_ms: None,
                timeout_s: Some(holder.claims.max_s),
            })
        });
    Some(motor_protocol::QueueStatus {
        state: "queued".into(),
        waiting_on: Some(waiting_on.into()),
        blocker,
        jobs_ahead: None,
    })
}
impl QueueClock {
    fn new() -> Self {
        Self {
            at: tokio::time::Instant::now(),
            elapsed_ms: 0,
        }
    }
    fn observe(&mut self, capacity_wait: bool) -> u64 {
        let now = tokio::time::Instant::now();
        if capacity_wait {
            self.elapsed_ms = self
                .elapsed_ms
                .saturating_add(now.duration_since(self.at).as_millis() as u64);
        }
        self.at = now;
        self.elapsed_ms
    }
}

async fn failed<S: AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    client: &mut S,
) -> Result<()> {
    let job = claims.jti.clone();
    let r = runtime.clone();
    let stopped = tokio::task::spawn_blocking(move || r.stop_job(&job, true, true)).await?;
    if let Err(error) = stopped {
        let recorded = runtime
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions[&claims.jti]
            .evidence
            .as_ref()
            .is_some_and(|e| e.winner.is_some());
        if !recorded {
            return Err(error);
        }
        tracing::warn!(jti = claims.jti, cause = %error_cause(&error), "job_stop_retry_pending");
    }
    // A channel failure after delivery is not proof the command did not run.
    // Wait for the helper receipt (or the first-gone evidence deadline).
    loop {
        let pending = {
            let host = runtime.host.lock().expect("host lock");
            host.snapshot.leases[&claims.jti].delivered
                && host.snapshot.per_job.executions[&claims.jti]
                    .evidence
                    .as_ref()
                    .is_none_or(|e| e.winner.is_none())
        };
        if !pending {
            break;
        }
        let r = runtime.clone();
        tokio::task::spawn_blocking(move || r.tick_jobs(unix_ms())).await??;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let frames = runtime
        .host
        .lock()
        .expect("host lock")
        .host_settled_frames(&claims.jti, 0)
        .filter(|frames| {
            // Keep the live pre-delivery error reply as lease_refused; the
            // replay terminal still records the durable refusal for reattach.
            !frames.iter().any(is_internal_failure_refusal)
        });
    if let Some(frames) = frames {
        for frame in frames {
            write_frame(client, &frame).await?;
        }
    } else {
        write_frame(
            client,
            &json!({"type":"lease_refused","reason":"internal_failure"}),
        )
        .await?;
    }
    Ok(())
}

pub(crate) fn host_available_mib(meminfo: &str) -> Result<u64> {
    let mut samples = meminfo
        .lines()
        .filter_map(|line| line.strip_prefix("MemAvailable:"));
    let value = samples.next().context("host MemAvailable missing")?;
    ensure!(samples.next().is_none(), "duplicate host MemAvailable");
    let mut fields = value.split_whitespace();
    let kib: u64 = fields
        .next()
        .context("host MemAvailable value missing")?
        .parse()?;
    ensure!(
        fields.next() == Some("kB") && fields.next().is_none(),
        "invalid host MemAvailable units"
    );
    Ok(kib / 1024)
}

#[cfg(test)]
pub(crate) fn job_vm_headroom_mib(slice: &std::path::Path) -> Result<u64> {
    Ok(job_vm_memory(slice)?.headroom_mib)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn job_vm_memory(slice: &std::path::Path) -> Result<crate::helper::JobVmMemory> {
    let read = |name| {
        let path = slice.join(name);
        std::fs::read_to_string(&path).with_context(|| {
            format!(
                "cannot read job-VM slice file {}; run `sudo systemctl restart motor-vm-helper.service` to prepare {} with its configured memory ceiling",
                path.display(),
                slice.display()
            )
        })
    };
    let limit: u64 = read("memory.max")?
        .trim()
        .parse()
        .context("job-VM memory.max must be finite bytes")?;
    let stat = read("memory.stat")?;
    let mut file = None;
    for line in stat.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("file") {
            ensure!(file.is_none(), "duplicate job-VM file memory");
            file = Some(
                fields
                    .next()
                    .context("job-VM file memory missing")?
                    .parse::<u64>()?,
            );
            ensure!(fields.next().is_none(), "invalid job-VM file memory");
        }
    }
    let file = file.context("job-VM file memory missing")?;
    let current: u64 = read("memory.current")?
        .trim()
        .parse()
        .context("invalid job-VM memory.current")?;
    // Like MemAvailable, treat file pages as reclaimable, but not anonymous,
    // kernel or other charged memory. Saturation bounds cross-file sample drift.
    Ok(crate::helper::JobVmMemory {
        headroom_mib: limit.saturating_sub(current.saturating_sub(file)) / (1024 * 1024),
        file_mib: Some(file.min(current) / (1024 * 1024)),
    })
}

/// Copies a warm disk of this repository into the job's workspace, unless the
/// workspace was used or already holds a copy. `step` names the caller in the
/// log: "have" or "boot".
fn fork_workspace(runtime: &Runtime, execution: &Execution, root: &str, step: &'static str) {
    let job = &execution.claims.jti;
    let fork_plan = {
        // One lock for the check and the plan, so that two jobs queued for the
        // same workspace cannot both start a copy into it.
        let mut host = runtime.host.lock().expect("host lock");
        if !host.job_workspace_awaits_copy(job) {
            return;
        }
        host.job_fork_plan(job, root)
    };
    match fork_plan {
        Ok(Some(plan)) => {
            let started = std::time::Instant::now();
            let cloned = runtime.control.fork_workspace(&plan.request);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            match cloned {
                Ok(reply) => {
                    let committed = runtime.host.lock().expect("host lock").job_forked(
                        job,
                        &plan,
                        &reply.donor_id,
                    );
                    let selected_position = plan
                        .request
                        .donor_ids
                        .iter()
                        .position(|id| id == &reply.donor_id);
                    // The copy is done even when `job_forked` fails to record
                    // which donor's cached commits the new disk inherited: the
                    // helper's durable forked flag still makes the runner remove
                    // the donor's job history on first boot.
                    tracing::info!(jti = %job, step,
                        donor_id = selected_position.map(|i| plan.request.donor_ids[i].as_str()),
                        candidate_count = plan.request.donor_ids.len(), ?selected_position,
                        size_rule = "size rule applied by the helper",
                        clone_elapsed_ms = elapsed_ms, committed = committed.is_ok(),
                        forked = true,
                        cause = ?committed.as_ref().err().map(error_cause), "workspace_forked");
                }
                Err(error) => {
                    runtime
                        .host
                        .lock()
                        .expect("host lock")
                        .release_job_fork(&plan);
                    tracing::info!(jti = %job, step, donor_ids = ?plan.request.donor_ids,
                        candidate_count = plan.request.donor_ids.len(),
                        size_rule = "size rule applied by the helper", clone_elapsed_ms = elapsed_ms,
                         committed = false, cause = %error_cause(&error), "workspace_fork_failed; using empty workspace");
                }
            }
        }
        // No used checkout disk of this repository is available to copy. Boot
        // looks once more; if there is still none, the job starts on an empty
        // disk and builds everything.
        Ok(None) => {
            tracing::info!(jti = %job, step, "workspace_fork_unavailable; using empty workspace")
        }
        Err(error) => {
            tracing::info!(jti = %job, step, cause = %error_cause(&error), "workspace_fork_plan_failed; using empty workspace");
        }
    }
}

/// Makes a new workspace's copy of a warm disk before the host answers what
/// that workspace holds. When another job queued for the same workspace is
/// already copying, this waits for that copy instead, until `answer_by`.
async fn copy_before_have(
    runtime: Arc<Runtime>,
    execution: Execution,
    root: String,
    answer_by: tokio::time::Instant,
) {
    let job = execution.claims.jti.clone();
    loop {
        while try_host(&runtime).is_none_or(|host| host.job_workspace_copy_running(&job)) {
            if tokio::time::Instant::now() >= answer_by {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let r = runtime.clone();
        let e = execution.clone();
        let repository = root.clone();
        let copied = tokio::task::spawn_blocking(move || -> Result<bool> {
            let job = &e.claims.jti;
            let launch = r.launch_phase(job, false)?;
            fork_workspace(&r, &e, &repository, "have");
            // True when another job's copy began first and is still running.
            let overtaken = r
                .host
                .lock()
                .expect("host lock")
                .job_workspace_copy_running(job);
            r.end_launch_phase(job, &launch, false)?;
            Ok(overtaken)
        })
        .await;
        match copied {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return,
            Ok(Err(error)) => {
                tracing::info!(jti = %job, cause = %error_cause(&error), "workspace_fork_before_have_stopped");
                return;
            }
            Err(error) => {
                tracing::error!(jti = %job, cause = %error_cause(&error.into()), "workspace_fork_before_have_panicked");
                return;
            }
        }
    }
}

/// A caller's `have` frame, kept until the workspace's copy is made.
struct HaveQuestion {
    repositories: Vec<motor_protocol::RepositoryCandidates>,
    dependencies: Vec<String>,
}

/// Answers from the workspace's record, which lists a donor's commits only once
/// its copy is recorded. Before that the answer is empty and promises nothing.
async fn answer_have<S: AsyncWrite + Unpin>(
    runtime: &Runtime,
    job: &str,
    client: &mut S,
    questions: &mut Vec<HaveQuestion>,
) -> Result<()> {
    for question in std::mem::take(questions) {
        let reply = runtime.host.lock().expect("host lock").job_have(
            job,
            question.repositories,
            question.dependencies,
        );
        write_frame(client, &serde_json::to_value(reply)?)
            .await
            .map_err(client_io)?;
    }
    Ok(())
}

async fn boot(
    runtime: &Arc<Runtime>,
    execution: &Execution,
    assignment: &Assignment,
    id: u64,
    hello: &Raw,
    repository_root: Option<String>,
) -> Result<tokio::net::UnixStream> {
    let e = execution.clone();
    let r = runtime.clone();
    tokio::task::spawn_blocking(move || {
        let launch = r.launch_phase(&e.claims.jti, false)?;
        let result = (|| -> Result<()> {
            let cap = r.host.lock().expect("host lock").snapshot.per_job.disks[&e.disk_id]
                .storage
                .as_ref()
                .context("workspace cap missing")?
                .cap_bytes;
            if let Some(root) = repository_root {
                // Usually the first `have` already made the copy. This covers a
                // copy that failed then, and a caller that never asked.
                fork_workspace(&r, &e, &root, "boot");
            }
            let selector = (e.claims.cache_write == Some(true) && !r.remote_cache_write_blocked())
                .then_some(e.claims.jti.as_str());
            if let Err(error) =
                r.control
                    .ensure_workspace_for_job(&e.claims.sub, &e.disk_id, cap, selector)
            {
                r.host
                    .lock()
                    .expect("host lock")
                    .quarantine_workspace(&e.claims.jti)?;
                return Err(error);
            }
            Ok(())
        })();
        r.end_launch_phase(&e.claims.jti, &launch, false)?;
        result
    })
    .await??;
    let mut start = motor_vm_helper::job::Start {
        cache_write_blocked: false,
        kind: motor_vm_helper::job::VmKind::Job,
        job_id: execution.claims.jti.clone(),
        account: execution.claims.sub.clone(),
        workspace_disk_id: execution.disk_id.clone(),
        image_generation_id: assignment.image_generation_id.clone(),
        vcpus: execution.claims.vcpus,
        memory_mib: execution.guest_ram_mib,
        burst_mib: execution.claims.mem_burst_mib,
    };
    let control = runtime.control.clone();
    let r = runtime.clone();
    let reply = tokio::task::spawn_blocking(move || {
        let launch = r.launch_phase(&start.job_id, true)?;
        let _operation = r
            .write_block_operation
            .lock()
            .expect("write block operation");
        start.cache_write_blocked = r.remote_cache_write_blocked();
        let result = control.start_job(&start);
        if launch.cancelled.load(Ordering::SeqCst) {
            tracing::warn!(jti = start.job_id, "cancelled_job_start_completed_late");
        }
        r.end_launch_phase(&start.job_id, &launch, true)?;
        result
    })
    .await??;
    let tap = reply["tap_index"]
        .as_u64()
        .filter(|n| (1..=254).contains(n))
        .ok_or_else(|| anyhow::anyhow!("missing job network allocation"))?;
    let mut request = crate::jobs::guest_attach_request(
        &assignment.guest_init,
        &runtime.job_resolvers,
        &execution.claims.jti,
        tap,
    )?;
    let e = execution.clone();
    let r = runtime.clone();
    let generation = assignment.image_generation_id.clone();
    let initialized = tokio::task::spawn_blocking(move || -> Result<_> {
        let wait = {
            let host = r.host.lock().expect("host lock");
            ensure!(
                host.snapshot.leases[&e.claims.jti].state != LeaseState::Ended,
                "job cancelled during launch"
            );
            if host.snapshot.per_job.disks[&e.disk_id].forked {
                request["forked"] = serde_json::json!(true);
            }
            Runtime::boot_remaining(&host, &e, unix_ms())
        };
        let initialized = r
            .control
            .job_admin_after_start(&e.claims.jti, &request, wait)?;
        if initialized["ok"] != true && initialized["error"] == "job_vm_dax_required" {
            r.host.lock().expect("host lock").set_dax_failed(true)?;
            tracing::error!(
                jti = %e.claims.jti,
                reason = "job_vm_dax_required",
                image_generation = %generation,
                "job_boot_dax_failure"
            );
        }
        Ok(initialized)
    })
    .await??;
    ensure!(
        initialized["ok"] == true,
        "job runner initialization refused"
    );
    runtime.start_job_events(execution.claims.jti.clone());
    let control = runtime.control.clone();
    let job = execution.claims.jti.clone();
    let r = runtime.clone();
    #[cfg(test)]
    let relay_result_gate = runtime.job_launches.lock().unwrap()[&job]
        .relay_result_gate
        .lock()
        .unwrap()
        .clone();
    #[cfg(test)]
    let notify_relay_result = relay_result_gate.clone();
    let stream = tokio::task::spawn_blocking(move || {
        let result = r
            .sync_remote_cache_write_block(&job, true)
            .and_then(|()| control.job_relay(&job, 52));
        #[cfg(test)]
        if let Some(gate) = notify_relay_result {
            gate.entered.notify_one();
        }
        result
    })
    .await?;
    #[cfg(test)]
    if let Some(gate) = relay_result_gate {
        gate.release.notified().await;
    }
    let stream = stream?;
    stream.set_nonblocking(true)?;
    let mut stream = tokio::net::UnixStream::from_std(stream)?;
    let mut lease = verified_lease(&execution.claims, true);
    lease["mirror_reports"] = json!(true);
    write_frame(&mut stream, &lease).await?;
    match guest_hello(&hello.value) {
        Some(changed) => write_frame(&mut stream, &changed).await?,
        None => stream.write_all(&hello.bytes).await?,
    }
    let actual = loop {
        let actual = read_frame(&mut stream).await?;
        if actual["type"] != "heartbeat" {
            break actual;
        }
    };
    ensure!(
        crate::jobs::hello_covers(&actual, &promised_hello(assignment, &hello.value)),
        SessionRefusal::CapabilitiesChanged
    );
    let r = runtime.clone();
    let job = execution.claims.jti.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut host = r.host.lock().expect("host lock");
        host.job_runner_hello(&job)?;
        ensure!(
            host.connection_live(id),
            "connection closed before delivery"
        );
        Ok(())
    })
    .await??;
    Ok(stream)
}

#[derive(Debug)]
pub(super) enum ConnectionEnd {
    SentFinalFrames,
    Disconnected,
    ReplayWriteTimedOut,
}

pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send>(
    runtime: Arc<Runtime>,
    claims: &Claims,
    id: u64,
    client: &mut S,
) -> Result<ConnectionEnd> {
    let acknowledged = write_frame(client, &json!({"type":"lease_ok"})).await;
    if claims.purpose == Purpose::Attach {
        // The claim already matched this job and its workspace. Attach can
        // wait for replay even while boot or settlement is still in flight.
        acknowledged?;
        return live(&runtime, claims, client).await;
    }
    let execution = runtime
        .host
        .lock()
        .expect("host lock")
        .snapshot
        .per_job
        .executions[&claims.jti]
        .clone();
    if execution.boot_started && !execution.ended {
        acknowledged?;
        let delivered =
            runtime.host.lock().expect("host lock").snapshot.leases[&claims.jti].delivered;
        let cancelled = runtime.host.lock().expect("host lock").snapshot.leases[&claims.jti].state
            == LeaseState::Ended;
        if cancelled || !execution.runner_hello || !delivered {
            write_frame(client, &json!({"type":"lease_refused","reason":"auth"})).await?;
            return Ok(ConnectionEnd::SentFinalFrames);
        }
        // A reconnect owns no launch authority. Use the existing VM by job id;
        // failure to attach must not stop a job another caller may be observing.
        return live(&runtime, claims, client).await;
    }
    let result = match acknowledged {
        Ok(()) => session(&runtime, claims, id, client).await,
        Err(error) => Err(client_io(error)),
    };
    if let Err(error) = result {
        if runtime.host.lock().expect("host lock").snapshot.leases[&claims.jti].delivered {
            tracing::debug!(jti = claims.jti, cause = %error_cause(&error), "job_caller_detached");
            return Ok(ConnectionEnd::Disconnected);
        }
        tracing::warn!(jti = claims.jti, cause = %error_cause(&error), "job_boot_or_delivery_failed");
        if let Some(refused) = error.downcast_ref::<SessionRefusal>() {
            let reason = refused.reason();
            let frame = refusal(&claims.jti, reason, &format!("{error:#}"));
            {
                let mut host = runtime.host.lock().expect("host lock");
                // The independent spool replay may deliver Run while the caller
                // disconnects. Refusal and delivery must race under the same lock.
                if host.snapshot.leases[&claims.jti].delivered {
                    return Ok(ConnectionEnd::Disconnected);
                }
                host.job_refused(&claims.jti, frame.clone(), unix_ms())?;
            }
            let r = runtime.clone();
            let job = claims.jti.clone();
            tokio::task::spawn_blocking(move || r.stop_job(&job, true, false)).await??;
            if reason == "transfer_interrupted" {
                if error.downcast_ref::<CleanClientEof>().is_some() {
                    return serve_stream(&runtime, claims, client, false, Reader::default(), true)
                        .await;
                }
                // The upload transport is broken. Deliver its durable result
                // only on a later attach, which records delivery before writing.
                return Err(error);
            }
            write_frame(client, &frame).await?;
        } else {
            failed(&runtime, claims, client).await?;
        }
        Ok(ConnectionEnd::SentFinalFrames)
    } else {
        result
    }
}

async fn live<S: AsyncRead + AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    client: &mut S,
) -> Result<ConnectionEnd> {
    serve_stream(runtime, claims, client, true, Reader::default(), false).await
}

async fn serve_stream<S: AsyncRead + AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    client: &mut S,
    hello: bool,
    reader: Reader,
    attached: bool,
) -> Result<ConnectionEnd> {
    let mut progress = stream::ReplayProgress {
        attached,
        ..Default::default()
    };
    let result = stream::serve_with_progress(
        runtime,
        claims,
        client,
        hello,
        reader,
        attached,
        &mut progress,
    )
    .await;
    let reason = match &result {
        Ok(ConnectionEnd::SentFinalFrames) => "SentFinalFrames",
        Ok(ConnectionEnd::Disconnected) => "Disconnected",
        Ok(ConnectionEnd::ReplayWriteTimedOut) => "ReplayWriteTimedOut",
        Err(_) => "Error",
    };
    let (frame_bytes, accepted_bytes) = progress
        .timeout_bytes
        .map_or((None, None), |(size, accepted)| {
            (Some(size), Some(accepted))
        });
    // The I/O error kind (reset, broken pipe, timeout) tells a dropped link from
    // a host-side failure without logging paths or job output.
    let error_kind = result.as_ref().err().and_then(|error| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
            .map(std::io::Error::kind)
    });
    if matches!(result, Ok(ConnectionEnd::ReplayWriteTimedOut) | Err(_)) {
        tracing::warn!(jti = claims.jti, reason, error_kind = ?error_kind, attached = progress.attached, replay_cursor = progress.position, last_delivered_seq = ?progress.last_delivered_seq, frame_bytes = ?frame_bytes, accepted_bytes = ?accepted_bytes, "job_stream_ended");
    } else {
        tracing::info!(jti = claims.jti, reason, attached = progress.attached, replay_cursor = progress.position, last_delivered_seq = ?progress.last_delivered_seq, "job_stream_ended");
    }
    result
}

async fn session<S: AsyncRead + AsyncWrite + Unpin + Send>(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    id: u64,
    client: &mut S,
) -> Result<ConnectionEnd> {
    let execution = runtime
        .host
        .lock()
        .expect("host lock")
        .snapshot
        .per_job
        .executions[&claims.jti]
        .clone();
    ensure!(
        !execution.boot_started && !execution.ended,
        "execution already launched"
    );
    let assignment = runtime.job_resources.acquire(&execution)?;
    let mut spool = Spool::create(&assignment.spool)?;
    let expires = tokio::time::Instant::now()
        + Duration::from_millis(claims.exp.saturating_mul(1000).saturating_sub(unix_ms()));
    let mut reader = Reader::default();
    let hello = tokio::time::timeout_at(expires, reader.next(client))
        .await?
        .map_err(client_io)?;
    ensure!(hello.value["type"] == "hello", "expected hello");
    reader.note_hello(&hello.value);
    spool.append(&hello).await?;
    let mut answer = promised_hello(&assignment, &hello.value);
    // The host offers this itself, whatever the job's image can do: it turns the
    // records into JSON frames before they reach the job.
    answer["payload_records"] = json!(true);
    write_frame(client, &answer).await.map_err(client_io)?;
    let launch = Arc::new(Launch::default());
    launch.pending.store(true, Ordering::SeqCst);
    let preparation_limit = {
        let host = runtime.host.lock().expect("host lock");
        ensure!(
            host.snapshot.leases[&claims.jti].state != LeaseState::Ended,
            "job cancelled before preparation"
        );
        runtime
            .job_launches
            .lock()
            .expect("job launches")
            .insert(claims.jti.clone(), launch.clone());
        motor_vm_helper::images::account_prepare_timeout(
            host.snapshot
                .per_job
                .images
                .get(&assignment.image_generation_id)
                .map_or(0, |g| g.manifest.toolchain.bytes),
        )
    };
    let launch_session = LaunchSession(launch);
    let phase = runtime.launch_phase(&claims.jti, false)?;
    let r = runtime.clone();
    let e = execution.clone();
    let preparation = tokio::task::spawn_blocking(move || {
        let result = r.job_resources.prepare(&e);
        r.end_launch_phase(&e.claims.jti, &phase, false)?;
        result
    });
    let mut preparing = Some(Box::pin(async move {
        tokio::time::timeout(preparation_limit, preparation)
            .await
            .map_err(|_| anyhow::anyhow!("account image preparation deadline exceeded"))??
    }));
    let mut have_replies = 0usize;
    let mut withdraw_replies = 0usize;
    type Copying = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
    let mut copying: Option<Copying> = None;
    let mut questions = Vec::new();
    let mut answer_by = expires;
    let mut accepted = false;
    let mut queue_clock = QueueClock::new();
    let mut queue_limit_ms = None;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
    let status_started = tokio::time::Instant::now();
    let mut queue_updates = motor_protocol::QueueStatusUpdates::default();
    let mut last_queue_status = None;
    type Starting = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<tokio::net::UnixStream>>> + Send>,
    >;
    let mut starting: Option<Starting> = None;
    let mut check_boot = true;
    let mut ready = None;
    let new_workspace = runtime
        .host
        .lock()
        .expect("host lock")
        .job_workspace_is_new(&claims.jti);
    let mut repository_root = None;
    loop {
        // The host can end a queued execution before its VM boots, for
        // example when a job waiting for memory reaches its pre-start
        // deadline. Its no-start terminal is then in replay; hand the caller
        // to the replay reader so it gets that terminal instead of queue
        // heartbeats forever. This is checked after every wake-up, not only
        // on the heartbeat, and whether or not a Run was accepted: a caller
        // still uploading its request gets the same terminal, rather than
        // queue heartbeats with no end.
        // Host transactions can hold the mutex across journal I/O. A late
        // state sample can delay launch, but must not delay caller heartbeats.
        let can_boot = check_boot
            && preparing.is_none()
            && copying.is_none()
            && starting.is_none()
            && ready.is_none()
            && (!new_workspace || repository_root.is_some());
        let state = try_host(runtime).map(|host| {
            let ended = host.snapshot.per_job.executions[&claims.jti].ended
                || (can_boot && host.snapshot.leases[&claims.jti].state == LeaseState::Ended);
            (ended, can_boot && host.job_boot_disk_ready(&claims.jti))
        });
        if state.is_some_and(|(ended, _)| ended) {
            drop(spool);
            return serve_stream(runtime, claims, client, false, reader, true).await;
        }
        // Drain buffered frames into the spool only while it has room. Once
        // full, hand them to the live reader or neither side can make progress.
        if accepted
            && state.is_some()
            && ready.is_some()
            && (!buffered_frame_ready(&reader.buffered) || !spool.has_room())
        {
            return replay(
                runtime,
                claims,
                id,
                client,
                ready.take().unwrap(),
                Replay {
                    spool,
                    reader,
                    have_replies,
                    withdraw_replies,
                    hello_len: hello.bytes.len() as u64,
                },
            )
            .await;
        }
        if state.is_some_and(|(_, boot)| boot) {
            check_boot = false;
            let r = runtime.clone();
            let job = claims.jti.clone();
            let a = assignment.clone();
            let h = hello.clone();
            let launch = launch_session.0.clone();
            let root = if new_workspace {
                repository_root.clone()
            } else {
                None
            };
            starting = Some(Box::pin(async move {
                let worker = r.clone();
                let approved = tokio::task::spawn_blocking(move || {
                    worker.authorize_job_boot(&job, &launch, unix_ms)
                })
                .await??;
                let Some((execution, deadline)) = approved else {
                    return Ok(None);
                };
                let stream =
                    tokio::time::timeout_at(deadline, boot(&r, &execution, &a, id, &h, root))
                        .await
                        .map_err(|_| anyhow::anyhow!("job boot deadline exceeded"))??;
                Ok(Some(stream))
            }));
        }
        tokio::select! {
            result = async { preparing.as_mut().expect("preparation in progress").as_mut().await }, if preparing.is_some() => {
                result?;
                preparing = None;
                check_boot = true;
            },
            stream = async { starting.as_mut().expect("boot in progress").as_mut().await }, if starting.is_some() => {
                ready = stream?;
                starting = None;
                if ready.is_some() {
                    launch_session.0.pending.store(false, Ordering::SeqCst);
                }
            },
            _ = async { copying.as_mut().expect("copy in progress").as_mut().await }, if copying.is_some() => {
                copying = None;
                check_boot = true;
                answer_have(runtime, &claims.jti, client, &mut questions).await?;
            },
            // The copy goes on. Boot waits for it and uses it.
            _ = tokio::time::sleep_until(answer_by), if !questions.is_empty() => {
                tracing::info!(jti = claims.jti, "workspace_fork_slower_than_have; answering without it");
                answer_have(runtime, &claims.jti, client, &mut questions).await?;
            },
            _ = tokio::time::sleep_until(expires), if !accepted => anyhow::bail!("queued lease expired"),
            frame = reader.next(client), if spool.has_room() => {
                let frame = frame.map_err(client_io)?;
                if spool.append(&frame).await.is_err() {
                    anyhow::bail!(SessionRefusal::SpoolExceeded);
                }
                if cancel(runtime, claims, client, &frame.value, queue_clock.observe(false), queue_limit_ms).await? { return Ok(ConnectionEnd::SentFinalFrames); }
                if frame.value["type"] == "withdraw" { withdraw_replies += 1; }
                match frame.value["type"].as_str() {
                    Some("have") if !accepted => {
                        let motor_protocol::Frame::Have { repositories, git_dependencies } = serde_json::from_value(frame.value)? else { unreachable!() };
                        have_replies += 1;
                        // ck-motor lists the workspace's own repository first.
                        // Only the connection's first question starts a copy.
                        let root = repositories.first().map(|r| r.repository.clone()).filter(|_| have_replies == 1);
                        questions.push(HaveQuestion { repositories, dependencies: git_dependencies });
                        if let Some(root) = root {
                            let wait = {
                                let host = runtime.host.lock().expect("host lock");
                                host.job_workspace_awaits_copy(&claims.jti) || host.job_workspace_copy_running(&claims.jti)
                            };
                            if wait {
                                answer_by = tokio::time::Instant::now() + HAVE_COPY_WAIT;
                                copying = Some(Box::pin(copy_before_have(runtime.clone(), execution.clone(), root, answer_by)));
                            }
                        }
                        if copying.is_none() {
                            answer_have(runtime, &claims.jti, client, &mut questions).await?;
                        }
                    },
                    Some("run") if !accepted => {
                        let motor_protocol::Frame::Run(run) = serde_json::from_value(frame.value)? else { unreachable!() };
                        ensure!(run.job_id.to_string() == claims.jti
                            && run.weight_hint == Some(claims.vcpus)
                            && run.network.as_ref().is_some_and(|n| n == &motor_protocol::Network::Outbound) == claims.net
                            && run.platform.as_ref().is_none_or(|p| p == &motor_protocol::Platform::Linux)
                            && run.timeout.is_some_and(|s| s <= claims.max_s), "queued Run does not match lease");
                        ensure!(run.queue_wait_limit_s <= MAX_QUEUE_WAIT_S, SessionRefusal::QueueWaitTooLong);
                        // A caller that no longer waits still gets its replies in order.
                        answer_have(runtime, &claims.jti, client, &mut questions).await?;
                        queue_clock = QueueClock::new();
                        // Only this authenticated job's Run selects its repository cache;
                        // the account remains the verified lease's subject.
                        repository_root = Some(run.repository_root.clone());
                        queue_limit_ms = Some(launch_session.0.record_prestart_limit(&run));
                        let position = {
                            let host = runtime.host.lock().expect("host lock");
                            host.snapshot.per_job.disks[&execution.disk_id].queue.iter().position(|j| j == &claims.jti).unwrap_or(0)
                        };
                        let mut reply = motor_protocol::Accepted::new(run.job_id, position as u32).with_platform(motor_protocol::Platform::Linux);
                        if let Some(network) = run.network { reply = reply.with_network(network); }
                        write_frame(client, &serde_json::to_value(motor_protocol::Frame::Accepted(reply))?).await.map_err(client_io)?;
                        accepted = true;
                        check_boot = true;
                    },
                    Some("bundle_chunk") if accepted => {},
                    Some("heartbeat") => {},
                    Some("withdraw") => {},
                    _ => anyhow::bail!("unexpected queued frame"),
                }
            },
            _ = heartbeat.tick() => {
                check_boot = true;
                // A late status sample must not start the paused caller clock
                // or replace the last known blocker with an invented one.
                let wait = accepted.then_some(queue_clock.elapsed_ms);
                if accepted {
                    if let Some(host) = try_host(runtime) {
                        last_queue_status = queue_status_from(&host, claims);
                    }
                }
                let mut frame = json!({"type":"heartbeat","queue_wait_ms":wait});
                if let Some(status) = queue_updates.update(last_queue_status.clone(), u64::try_from(status_started.elapsed().as_millis()).unwrap_or(u64::MAX)) {
                    frame["queue_status"] = serde_json::to_value(status)?;
                }
                write_frame(client, &frame).await.map_err(client_io)?;
            },
        }
    }
}

fn try_host(runtime: &Runtime) -> Option<HostGuard<'_>> {
    match runtime.host.try_lock() {
        Ok(host) => Some(host),
        Err(std::sync::TryLockError::WouldBlock) => None,
        Err(std::sync::TryLockError::Poisoned(_)) => panic!("host lock poisoned"),
    }
}

struct Replay {
    spool: Spool,
    reader: Reader,
    have_replies: usize,
    withdraw_replies: usize,
    hello_len: u64,
}

async fn replay<S: AsyncRead + AsyncWrite + Unpin + Send>(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    id: u64,
    client: &mut S,
    guest: tokio::net::UnixStream,
    prelude: Replay,
) -> Result<ConnectionEnd> {
    let reader = Reader {
        buffered: prelude.reader.buffered.clone(),
        payload_records: prelude.reader.payload_records,
    };
    runtime.launch_job_stream(claims.clone(), guest.into_std()?, Some((id, prelude)))?;
    serve_stream(runtime, claims, client, false, reader, true).await
}

/// The client's Hello for the job's runner, without its offer to read payload
/// records: the connection to the runner is another one, and only JSON frames
/// travel on it. `None` if there is no offer; the runner then gets the client's
/// bytes as they came.
fn guest_hello(client: &Value) -> Option<Value> {
    let mut hello = client.clone();
    hello.as_object_mut()?.remove("payload_records")?;
    Some(hello)
}

fn promised_hello(assignment: &Assignment, client: &Value) -> Value {
    let mut hello = assignment.hello.clone();
    for capability in ["started", "default_branch_tip", "gate_jobs"] {
        hello[capability] = json!(hello[capability] == true && client[capability] == true);
    }
    hello
}

async fn cancel<S: AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    client: &mut S,
    frame: &Value,
    elapsed_ms: u64,
    queue_limit_ms: Option<u64>,
) -> Result<bool> {
    if !matches!(frame["type"].as_str(), Some("withdraw" | "cancel")) {
        return Ok(false);
    }
    ensure!(frame["job_id"] == claims.jti, "wrong queued job");
    if frame["type"] == "withdraw" && !queue_limit_ms.is_some_and(|limit| elapsed_ms >= limit) {
        write_frame(
            client,
            &json!({"type":"withdraw_reply","outcome":"started"}),
        )
        .await
        .map_err(client_io)?;
        return Ok(false);
    }
    let mut terminal = refusal(
        &claims.jti,
        "queue_wait_exceeded",
        "workspace queue withdrawn before start",
    );
    if frame["type"] == "cancel" {
        terminal["outcome"] = json!({"type":"cancelled"});
    }
    if frame["spill"] == true {
        terminal["refusal_detail"] = json!(format!(
            "{}workspace queue withdrawn before start",
            motor_protocol::SPILL_WITHDRAWAL_DETAIL_PREFIX
        ));
    }
    {
        let mut host = runtime.host.lock().expect("host lock");
        let lease = &host.snapshot.leases[&claims.jti];
        // An Attach can race the original connection's Run relay. Only the
        // lock that authorizes delivery can fence it off for a no-start reply.
        if lease.delivered || lease.state == LeaseState::Ended {
            return Ok(false);
        }
        host.job_refused(&claims.jti, terminal.clone(), unix_ms())?;
    }
    let r = runtime.clone();
    let job = claims.jti.clone();
    tokio::task::spawn_blocking(move || r.stop_job(&job, true, false)).await??;
    if frame["type"] == "withdraw" {
        write_frame(
            client,
            &json!({"type":"withdraw_reply","outcome":"withdrawn"}),
        )
        .await?;
    } else {
        write_frame(
            client,
            &json!({"type":"cancel_reply","job_id":claims.jti,"state":"cancelled"}),
        )
        .await?;
    }
    write_frame(client, &terminal).await?;
    let hosted = runtime
        .host
        .lock()
        .expect("host lock")
        .snapshot
        .billing
        .get(&claims.jti)
        .and_then(|b| b.hosted_terminal.clone());
    if let Some(hosted) = hosted {
        write_frame(client, &hosted).await?;
    }
    Ok(true)
}

pub(super) mod balloon;
pub(super) mod recovery;
mod retention;
pub(super) mod stream;
#[cfg(test)]
mod tests;
pub(super) mod unused_disks;
