use super::*;
use std::os::unix::process::ExitStatusExt;
use std::time::Instant;

struct CancellationBackend {
    events: Arc<Mutex<Vec<&'static str>>>,
    collect: Arc<Hold>,
    exited: Arc<AtomicBool>,
}

impl Backend for CancellationBackend {
    fn materialize(&self, _: &Config, _: &Trees, _: &Setup) -> io::Result<Prepared> {
        unreachable!("the test inserts an already-running job")
    }

    fn launch(
        &self,
        _: &Config,
        _: &Trees,
        _: &Setup,
        _: &Prepared,
        _: u32,
    ) -> io::Result<backend::Launch> {
        unreachable!("the test inserts an already-running job")
    }

    fn cancel(&self, _: &Config, _: &Job, hard: bool) -> io::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(if hard { "kill" } else { "cancel" });
        Ok(())
    }

    fn unit_alive(
        &self,
        _: &Config,
        _: Option<platform::ProcessIdentity>,
    ) -> io::Result<Option<bool>> {
        // Host jobs without systemd units also have unknown liveness after exit.
        Ok(self.exited.load(Ordering::SeqCst).then_some(false))
    }

    fn collect_changes(
        &self,
        _config: &Config,
        _: &Trees,
        _: &Job,
    ) -> io::Result<Option<Vec<String>>> {
        self.events.lock().unwrap().push("collect_changes");
        self.collect.hook()("collect_changes");
        Ok(Some(Vec::new()))
    }

    fn reconcile(&self, _: &Config, _: &[Job]) -> io::Result<Vec<Uuid>> {
        Ok(Vec::new())
    }
}

struct CancellationFixture {
    runner: Runner,
    fixture: Fixture,
    id: Uuid,
    events: Arc<Mutex<Vec<&'static str>>>,
    collect: Arc<Hold>,
    retry_at: Instant,
    writes: Arc<AtomicU64>,
    exited: Arc<AtomicBool>,
    /// The job exits by itself during the next save of its record.
    exits_during_save: Arc<AtomicBool>,
}

impl CancellationFixture {
    fn new() -> Self {
        let fixture = Fixture::new();
        let events = Arc::new(Mutex::new(Vec::new()));
        let collect = Hold::new("collect_changes");
        let exited = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicU64::new(0));
        let mut config = fixture.config();
        config.manual_tick = true;
        let recorded_writes = writes.clone();
        let exits_during_save = Arc::new(AtomicBool::new(false));
        let (exits, ended) = (exits_during_save.clone(), exited.clone());
        config.before_job_write = Some(Arc::new(move |_| {
            recorded_writes.fetch_add(1, Ordering::SeqCst);
            if exits.swap(false, Ordering::SeqCst) {
                ended.store(true, Ordering::SeqCst);
            }
            Ok(())
        }));
        let runner = Runner::open_with_backend(
            config,
            Box::new(CancellationBackend {
                events: events.clone(),
                collect: collect.clone(),
                exited: exited.clone(),
            }),
        )
        .unwrap();
        let (request, _) = fixture.run("true");
        let id = request.job_id;
        let mut job = Job::new(id, Some(request), runner.now(), 1, 0);
        job.state = JobState::Running;
        job.started_ms = Some(runner.now());
        job.process = Some(platform::ProcessIdentity {
            pid: 0,
            start: 0,
            unit: None,
        });
        // Only explicit calls using this injected instant can retry the job;
        // the background scheduler cannot consume a retry during the test.
        let retry_at = Instant::now() + Duration::from_secs(3600);
        {
            let mut inner = runner.core.inner.lock().unwrap();
            inner.jobs.insert(id, job);
            inner.kill_retries.insert(id, (0, retry_at));
        }
        Self {
            runner,
            fixture,
            id,
            events,
            collect,
            retry_at,
            writes,
            exited,
            exits_during_save,
        }
    }

    /// Let the job's one-second time limit pass now.
    fn pass_time_limit(&self) {
        let mut inner = self.runner.core.inner.lock().unwrap();
        let request = inner.jobs.get_mut(&self.id).unwrap().request.as_mut();
        request.unwrap().timeout = Some(1);
        drop(inner);
        self.fixture.clock.fetch_add(1000, Ordering::SeqCst);
    }

    fn retry(&self, instant: Instant) {
        self.runner.enforce_kills(instant).unwrap();
    }
}

