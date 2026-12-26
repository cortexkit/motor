use super::*;
use std::{os::unix::process::ExitStatusExt, sync::mpsc};

struct HoldBackend(Mutex<BTreeMap<Uuid, mpsc::Receiver<()>>>);
struct HoldExecution(mpsc::Receiver<()>);

// Only execution is simulated: admission, uploads, queue dispatch and terminal
// persistence still run through the engine, without touching a host checkout.
impl Backend for HoldBackend {
    fn materialize(&self, config: &Config, _: &Trees, setup: &Setup) -> io::Result<Prepared> {
        let cwd = config
            .state_root
            .join("fake-jobs")
            .join(setup.id.to_string());
        fs::create_dir_all(&cwd)?;
        Ok(Prepared {
            target: cwd.join("target"),
            host_cwd: cwd,
            wrapper: None,
            sandbox: None,
            vm: None,
        })
    }
    fn launch(
        &self,
        _: &Config,
        _: &Trees,
        setup: &Setup,
        _: &Prepared,
        _: u32,
    ) -> io::Result<backend::Launch> {
        Ok(backend::Launch {
            process: None,
            durable_output: false,
            execution: Box::new(HoldExecution(
                self.0.lock().unwrap().remove(&setup.id).unwrap(),
            )),
        })
    }
    fn cancel(&self, _: &Config, _: &Job, _: bool) -> io::Result<()> {
        Ok(())
    }
    fn unit_alive(
        &self,
        _: &Config,
        _: Option<platform::ProcessIdentity>,
    ) -> io::Result<Option<bool>> {
        Ok(None)
    }
    fn collect_changes(&self, _: &Config, _: &Trees, _: &Job) -> io::Result<Option<Vec<String>>> {
        Ok(None)
    }
    fn reconcile(&self, _: &Config, _: &[Job]) -> io::Result<Vec<Uuid>> {
        Ok(Vec::new())
    }
}

