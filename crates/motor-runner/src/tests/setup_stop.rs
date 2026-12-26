//! Ending a job's preparation on cancel and at its limit, and what the runner
//! does when a preparation doesn't end.
use super::*;

const LIMIT_MS: u64 = 15 * 60 * 1000;
const GRACE_MS: u64 = 60 * 1000;

/// A preparation step that waits for a process which ignores SIGTERM and has a
/// child that ignores it too. Only the first job gets it.
struct StuckStep {
    armed: AtomicBool,
    pids: PathBuf,
    checkout: PathBuf,
}

impl StuckStep {
    fn new(f: &Fixture) -> Arc<Self> {
        Arc::new(Self {
            armed: AtomicBool::new(false),
            pids: f.scratch.join("stuck-pids"),
            checkout: PathBuf::from(&f.key),
        })
    }

    fn hook(self: &Arc<Self>) -> Arc<dyn Fn(&str) + Send + Sync> {
        let step = self.clone();
        Arc::new(move |label| {
            if label != "materialize" || !step.armed.swap(false, Ordering::SeqCst) {
                return;
            }
            // What a killed Git and a killed package manager leave behind.
            fs::write(step.checkout.join(".git/index.lock"), "").unwrap();
            fs::create_dir(step.checkout.join("half-installed")).unwrap();
            let error = crate::setup_log::phase("prepare javascript dependencies", || {
                crate::setup_control::output(
                    std::process::Command::new("sh")
                        .args([
                            "-c",
                            "trap '' TERM; sleep 1000 & echo $$ $! > \"$1.new\"; mv \"$1.new\" \"$1\"; wait; wait",
                            "sh",
                        ])
                        .arg(&step.pids),
                )
            })
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "preparing the checkout was stopped in the step \"installing packages\""
            );
        })
    }

    async fn pids(&self) -> Vec<i32> {
        until(|| self.pids.exists()).await;
        fs::read_to_string(&self.pids)
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect()
    }
}

fn gone(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == -1 }
}

/// A runner whose checkout `f.key` was built once, with a job that takes all
/// permits stuck in its preparation and a second one waiting behind it.
struct Stuck {
    f: Fixture,
    runner: Runner,
    step: Arc<StuckStep>,
    first: Uuid,
    second: Uuid,
}

async fn stuck() -> Stuck {
    let f = Fixture::new();
    let step = StuckStep::new(&f);
    let mut config = f.config();
    config.manual_tick = true;
    config.long_work = Some(step.hook());
    let max_weight = config.max_weight;
    let runner = Runner::open(config).unwrap();
    let (built, bytes) = f.run("echo warm > \"$CARGO_TARGET_DIR/output\"");
    f.submit(&runner, &built, &bytes);
    runner.tick().unwrap();
    assert!(matches!(
        terminal(&runner, built.job_id).await.outcome,
        Outcome::Exit { code: 0 }
    ));
    step.armed.store(true, Ordering::SeqCst);
    let (mut first, bytes) = f.run("touch must-not-start");
    first.weight_hint = Some(max_weight);
    first.queue_wait_limit_s = 3600;
    f.submit(&runner, &first, &bytes);
    let (mut second, bytes) = f.run(
        "test ! -e must-not-start && test ! -e half-installed && test ! -e .git/index.lock \
         && git status --porcelain && test -f \"$CARGO_TARGET_DIR/output\"",
    );
    second.weight_hint = Some(max_weight);
    second.queue_wait_limit_s = 3600;
    f.submit(&runner, &second, &bytes);
    runner.tick().unwrap();
    let pids = step.pids().await;
    assert_eq!(pids.len(), 2);
    assert!(pids.iter().all(|pid| !gone(*pid)));
    {
        let inner = runner.core.inner.lock().unwrap();
        assert!(inner.starting.contains(&first.job_id));
        assert_eq!(
            runner.setup_progress(&inner, first.job_id),
            Some(motor_protocol::SetupProgress {
                step: "installing packages".into(),
                elapsed_ms: 0,
            })
        );
        assert_eq!(runner.setup_progress(&inner, second.job_id), None);
    }
    Stuck {
        f,
        runner,
        step,
        first: first.job_id,
        second: second.job_id,
    }
}

impl Stuck {
    /// The stopped job gave everything back: the second one, which needs all
    /// permits and the same checkout, runs and finds nothing half done.
    async fn second_job_runs(&self) {
        until(|| {
            !self
                .runner
                .core
                .inner
                .lock()
                .unwrap()
                .starting
                .contains(&self.first)
        })
        .await;
        for pid in self.step.pids().await {
            assert!(gone(pid), "process {pid} outlived the preparation");
        }
        let checkout = Path::new(&self.f.key);
        assert!(self.runner.core.trees.is_interrupted(checkout));
        self.runner.tick().unwrap();
        let second = terminal(&self.runner, self.second).await;
        assert_eq!(
            second.outcome,
            Outcome::Exit { code: 0 },
            "{}",
            runner_diagnostics(&self.runner)
        );
        assert!(!self.runner.core.trees.is_interrupted(checkout));
        assert_eq!(self.runner.setup_overdue(), None);
    }
}