impl Drop for CancellationFixture {
    fn drop(&mut self) {
        // The fake backend never stops a process. Let cleanup observe its exit
        // even when another runner handle keeps the core alive during teardown.
        self.exited.store(true, Ordering::SeqCst);
        // Explicit retries use an hour-ahead instant; teardown uses real time.
        self.runner
            .core
            .inner
            .lock()
            .unwrap()
            .kill_retries
            .remove(&self.id);
    }
}

#[test]
fn cancellation_fixture_quiesces_with_a_live_runner_handle() {
    let f = CancellationFixture::new();
    f.runner.cancel(f.id).unwrap();
    let runner = f.runner.clone();
    let id = f.id;
    // A scheduler tick can temporarily own the same strong reference while the
    // fixture drops. Keep one here so cleanup cannot skip its quiescence check.
    drop(f);
    assert!(runner.core.inner.lock().unwrap().jobs[&id]
        .terminal
        .is_some());
}

#[test]
fn cancelled_unit_scheduler_and_real_exit_finalize_once_with_real_status() {
    let f = CancellationFixture::new();
    let id = f.id;
    {
        let mut inner = f.runner.core.inner.lock().unwrap();
        let job = inner.jobs.get_mut(&id).unwrap();
        job.kill = Some((Killed::Cancel, f.runner.now()));
        job.durable_output = true;
    }
    let output = f
        .runner
        .core
        .trees
        .state
        .join("sandboxes")
        .join(id.to_string())
        .join("output");
    fs::create_dir_all(&output).unwrap();
    fs::write(output.join("stdout"), b"").unwrap();
    fs::write(output.join("stderr"), b"").unwrap();
    fs::write(output.join("exit"), b"0\n").unwrap();
    f.exited.store(true, Ordering::SeqCst);
    f.collect.arm();
    let release = Release(f.collect.clone());
    // The scheduler observes the exited unit first, then pauses its synthetic
    // finalization while the normal monitor reads the retained actual exit status.
    f.retry(f.retry_at);
    assert!(
        poll(Duration::from_secs(10), || f.collect.held()),
        "scheduler did not reach collect_changes"
    );
    f.runner.follow_unit(id).unwrap();
    f.runner.cancel(id).unwrap();
    f.retry(f.retry_at + Duration::from_secs(10));
    assert!(
        f.runner.core.inner.lock().unwrap().jobs[&id]
            .terminal
            .is_none(),
        "the competing finish must not persist while the owner is held"
    );
    let collections = f
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| **event == "collect_changes")
        .count();
    drop(release);
    assert!(poll(Duration::from_secs(10), || {
        f.runner.core.inner.lock().unwrap().jobs[&id]
            .terminal
            .is_some()
    }));
    let persisted: Job = read_json(&f.runner.record_path(id)).unwrap();
    f.runner.cancel(id).unwrap();
    f.retry(f.retry_at + Duration::from_secs(20));
    assert_eq!(collections, 1, "only the finalization owner may collect");
    assert_eq!(
        persisted.terminal.unwrap().outcome,
        Outcome::Exit { code: 0 }
    );
    assert!(persisted.monitoring_error.is_none());
    assert_eq!(f.writes.load(Ordering::SeqCst), 1, "one terminal write");
    assert_eq!(*f.events.lock().unwrap(), ["collect_changes"]);
    let inner = f.runner.core.inner.lock().unwrap();
    assert!(!inner.finalizing.contains(&id));
    assert!(!inner.kill_retries.contains_key(&id));
    assert!(!inner.exit_statuses.contains_key(&id));
}

#[test]
fn real_exit_owner_ignores_competing_synthetic_finish() {
    let f = CancellationFixture::new();
    let id = f.id;
    f.collect.arm();
    let release = Release(f.collect.clone());
    let runner = f.runner.clone();
    let monitor = std::thread::spawn(move || {
        runner.finish(id, Ok(std::process::ExitStatus::from_raw(7 << 8)))
    });
    assert!(poll(Duration::from_secs(10), || f.collect.held()));
    // A competing synthetic finalizer must not scan or persist another terminal
    // after the real-status monitor has claimed finalization.
    f.runner
        .finish(id, Err(io::Error::other("cancelled unit already exited")))
        .unwrap();
    assert_eq!(*f.events.lock().unwrap(), ["collect_changes"]);
    assert_eq!(f.writes.load(Ordering::SeqCst), 0);
    drop(release);
    monitor.join().unwrap().unwrap();
    let persisted: Job = read_json(&f.runner.record_path(id)).unwrap();
    assert_eq!(
        persisted.terminal.unwrap().outcome,
        Outcome::Exit { code: 7 }
    );
    assert!(persisted.monitoring_error.is_none());
    assert_eq!(f.writes.load(Ordering::SeqCst), 1);
}