impl backend::Execution for HoldExecution {
    fn release(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn output(&self) -> io::Result<backend::Output> {
        Ok(backend::Output {
            stdout: Box::new(io::empty()),
            stderr: Box::new(io::empty()),
        })
    }
    fn wait(&mut self) -> io::Result<backend::ExecutionOutcome> {
        self.0
            .recv_timeout(Duration::from_secs(15))
            .map_err(io::Error::other)?;
        Ok(backend::ExecutionOutcome::Unix(
            std::process::ExitStatus::from_raw(0),
        ))
    }
    fn reap(&self) {}
}

fn config(f: &Fixture) -> Config {
    let mut config = platform_config(f, BackendKind::MacosVm);
    let path = config.vm_config.as_ref().unwrap();
    let text = fs::read_to_string(path).unwrap();
    fs::write(path, format!("hold_window = '03:00-05:00'\n{text}")).unwrap();
    let hold = f.scratch.join("hold");
    let grant = f.scratch.join("grant");
    fs::create_dir_all(&hold).unwrap();
    fs::create_dir_all(&grant).unwrap();
    config.macos_hold_paths = Some((hold, grant));
    config.manual_tick = true;
    f.clock.store(1_767_238_200_000, Ordering::SeqCst); // 2026-01-01 03:30 UTC.
    config
}

fn write_hold(runner: &Runner) {
    write_hold_for(runner, "nightly-check");
}

/// The expiry `write_hold_for` sets, 2026-01-01 04:00 UTC.
#[cfg(target_os = "linux")]
const HOLD_EXPIRES_MS: u64 = 1_767_240_000_000;

fn write_hold_for(runner: &Runner, owner: &str) {
    write_hold_expiring(runner, owner, "2026-01-01T04:00:00Z");
}

fn write_hold_expiring(runner: &Runner, owner: &str, expires_at: &str) {
    let paths = runner.config().macos_hold_paths.as_ref().unwrap();
    fs::write(
        paths.0.join("hold.json"),
        serde_json::json!({"owner": owner, "expires_at": expires_at}).to_string(),
    )
    .unwrap();
}

fn granted(runner: &Runner) -> bool {
    runner
        .config()
        .macos_hold_paths
        .as_ref()
        .unwrap()
        .1
        .join("granted.json")
        .exists()
}

fn wait_for(runner: &Runner, predicate: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        runner.tick().unwrap();
        if predicate() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "job lifecycle did not settle"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn running(runner: &Runner, id: Uuid) -> bool {
    runner.core.inner.lock().unwrap().jobs[&id].state == JobState::Running
}

fn finished(runner: &Runner, id: Uuid) -> bool {
    runner.job_status(id).unwrap().terminal.is_some()
}

fn submit(f: &Fixture, runner: &Runner, request: &Run) {
    let (manifest, bytes) = f.bundle(&f.main, &request.repository_root, 0);
    let mut request = request.clone();
    request.bundles = vec![manifest];
    f.submit(runner, &request, &[bytes]);
}

fn other_workspace_request(f: &Fixture, timeout: Option<u64>) -> Run {
    let mut request = macos_request(f);
    request.repository_root = "/Users/motor/other-project".into();
    request.workspace_key = request.repository_root.clone();
    request.cwd = request.workspace_key.clone();
    request.bundles[0].repository = request.repository_root.clone();
    request.timeout = timeout;
    request
}

fn hold_refusal_detail(runner: &Runner, request: Run) -> String {
    let id = request.job_id;
    assert!(matches!(
        runner.accept(request).unwrap(),
        Admission::Refused(RefusalReason::RunnerDraining)
    ));
    let terminal = runner.job_status(id).unwrap().terminal.unwrap();
    assert_eq!(terminal.ran, Some(Ran::None));
    terminal.refusal_detail().unwrap().to_owned()
}

#[test]
fn pending_hold_admits_short_job_into_free_slot() {
    assert_pending_hold_admits_short_job("2026-01-01T04:30:00Z");
}

#[test]
fn pending_hold_admits_job_ending_exactly_30_minutes_before_expiry() {
    // The job's five-minute timeout and five minutes of setup put its latest end at 03:40 UTC.
    assert_pending_hold_admits_short_job("2026-01-01T04:10:00Z");
}

fn assert_pending_hold_admits_short_job(expires_at: &str) {
    let f = Fixture::new();
    let mut long = macos_request(&f);
    long.timeout = Some(70 * 60);
    let short = other_workspace_request(&f, Some(5 * 60));
    let (finish_long, receive_long) = mpsc::channel();
    let (finish_short, receive_short) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([
        (long.job_id, receive_long),
        (short.job_id, receive_short),
    ])));
    let runner = Runner::open_with_backend(config(&f), Box::new(backend)).unwrap();
    submit(&f, &runner, &long);
    wait_for(&runner, || running(&runner, long.job_id));
    write_hold_expiring(&runner, "nightly-check", expires_at);
    runner.tick().unwrap();
    assert!(!granted(&runner));

    submit(&f, &runner, &short);
    wait_for(&runner, || running(&runner, short.job_id));
    assert!(running(&runner, long.job_id));
    assert!(!granted(&runner));
    finish_short.send(()).unwrap();
    wait_for(&runner, || finished(&runner, short.job_id));
    assert!(!granted(&runner));
    finish_long.send(()).unwrap();
    wait_for(&runner, || granted(&runner));
}

#[test]
fn pending_hold_refuses_job_ending_less_than_30_minutes_before_expiry() {
    let f = Fixture::new();
    let mut long = macos_request(&f);
    long.timeout = Some(70 * 60);
    let (finish_long, receive_long) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([(long.job_id, receive_long)])));
    let runner = Runner::open_with_backend(config(&f), Box::new(backend)).unwrap();
    submit(&f, &runner, &long);
    wait_for(&runner, || running(&runner, long.job_id));
    write_hold_expiring(&runner, "nightly-check", "2026-01-01T04:09:59.999Z");
    runner.tick().unwrap();
    assert!(!granted(&runner));

    let short = other_workspace_request(&f, Some(5 * 60));
    let detail = hold_refusal_detail(&runner, short);
    assert_eq!(
        detail,
        "runner_draining: this job would end less than 30 minutes before the hold expires (latest end 1767238800000, hold expires 1767240599999; Unix ms)"
    );

    finish_long.send(()).unwrap();
    wait_for(&runner, || granted(&runner));
}