#[tokio::test]
async fn cancel_ends_a_preparation_and_frees_its_permits_and_checkout() {
    let stuck = stuck().await;
    stuck.runner.cancel(stuck.first).unwrap();
    let cancelled = terminal(&stuck.runner, stuck.first).await;
    assert_eq!(cancelled.outcome, Outcome::Cancelled);
    assert_eq!(cancelled.ran, Some(Ran::None));
    stuck.second_job_runs().await;
}

#[tokio::test]
async fn a_preparation_at_its_limit_is_refused_and_frees_its_permits_and_checkout() {
    let stuck = stuck().await;
    stuck.f.clock.fetch_add(LIMIT_MS - 1, Ordering::SeqCst);
    stuck.runner.watch_setups();
    assert!(stuck.runner.core.inner.lock().unwrap().jobs[&stuck.first]
        .terminal
        .is_none());
    stuck.f.clock.fetch_add(1, Ordering::SeqCst);
    stuck.runner.watch_setups();
    let refused = terminal(&stuck.runner, stuck.first).await;
    assert_eq!(
        refused.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::WorkspaceSetupFailed
        }
    );
    assert_eq!(refused.ran, Some(Ran::None));
    assert_eq!(
        refused.refusal_detail.as_deref(),
        Some("preparing the checkout stopped after 15 minutes in the step \"installing packages\"")
    );
    stuck.second_job_runs().await;
}