#[test]
fn cancelled_exited_unit_without_real_status_still_finalizes() {
    let f = CancellationFixture::new();
    let id = f.id;
    f.runner
        .core
        .inner
        .lock()
        .unwrap()
        .jobs
        .get_mut(&id)
        .unwrap()
        .kill = Some((Killed::Cancel, f.runner.now()));
    f.exited.store(true, Ordering::SeqCst);
    f.retry(f.retry_at);
    assert!(poll(Duration::from_secs(10), || {
        f.runner.core.inner.lock().unwrap().jobs[&id]
            .terminal
            .is_some()
    }));
    let persisted: Job = read_json(&f.runner.record_path(id)).unwrap();
    let terminal = persisted.terminal.unwrap();
    assert_eq!(terminal.outcome, Outcome::OutcomeUnknown);
    assert_execution_ended_wire(&terminal, true);
    assert_eq!(
        persisted.monitoring_error.as_deref(),
        Some("cancelled unit already exited")
    );
    assert_eq!(*f.events.lock().unwrap(), ["collect_changes"]);
    let inner = f.runner.core.inner.lock().unwrap();
    assert!(!inner.finalizing.contains(&id));
    assert!(!inner.kill_retries.contains_key(&id));
}

#[test]
fn execution_ended_wire_competing_proof() {
    let f = CancellationFixture::new();
    f.collect.arm();
    let release = Release(f.collect.clone());
    let runner = f.runner.clone();
    let id = f.id;
    let owner =
        std::thread::spawn(move || runner.finish(id, Err(io::Error::other("monitor lost"))));
    assert!(poll(Duration::from_secs(10), || f.collect.held()));
    f.runner
        .finish_execution(id, Err(io::Error::other("unit inactive")), true)
        .unwrap();
    drop(release);
    owner.join().unwrap().unwrap();
    let disk: Job = read_json(&f.runner.record_path(id)).unwrap();
    assert_execution_ended_wire(disk.terminal.as_ref().unwrap(), true);
    assert!(f
        .runner
        .core
        .inner
        .lock()
        .unwrap()
        .ended_executions
        .is_empty());
}

#[test]
fn cancellation_retries_stop_before_collecting_changes() {
    let f = CancellationFixture::new();
    f.runner.cancel(f.id).unwrap();
    f.collect.arm();
    let release = Release(f.collect.clone());
    let runner = f.runner.clone();
    let id = f.id;
    let monitor =
        std::thread::spawn(move || runner.finish(id, Ok(std::process::ExitStatus::from_raw(0))));
    let held = poll(Duration::from_secs(10), || f.collect.held());
    if held {
        // The monitor has entered collect_changes but has not persisted a
        // terminal yet. Force a due retry into that unlocked interval.
        assert!(f.runner.core.inner.lock().unwrap().jobs[&id]
            .terminal
            .is_none());
        f.retry(f.retry_at);
    }
    drop(release);
    monitor.join().unwrap().unwrap();
    assert!(held, "monitor did not reach collect_changes");
    assert!(f.runner.core.inner.lock().unwrap().jobs[&id]
        .terminal
        .is_some());
    {
        let inner = f.runner.core.inner.lock().unwrap();
        assert!(!inner.kill_retries.contains_key(&id));
        assert!(!inner.finalizing.contains(&id));
    }
    f.retry(f.retry_at + Duration::from_secs(10));
    f.runner.cancel(id).unwrap();
    assert_eq!(
        *f.events.lock().unwrap(),
        ["cancel", "collect_changes"],
        "neither finalization nor a persisted terminal may be followed by a backend cancel"
    );
}