#[cfg(target_os = "linux")]
#[test]
fn vm_tenant_capacity_tracks_running_and_reserved_macos_slots() {
    for (job_vms, slots) in [(Some(1), 1), (None, 2)] {
        let f = Fixture::new();
        let request = macos_request(&f);
        let (finish, receive) = mpsc::channel();
        let backend = HoldBackend(Mutex::new(BTreeMap::from([(request.job_id, receive)])));
        let mut config = config(&f);
        if let Some(job_vms) = job_vms {
            let path = config.vm_config.as_ref().unwrap();
            let text = fs::read_to_string(path).unwrap();
            fs::write(path, format!("job_vms = {job_vms}\n{text}")).unwrap();
        }
        // The VM config, not the command-line permit limit, determines capacity.
        config.max_weight = 4;
        config.macos_runtime = crate::macos::Runtime::for_test_slots();
        config.vm_tenant_test_platform = Some("macos-arm64");
        config.vm_tenant_channels = Some(f.scratch.join("channels"));
        config.vm_tenant_host = Some(unsafe { libc::geteuid() }.to_string());
        let runner = Runner::open_with_backend(config, Box::new(backend)).unwrap();
        let config = runner.config();
        let assert_capacity = |free| {
            let status = runner.tenant_admin_status().unwrap();
            assert_eq!(status["slots_total"], slots);
            assert_eq!(status["slots_free"], free);
        };
        assert_eq!(config.max_weight, slots * 4);
        assert_capacity(slots);
        submit(&f, &runner, &request);
        wait_for(&runner, || running(&runner, request.job_id));
        config
            .macos_runtime
            .with_test_slot(config, request.job_id, &request.workspace_key, || {
                assert_capacity(slots - 1);
                finish.send(()).unwrap();
                wait_for(&runner, || finished(&runner, request.job_id));
                assert_capacity(slots - 1);
            });
        assert_capacity(slots);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn vm_tenant_status_and_wire_admission_distinguish_waiting_and_granted_holds() {
    use super::super::tenant::{connect, frame, lease};
    use motor_protocol::{write_frame_async, LeasePurpose};

    let f = Fixture::new();
    let mut long = macos_request(&f);
    long.timeout = Some(900);
    let (finish_long, receive_long) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([(long.job_id, receive_long)])));
    let mut config = config(&f);
    config.vm_tenant_test_platform = Some("macos-arm64");
    config.vm_tenant_channels = Some(f.scratch.join("channels"));
    config.vm_tenant_host = Some(unsafe { libc::geteuid() }.to_string());
    let runner = Runner::open_with_backend(config, Box::new(backend)).unwrap();
    let status = runner.tenant_admin_status().unwrap();
    assert_eq!(status["slots_total"], 2);
    assert_eq!(status["slots_free"], 2);
    assert_eq!(status["vm_vcpus"], 4);
    assert_eq!(status["vm_memory_mib"], 6144);
    assert_eq!(status["draining"], false);
    assert!(status.get("hold").is_none());

    submit(&f, &runner, &long);
    wait_for(&runner, || running(&runner, long.job_id));
    let start = runner.core.inner.lock().unwrap().jobs[&long.job_id]
        .started_ms
        .unwrap();
    write_hold(&runner);
    runner.tick().unwrap();
    let waiting = runner.tenant_admin_status().unwrap();
    assert_eq!(waiting["slots_free"], 1);
    assert_eq!(
        waiting["hold"],
        serde_json::json!({
            "state":"waiting", "accept_until_ms":start + 600_000, "expires_ms":HOLD_EXPIRES_MS,
        })
    );
    assert_eq!(waiting["draining"], false);

    finish_long.send(()).unwrap();
    wait_for(&runner, || granted(&runner));
    let granted = runner.tenant_admin_status().unwrap();
    assert_eq!(granted["slots_free"], 0);
    assert_eq!(
        granted["hold"],
        serde_json::json!({"state":"granted", "expires_ms":HOLD_EXPIRES_MS})
    );
    assert_eq!(granted["draining"], false);

    let mut run = other_workspace_request(&f, Some(30));
    run.weight_hint = Some(4);
    let mut lease = lease(run.job_id, LeasePurpose::Run);
    lease.vcpus = 4;
    lease.mem_mib = Some(6144);
    lease.platform = "macos-arm64".into();
    let (mut client, task) = connect(&runner, lease).await;
    write_frame_async(&mut client, &Frame::Run(run))
        .await
        .unwrap();
    assert!(
        matches!(frame(&mut client).await, Some(Frame::Refusal(refusal)) if refusal.reason == RefusalReason::RunnerFull)
    );
    assert!(frame(&mut client).await.is_none());
    task.await.unwrap().unwrap();
}