/// The preparation hangs in the runner's own code, where nothing can end it.
#[tokio::test]
async fn a_preparation_that_does_not_end_closes_the_runner_until_it_returns() {
    let f = Fixture::new();
    let hold = Hold::new("materialize");
    let mut config = f.config();
    config.manual_tick = true;
    config.long_work = Some(hold.hook());
    let runner = Runner::open(config).unwrap();
    hold.arm();
    let _release = Release(hold.clone());
    let (mut first, bytes) = f.run("true");
    first.queue_wait_limit_s = 3600;
    f.submit(&runner, &first, &bytes);
    let (mut queued, bytes) = f.run("true");
    queued.queue_wait_limit_s = 3600;
    f.submit(&runner, &queued, &bytes);
    runner.tick().unwrap();
    reached(&hold).await;

    f.clock.fetch_add(LIMIT_MS, Ordering::SeqCst);
    runner.watch_setups();
    f.clock.fetch_add(GRACE_MS - 1, Ordering::SeqCst);
    runner.watch_setups();
    assert_eq!(runner.setup_overdue(), None);
    f.clock.fetch_add(1, Ordering::SeqCst);
    runner.watch_setups();

    // The caller has its answer although the preparation still runs.
    let refused = terminal(&runner, first.job_id).await;
    assert_eq!(
        refused.refusal_detail.as_deref(),
        Some("preparing the checkout stopped after 15 minutes in the step \"copying files\"")
    );
    let closed = "runner accepts no jobs: preparing an earlier job did not end within 1 minute of its stop, in the step \"copying files\"";
    assert_eq!(runner.admission_blocked().as_deref(), Some(closed));
    let waiting = terminal(&runner, queued.job_id).await;
    assert_eq!(
        waiting.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerFull
        }
    );
    assert_eq!(waiting.refusal_detail.as_deref(), Some(closed));
    let (new, _) = f.run("true");
    assert!(matches!(
        runner.accept(new.clone()).unwrap(),
        Admission::Refused(RefusalReason::RunnerFull)
    ));
    runner.tick().unwrap();
    {
        let inner = runner.core.inner.lock().unwrap();
        assert_eq!(inner.starting, BTreeSet::from([first.job_id]));
        assert!(inner.reserved.contains_key(&f.key));
        assert_eq!(
            Runner::held_weight(&inner),
            inner.jobs[&first.job_id].weight
        );
    }

    hold.release();
    until(|| runner.core.inner.lock().unwrap().starting.is_empty()).await;
    assert_eq!(runner.admission_blocked(), None);
    let (after, bytes) = f.run("true");
    f.submit(&runner, &after, &bytes);
    runner.tick().unwrap();
    assert_eq!(
        terminal(&runner, after.job_id).await.outcome,
        Outcome::Exit { code: 0 }
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_overdue_preparation_withdraws_boat_readiness_and_tells_the_host() {
    let f = Fixture::new();
    let withdrawals = Arc::new(AtomicU64::new(0));
    let hold = Hold::new("materialize");
    let mut config = super::boat_disk::boat_config(&f, |_| Ok(63 << 30));
    config.manual_tick = true;
    config.tenant_vm = true;
    config.long_work = Some(hold.hook());
    config.boat_readiness_withdraw = {
        let withdrawals = withdrawals.clone();
        Arc::new(move || {
            withdrawals.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    };
    let runner = Runner::open_with_backend(
        config,
        Box::<super::boat_disk::SchedulerFixtureBackend>::default(),
    )
    .unwrap();
    hold.arm();
    let _release = Release(hold.clone());
    let (request, bytes) = f.run("true");
    f.submit(&runner, &request, &bytes);
    runner.tick().unwrap();
    reached(&hold).await;
    runner.cancel(request.job_id).unwrap();
    let overdue_reports = || {
        let events = runner.tenant_events().unwrap();
        let mut reports: Vec<bool> = Vec::new();
        while let Some(event) = events.first() {
            if let Some(overdue) = event.setup.as_ref().and_then(|setup| setup.overdue) {
                assert_eq!(event.jti, Some(request.job_id));
                reports.push(overdue);
            }
            events.ack(event.event_seq).unwrap();
        }
        reports
    };
    runner.watch_setups();
    assert!(overdue_reports().is_empty());
    assert_eq!(withdrawals.load(Ordering::SeqCst), 0);

    f.clock.fetch_add(GRACE_MS, Ordering::SeqCst);
    runner.watch_setups();
    runner.watch_setups();
    assert_eq!(overdue_reports(), [true]);
    // A host that restarted meanwhile hears of it again.
    f.clock.fetch_add(GRACE_MS, Ordering::SeqCst);
    runner.watch_setups();
    assert_eq!(overdue_reports(), [true]);
    assert_eq!(withdrawals.load(Ordering::SeqCst), 1);

    hold.release();
    until(|| runner.core.inner.lock().unwrap().starting.is_empty()).await;
    assert_eq!(overdue_reports(), [false]);
}

/// A machine that goes down while Git writes the checkout can't note that. The
/// checkout therefore is marked the whole time, and the next runner starts it
/// anew instead of refusing every later job for a lock file nobody owns.
#[tokio::test]
async fn a_checkout_whose_preparation_died_with_the_machine_is_started_anew() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    let marked = Arc::new(Mutex::new(Vec::new()));
    let seen = marked.clone();
    let checkout = PathBuf::from(&f.key);
    let trees = Arc::new(Mutex::new(std::sync::Weak::<Core>::new()));
    let core = trees.clone();
    let path = checkout.clone();
    config.long_work = Some(Arc::new(move |label| {
        if label != "checkout_populated" {
            return;
        }
        let core = core.lock().unwrap().upgrade().unwrap();
        let marked = core.trees.is_interrupted(&path);
        let preparations = {
            let mut seen = seen.lock().unwrap();
            seen.push(marked);
            seen.len()
        };
        if preparations == 2 {
            // What `git checkout` leaves that ends in the middle. The panic then
            // ends the preparation without any of its own cleanup.
            fs::write(path.join(".git/index.lock"), "").unwrap();
            fs::remove_file(path.join(".git/HEAD")).unwrap();
            panic!("injected end of the preparation");
        }
    }));
    let runner = Runner::open(config.clone()).unwrap();
    *trees.lock().unwrap() = Arc::downgrade(&runner.core);
    let (built, bytes) = f.run("echo warm > \"$CARGO_TARGET_DIR/output\"");
    f.submit(&runner, &built, &bytes);
    runner.tick().unwrap();
    assert!(matches!(
        terminal(&runner, built.job_id).await.outcome,
        Outcome::Exit { code: 0 }
    ));
    assert_eq!(*marked.lock().unwrap(), [true]);
    assert!(!runner.core.trees.is_interrupted(&checkout));

    let (killed, bytes) = f.run("true");
    f.submit(&runner, &killed, &bytes);
    runner.tick().unwrap();
    until(|| {
        let inner = runner.core.inner.lock().unwrap();
        marked.lock().unwrap().len() == 2 && inner.starting.is_empty()
    })
    .await;
    assert_eq!(*marked.lock().unwrap(), [true, true]);
    assert!(runner.core.trees.is_interrupted(&checkout));
    // The job is back in the queue. Only the next one matters here.
    runner.cancel(killed.job_id).unwrap();
    until(|| runner.service_stop_blockers().is_empty()).await;
    drop(runner);

    let runner = reopen(config);
    *trees.lock().unwrap() = Arc::downgrade(&runner.core);
    let (next, bytes) = f.run(
        "test ! -e .git/index.lock && git status --porcelain \
         && test -f \"$CARGO_TARGET_DIR/output\"",
    );
    f.submit(&runner, &next, &bytes);
    runner.tick().unwrap();
    assert_eq!(
        terminal(&runner, next.job_id).await.outcome,
        Outcome::Exit { code: 0 },
        "{}",
        runner_diagnostics(&runner)
    );
    assert!(!runner.core.trees.is_interrupted(&checkout));
}