#[test]
fn cancel_during_change_collection_does_not_reach_backend() {
    let f = CancellationFixture::new();
    f.collect.arm();
    let release = Release(f.collect.clone());
    let runner = f.runner.clone();
    let id = f.id;
    let monitor =
        std::thread::spawn(move || runner.finish(id, Ok(std::process::ExitStatus::from_raw(0))));
    let held = poll(Duration::from_secs(10), || f.collect.held());
    if held {
        f.runner.cancel(id).unwrap();
    }
    drop(release);
    monitor.join().unwrap().unwrap();
    assert!(held, "monitor did not reach collect_changes");
    f.runner.cancel(id).unwrap();
    assert_eq!(*f.events.lock().unwrap(), ["collect_changes"]);
}

#[test]
fn cancellation_retries_keep_running_job_backoff_and_attempt_limit() {
    let f = CancellationFixture::new();
    f.runner.cancel(f.id).unwrap();
    f.retry(f.retry_at);
    assert_eq!(*f.events.lock().unwrap(), ["cancel", "cancel"]);
    f.retry(f.retry_at + Duration::from_secs(1));
    assert_eq!(*f.events.lock().unwrap(), ["cancel", "cancel"]);
    f.fixture.clock.fetch_add(2000, Ordering::SeqCst);
    for (seconds, attempts, next) in [(2, 1, 3), (3, 2, 5), (5, 3, 9)] {
        let instant = f.retry_at + Duration::from_secs(seconds);
        f.retry(instant);
        assert_eq!(
            f.runner.core.inner.lock().unwrap().kill_retries[&f.id],
            (attempts, f.retry_at + Duration::from_secs(next))
        );
        f.retry(f.retry_at + Duration::from_secs(next) - Duration::from_nanos(1));
        assert_eq!(f.events.lock().unwrap().len(), 2 + attempts as usize);
    }
    f.retry(f.retry_at + Duration::from_secs(9));
    assert_eq!(
        f.runner.core.inner.lock().unwrap().kill_retries[&f.id],
        (3, f.retry_at + Duration::from_secs(14))
    );
    f.retry(f.retry_at + Duration::from_secs(14));
    assert_eq!(
        *f.events.lock().unwrap(),
        ["cancel", "cancel", "kill", "kill", "kill"]
    );
}

#[test]
fn overdue_deadline_keeps_its_origin_when_an_output_writer_delays_enforcement() {
    let f = CancellationFixture::new();
    let start = f.runner.now();
    f.runner
        .core
        .inner
        .lock()
        .unwrap()
        .jobs
        .get_mut(&f.id)
        .unwrap()
        .request
        .as_mut()
        .unwrap()
        .timeout = Some(1);
    let log = f.runner.job_log(f.id);
    let write = log.write.lock().unwrap();
    f.fixture.clock.store(start + 1000, Ordering::SeqCst);
    f.retry(f.retry_at);
    f.fixture.clock.store(start + 3001, Ordering::SeqCst);
    f.retry(f.retry_at + Duration::from_millis(1));
    drop(write);
    f.retry(f.retry_at + Duration::from_millis(2));
    let killed_at = f.runner.core.inner.lock().unwrap().jobs[&f.id]
        .kill
        .as_ref()
        .map(|(_, at)| *at);
    let events = f.events.lock().unwrap().clone();
    f.exited.store(true, Ordering::SeqCst);
    f.runner
        .finish(f.id, Ok(std::process::ExitStatus::from_raw(0)))
        .unwrap();
    assert_eq!(
        killed_at,
        Some(start + 1000),
        "an overdue deadline must not restart its TERM grace after storage releases"
    );
    assert_eq!(
        events,
        ["kill"],
        "a deadline past its grace must hard-stop a TERM-ignoring group"
    );
}

#[test]
fn a_command_that_exits_while_its_time_limit_is_recorded_keeps_its_own_exit() {
    let f = CancellationFixture::new();
    f.pass_time_limit();
    f.exits_during_save.store(true, Ordering::SeqCst);
    f.retry(f.retry_at);
    assert!(
        f.exited.load(Ordering::SeqCst),
        "the limit was not recorded"
    );
    let stored: Job = read_json(&f.runner.record_path(f.id)).unwrap();
    assert_eq!(stored.kill, None);
    f.runner
        .finish(f.id, Ok(std::process::ExitStatus::from_raw(0)))
        .unwrap();
    let stored: Job = read_json(&f.runner.record_path(f.id)).unwrap();
    let terminal = stored.terminal.unwrap();
    assert_eq!(terminal.outcome, Outcome::Exit { code: 0 });
    assert_eq!(terminal.killed, None);
    assert_eq!(*f.events.lock().unwrap(), ["collect_changes"]);
}