#[test]
fn pending_hold_refuses_job_that_would_outlast_running_job() {
    let f = Fixture::new();
    let mut running_job = macos_request(&f);
    running_job.timeout = Some(900);
    let (finish, receive) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([(running_job.job_id, receive)])));
    let runner = Runner::open_with_backend(config(&f), Box::new(backend)).unwrap();
    let start_ms = runner.now();
    submit(&f, &runner, &running_job);
    wait_for(&runner, || running(&runner, running_job.job_id));
    f.clock.fetch_add(300_000, Ordering::SeqCst);
    write_hold(&runner);
    runner.tick().unwrap();
    assert!(!granted(&runner));

    // Without the setup allowance, this job's deadline would fit.
    let detail = hold_refusal_detail(&runner, other_workspace_request(&f, Some(301)));
    assert!(
        detail.contains("would end after the running jobs"),
        "{detail}"
    );
    assert!(
        detail.contains(&(start_ms + 901_000).to_string()),
        "{detail}"
    );
    assert!(
        detail.contains(&(start_ms + 900_000).to_string()),
        "{detail}"
    );
    let detail = hold_refusal_detail(&runner, other_workspace_request(&f, None));
    assert!(detail.contains("this job has no time limit"), "{detail}");

    finish.send(()).unwrap();
    wait_for(&runner, || granted(&runner));
}

#[test]
fn idle_runner_grants_hold_on_first_tick_and_refuses_timed_job() {
    let f = Fixture::new();
    let runner = Runner::open_with_backend(config(&f), Box::new(MacosTerminalBackend)).unwrap();
    write_hold(&runner);
    runner.tick().unwrap();
    assert!(granted(&runner));
    assert_eq!(
        hold_refusal_detail(&runner, other_workspace_request(&f, Some(1))),
        "runner_draining"
    );
}

#[test]
fn honoured_hold_refuses_new_run_while_running_job_finishes() {
    let f = Fixture::new();
    let request = macos_request(&f);
    let (finish, receive) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([(request.job_id, receive)])));
    let runner = Runner::open_with_backend(config(&f), Box::new(backend)).unwrap();
    submit(&f, &runner, &request);
    wait_for(&runner, || running(&runner, request.job_id));
    write_hold(&runner);
    runner.tick().unwrap();
    assert!(!granted(&runner));
    assert!(matches!(
        runner.accept(macos_request(&f)).unwrap(),
        Admission::Refused(RefusalReason::RunnerDraining)
    ));
    let detail = hold_refusal_detail(&runner, other_workspace_request(&f, Some(1)));
    assert!(
        detail.contains("a running job has no time limit"),
        "{detail}"
    );
    assert!(running(&runner, request.job_id));
    finish.send(()).unwrap();
    wait_for(&runner, || {
        finished(&runner, request.job_id) && granted(&runner)
    });
    assert_eq!(
        runner
            .job_status(request.job_id)
            .unwrap()
            .terminal
            .unwrap()
            .outcome,
        Outcome::Exit { code: 0 }
    );
    assert_eq!(
        runner
            .runner_status()
            .health
            .unwrap()
            .admission_blocked
            .as_deref(),
        Some("held for nightly-check until 2026-01-01T04:00:00Z (granted: true)")
    );
}