#[test]
fn an_ended_job_whose_monitor_never_finishes_it_is_finished_after_a_grace_period() {
    let f = CancellationFixture::new();
    f.pass_time_limit();
    f.exited.store(true, Ordering::SeqCst);
    f.retry(f.retry_at);
    f.retry(f.retry_at + ENDED_UNIT_GRACE - Duration::from_nanos(1));
    assert!(
        f.runner.core.inner.lock().unwrap().finalizing.is_empty()
            && f.events.lock().unwrap().is_empty(),
        "the job's monitor must get time to record the real exit"
    );
    f.retry(f.retry_at + ENDED_UNIT_GRACE);
    let finished = || {
        f.runner.core.inner.lock().unwrap().jobs[&f.id]
            .terminal
            .clone()
    };
    assert!(poll(Duration::from_secs(10), || finished().is_some()));
    let terminal = finished().unwrap();
    assert_eq!(terminal.outcome, Outcome::OutcomeUnknown);
    assert_eq!(terminal.killed, None);
    assert_eq!(*f.events.lock().unwrap(), ["collect_changes"]);
}

#[test]
fn late_deadline_warning_is_strictly_over_five_seconds_and_only_on_the_first_signal() {
    for lateness in [5000, 5001] {
        let f = CancellationFixture::new();
        let start = f.runner.now();
        f.runner
            .core
            .inner
            .lock()
            .unwrap()
            .jobs
            .get_mut(&f.id)
            .unwrap()
            .request
            .as_mut()
            .unwrap()
            .timeout = Some(1);
        f.fixture
            .clock
            .store(start + 1000 + lateness, Ordering::SeqCst);
        let logs = capture_runner_logs(|| {
            f.retry(f.retry_at);
            f.retry(f.retry_at + Duration::from_secs(5));
        });
        assert_eq!(*f.events.lock().unwrap(), ["kill", "kill"]);
        assert_eq!(
            logs.matches("runner deadline signal was late").count(),
            usize::from(lateness > 5000)
        );
        if lateness > 5000 {
            assert!(logs.contains(&format!("job_id={}", f.id)));
            assert!(logs.contains("lateness_ms=5001"));
        }
    }
}

#[test]
fn an_on_time_deadline_term_does_not_warn_on_a_late_hard_retry() {
    let f = CancellationFixture::new();
    let start = f.runner.now();
    f.runner
        .core
        .inner
        .lock()
        .unwrap()
        .jobs
        .get_mut(&f.id)
        .unwrap()
        .request
        .as_mut()
        .unwrap()
        .timeout = Some(1);
    let logs = capture_runner_logs(|| {
        f.fixture.clock.store(start + 1000, Ordering::SeqCst);
        f.retry(f.retry_at);
        f.fixture.clock.store(start + 9000, Ordering::SeqCst);
        f.retry(f.retry_at + Duration::from_secs(8));
    });
    assert_eq!(*f.events.lock().unwrap(), ["cancel", "kill"]);
    assert!(!logs.contains("runner deadline signal was late"));
}

/// A caller that reads slowly can take long to receive one page of output. Its
/// cancel must stop the job before that page has gone out.
#[tokio::test]
async fn cancel_reaches_the_job_while_its_output_waits_for_a_slow_caller() {
    let f = CancellationFixture::new();
    let id = f.id;
    fs::create_dir_all(f.runner.record_path(id).parent().unwrap()).unwrap();
    for _ in 0..8 {
        f.runner.output(id, OutputStream::Stdout, b"line").unwrap();
    }
    let (caller, mut control) = tokio::sync::mpsc::channel(8);
    // Room for one frame, and nobody reads it.
    let (tx, mut received) = tokio::sync::mpsc::channel(1);
    let runner = f.runner.clone();
    let stream = tokio::spawn(async move {
        crate::server::attach(&runner, id, 0, true, &mut control, &tx, false).await
    });
    caller
        .send(Frame::Cancel(CancelRequest::new(id)))
        .await
        .unwrap();
    until(|| *f.events.lock().unwrap() == ["cancel"]).await;
    // The rest of the page still arrives, in order.
    for seq in 0..8 {
        assert!(matches!(received.recv().await, Some(Frame::Output(output)) if output.seq == seq));
    }
    drop(caller);
    stream.await.unwrap().unwrap();
}

/// A caller sends its bundles without waiting for an answer to each. When the
/// first one is refused, the next is already on its way, and the caller must
/// still learn why its job never ran.
#[tokio::test]
async fn a_refused_bundle_is_reported_to_a_caller_that_already_sent_the_next_one() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let (socket, server) = listener(&f, &runner);
    let (mut request, bundles) = f.run("true");
    assert_eq!(bundles.len(), 2);
    request.bundles[0].sha256 = "0".repeat(64);
    let mut stream = connect(&socket).await;
    write_frame_async(&mut stream, &Frame::Run(request.clone()))
        .await
        .unwrap();
    assert!(matches!(read_next(&mut stream).await, Frame::Accepted(_)));
    let mut upload = Vec::new();
    for (index, data) in bundles.into_iter().enumerate() {
        let chunk = Frame::BundleChunk {
            index: index as u32,
            offset: 0,
            data: BytePayload(data),
        };
        motor_protocol::write_frame(&mut upload, &chunk).unwrap();
    }
    tokio::io::AsyncWriteExt::write_all(&mut stream, &upload)
        .await
        .unwrap();
    assert_eq!(
        wire_terminal(&mut stream).await.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::BundleRejected
        }
    );
    server.abort();
}

#[tokio::test]
async fn only_upload_frames_are_ignored_and_only_after_the_final_result() {
    let chunk = || Frame::BundleChunk {
        index: 1,
        offset: 0,
        data: BytePayload(b"late".to_vec()),
    };
    let f = CancellationFixture::new();
    let (tx, mut received) = tokio::sync::mpsc::channel(8);
    let error = crate::server::stream_control(&f.runner, f.id, chunk(), &tx, true)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);

    f.runner
        .core
        .inner
        .lock()
        .unwrap()
        .jobs
        .get_mut(&f.id)
        .unwrap()
        .terminal(Outcome::Cancelled, 1);
    for late in [chunk(), Frame::Status] {
        let ignored = matches!(late, Frame::BundleChunk { .. });
        let result = crate::server::stream_control(&f.runner, f.id, late, &tx, true).await;
        assert_eq!(result.is_ok(), ignored, "{result:?}");
        assert_eq!(result.unwrap_or_default(), None);
    }
    assert!(received.try_recv().is_err(), "a late frame gets no answer");
}

/// A job printing faster than its output can be committed keeps its monitor
/// taking the job log lock back to back, one commit after another. A cancel
/// waiting for that lock must get it before the next output commit;
/// otherwise the unit stop waits until the job's output pauses.
#[test]
fn cancel_takes_the_job_log_ahead_of_the_next_output_commit() {
    let f = CancellationFixture::new();
    let id = f.id;
    fs::create_dir_all(f.runner.record_path(id).parent().unwrap()).unwrap();
    let log = f.runner.job_log(id);
    // The test thread plays the output monitor, in the middle of one commit.
    let commit = log.write_for_output();
    let runner = f.runner.clone();
    let cancel = std::thread::spawn(move || runner.cancel(id));
    let deadline = Instant::now() + Duration::from_secs(10);
    while *log.cancels_waiting.lock().unwrap() == 0 {
        assert!(
            Instant::now() < deadline,
            "the cancel never queued for the job log lock"
        );
        std::thread::yield_now();
    }
    // Finish that commit and start the next one straight away, as the
    // monitor does while its output file has unread bytes.
    drop(commit);
    f.runner
        .output(id, OutputStream::Stdout, b"more output")
        .unwrap();
    assert_eq!(
        *f.events.lock().unwrap(),
        ["cancel"],
        "the unit stop must be issued before the next output commit"
    );
    cancel.join().unwrap().unwrap();
    let job = &f.runner.core.inner.lock().unwrap().jobs[&id];
    assert!(matches!(job.kill, Some((Killed::Cancel, _))));
    assert_eq!(
        job.next_seq, 1,
        "the output commit still happens after the cancel"
    );
}