#[test]
fn refused_job_retries_between_holds_and_finishes_before_next_grant() {
    let f = Fixture::new();
    let mut retry = macos_request(&f);
    retry.timeout = Some(5 * 60);
    let (finish, receive) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([(retry.job_id, receive)])));
    let runner = Runner::open_with_backend(config(&f), Box::new(backend)).unwrap();
    write_hold(&runner);
    runner.tick().unwrap();
    assert!(granted(&runner));
    let mut first_attempt = retry.clone();
    first_attempt.job_id = Uuid::now_v7();
    assert!(matches!(
        runner.accept(first_attempt).unwrap(),
        Admission::Refused(RefusalReason::RunnerDraining)
    ));

    // The job ends at 03:40 UTC at the latest, 30 minutes before this expiry.
    write_hold_expiring(&runner, "next-check", "2026-01-01T04:10:00Z");
    submit(&f, &runner, &retry);
    assert!(!granted(&runner));
    wait_for(&runner, || running(&runner, retry.job_id));

    f.clock.fetch_add(60_000, Ordering::SeqCst);
    runner.tick().unwrap();
    assert!(!granted(&runner));
    assert_eq!(
        runner
            .runner_status()
            .health
            .unwrap()
            .admission_blocked
            .as_deref(),
        Some("held for next-check until 2026-01-01T04:10:00Z (granted: false)")
    );

    finish.send(()).unwrap();
    wait_for(&runner, || {
        finished(&runner, retry.job_id) && granted(&runner)
    });
    assert_eq!(
        runner
            .runner_status()
            .health
            .unwrap()
            .admission_blocked
            .as_deref(),
        Some("held for next-check until 2026-01-01T04:10:00Z (granted: true)")
    );
}

/// The 60 seconds after a hold belong to waiting fleet jobs, but a job that
/// would use up the next hold's time has to stay out.
#[test]
fn a_job_between_two_holds_must_leave_the_waiting_one_30_minutes() {
    let f = Fixture::new();
    let mut fitting = macos_request(&f);
    fitting.timeout = Some(5 * 60 + 30);
    let (finish, receive) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([(fitting.job_id, receive)])));
    let runner = Runner::open_with_backend(config(&f), Box::new(backend)).unwrap();
    write_hold(&runner);
    runner.tick().unwrap();
    assert!(granted(&runner));
    hold_refusal_detail(&runner, other_workspace_request(&f, Some(60)));

    // Half of the 60 seconds pass, so it is 03:30:30 UTC.
    let expires_ms = 1_767_240_660_000_u64;
    write_hold_expiring(&runner, "next-check", "2026-01-01T04:11:00Z");
    runner.tick().unwrap();
    assert!(!granted(&runner));
    f.clock.fetch_add(30_000, Ordering::SeqCst);
    let detail = hold_refusal_detail(&runner, other_workspace_request(&f, Some(5 * 60 + 31)));
    assert!(
        detail.contains("less than 30 minutes before the hold expires"),
        "{detail}"
    );
    let detail = hold_refusal_detail(&runner, other_workspace_request(&f, None));
    assert_eq!(detail, "runner_draining: this job has no time limit");
    // The host learns the same limit: 30 minutes and 5 minutes of setup.
    let status = {
        let inner = runner.core.inner.lock().unwrap();
        serde_json::to_value(runner.vm_hold_status(&inner, runner.now())).unwrap()
    };
    assert_eq!(
        status,
        serde_json::json!({
            "state":"waiting", "accept_until_ms":expires_ms - 35 * 60_000, "expires_ms":expires_ms,
        })
    );

    submit(&f, &runner, &fitting);
    wait_for(&runner, || running(&runner, fitting.job_id));
    // Its end isn't known, because it has to wait for the other job.
    let mut second = macos_request(&f);
    second.timeout = Some(60);
    assert_eq!(
        hold_refusal_detail(&runner, second),
        "runner_draining: this job would wait for another one while a hold waits"
    );
    finish.send(()).unwrap();
    wait_for(&runner, || finished(&runner, fitting.job_id));
    // The refusals above didn't start the 60 seconds again.
    f.clock.fetch_add(30_000, Ordering::SeqCst);
    runner.tick().unwrap();
    assert!(granted(&runner));
}

#[test]
fn any_job_may_start_after_a_hold_if_no_other_one_waits() {
    let f = Fixture::new();
    let unlimited = macos_request(&f);
    let (finish, receive) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([(unlimited.job_id, receive)])));
    let runner = Runner::open_with_backend(config(&f), Box::new(backend)).unwrap();
    write_hold(&runner);
    runner.tick().unwrap();
    hold_refusal_detail(&runner, other_workspace_request(&f, Some(60)));
    let hold = &runner.config().macos_hold_paths.as_ref().unwrap().0;
    fs::remove_file(hold.join("hold.json")).unwrap();
    submit(&f, &runner, &unlimited);
    wait_for(&runner, || running(&runner, unlimited.job_id));
    finish.send(()).unwrap();
    wait_for(&runner, || finished(&runner, unlimited.job_id));
}

#[test]
fn queued_job_accepted_before_hold_runs_before_grant() {
    let f = Fixture::new();
    let first = macos_request(&f);
    let second = macos_request(&f);
    let (finish_first, receive_first) = mpsc::channel();
    let (finish_second, receive_second) = mpsc::channel();
    let backend = HoldBackend(Mutex::new(BTreeMap::from([
        (first.job_id, receive_first),
        (second.job_id, receive_second),
    ])));
    let runner = Runner::open_with_backend(config(&f), Box::new(backend)).unwrap();
    submit(&f, &runner, &first);
    wait_for(&runner, || running(&runner, first.job_id));
    submit(&f, &runner, &second);
    assert_eq!(
        runner.core.inner.lock().unwrap().jobs[&second.job_id].state,
        JobState::Queued
    );
    write_hold(&runner);
    runner.tick().unwrap();
    assert!(!granted(&runner));
    finish_first.send(()).unwrap();
    wait_for(&runner, || running(&runner, second.job_id));
    assert!(
        !granted(&runner),
        "the queued job must run before granting the hold"
    );
    assert_eq!(
        runner
            .job_status(first.job_id)
            .unwrap()
            .terminal
            .unwrap()
            .outcome,
        Outcome::Exit { code: 0 }
    );
    finish_second.send(()).unwrap();
    wait_for(&runner, || {
        finished(&runner, second.job_id) && granted(&runner)
    });
    assert_eq!(
        runner
            .job_status(second.job_id)
            .unwrap()
            .terminal
            .unwrap()
            .outcome,
        Outcome::Exit { code: 0 }
    );
}

#[test]
fn deleting_hold_reopens_admission_but_never_clears_operator_drain() {
    let f = Fixture::new();
    let runner = Runner::open_with_backend(config(&f), Box::new(MacosTerminalBackend)).unwrap();
    write_hold(&runner);
    runner.tick().unwrap();
    assert!(granted(&runner));
    runner
        .try_begin_drain_request(Duration::from_secs(30), false)
        .unwrap();
    runner.try_resume().unwrap();
    assert!(matches!(
        runner.accept(macos_request(&f)).unwrap(),
        Admission::Refused(RefusalReason::RunnerDraining)
    ));
    runner
        .try_begin_drain_request(Duration::from_secs(30), false)
        .unwrap();
    fs::remove_file(
        runner
            .config()
            .macos_hold_paths
            .as_ref()
            .unwrap()
            .0
            .join("hold.json"),
    )
    .unwrap();
    runner.tick().unwrap();
    assert!(!granted(&runner));
    assert!(runner.is_draining());
    assert_eq!(
        runner
            .runner_status()
            .health
            .unwrap()
            .admission_blocked
            .as_deref(),
        Some("runner_draining")
    );
    assert!(matches!(
        runner.accept(macos_request(&f)).unwrap(),
        Admission::Refused(RefusalReason::RunnerDraining)
    ));
    runner.try_resume().unwrap();
    assert!(matches!(
        runner.accept(macos_request(&f)).unwrap(),
        Admission::Accepted(_)
    ));
}

#[test]
fn restart_rereads_hold_and_removes_stale_grant_when_hold_ends() {
    let f = Fixture::new();
    let config = config(&f);
    let open = || {
        reopen_with(|| Runner::open_with_backend(config.clone(), Box::new(MacosTerminalBackend)))
    };
    let runner = open();
    write_hold(&runner);
    runner.tick().unwrap();
    assert!(granted(&runner));
    drop(runner);
    let runner = open();
    assert!(matches!(
        runner.accept(macos_request(&f)).unwrap(),
        Admission::Refused(RefusalReason::RunnerDraining)
    ));
    assert!(granted(&runner));
    drop(runner);
    f.clock.fetch_add(30 * 60 * 1000, Ordering::SeqCst);
    let runner = open();
    assert!(!granted(&runner));
    assert!(matches!(
        runner.accept(macos_request(&f)).unwrap(),
        Admission::Accepted(_)
    ));
}
