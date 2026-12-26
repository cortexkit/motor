use super::super::health as runner_health;
use super::*;

#[test]
fn host_sample_parses_proc_load_threads_and_available_bytes() {
    let sample = runner_health::host_sample(
        "1.25 2.34 3.45 4/567 890\n",
        "processor : 0\nmodel name : CPU\nprocessor : 1\n",
        "MemTotal: 9999 kB\nMemAvailable: 1234 kB\n",
    );
    assert_eq!(
        sample,
        (
            serde_json::Number::from_f64(1.25),
            Some(2),
            Some(1234 * 1024)
        )
    );
    assert_eq!(runner_health::host_sample("", "", ""), (None, None, None));
    assert_eq!(
        runner_health::host_sample("NaN 0 0 x/y", "processor: nope", "MemAvailable: nope kB"),
        (None, None, None)
    );
}

#[test]
fn queue_wait_percentiles_and_refusals_expire_with_hourly_buckets() {
    let mut health = runner_health::Health::new(0);
    for wait in 1..=10 {
        health.record_queue_wait(60_000, wait * 1000);
    }
    health.refusal(60_000, &RefusalReason::QueueWaitExceeded);
    health.refusal(60_000, &RefusalReason::RunnerFull);
    assert_eq!(
        health.queue_wait(3_600_000),
        HealthQueueWait {
            p50_ms: 5000,
            p90_ms: 9000,
            refusals: 1,
            spill_withdrawals: 0,
        }
    );
    assert_eq!(health.queue_wait(3_660_000), HealthQueueWait::default());
}

#[tokio::test]
async fn spill_withdrawal_is_not_a_queue_wait_refusal() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let (socket, server) = listener(&f, &runner);
    for spill in [true, false] {
        let (mut request, _) = f.run("touch must-not-run");
        request.queue_wait_limit_s = 0;
        runner.accept(request.clone()).unwrap();
        {
            let mut inner = runner.core.inner.lock().unwrap();
            let job = inner.jobs.get_mut(&request.job_id).unwrap();
            job.state = JobState::Queued;
            job.queued_ms = Some(runner.now());
            runner.save(job).unwrap();
        }
        let mut value = serde_json::json!({"type": "withdraw", "job_id": request.job_id});
        if spill {
            value["spill"] = true.into();
        }
        let frame: Frame = serde_json::from_value(value).unwrap();
        let mut stream = connect(&socket).await;
        if spill {
            write_frame_async(
                &mut stream,
                &Frame::Attach(AttachRequest::new(request.job_id, 0)),
            )
            .await
            .unwrap();
        }
        write_frame_async(&mut stream, &frame).await.unwrap();
        assert!(matches!(
            read_next(&mut stream).await,
            Frame::WithdrawReply {
                outcome: WithdrawOutcome::Withdrawn
            }
        ));
        let record = terminal(&runner, request.job_id).await;
        assert_eq!(
            record.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::QueueWaitExceeded,
            }
        );
        assert_eq!(record.ran, Some(Ran::None));
        assert_eq!(
            record
                .refusal_detail()
                .unwrap()
                .starts_with("spill_withdrawal: "),
            spill
        );
        // Replaying a withdrawal answers that the job was withdrawn, as its
        // terminal record says, and cannot count the same job twice.
        let mut stream = connect(&socket).await;
        write_frame_async(&mut stream, &frame).await.unwrap();
        assert!(matches!(
            read_next(&mut stream).await,
            Frame::WithdrawReply {
                outcome: WithdrawOutcome::Withdrawn
            }
        ));
        let report = runner.runner_status().health.unwrap();
        let wait = serde_json::to_value(report.queue_wait_1h.unwrap()).unwrap();
        assert_eq!(wait["spill_withdrawals"], 1);
        assert_eq!(wait["refusals"], u64::from(!spill));
        assert_eq!(
            report
                .counts
                .refusals
                .get("queue_wait_exceeded")
                .copied()
                .unwrap_or(0),
            u64::from(!spill)
        );
        let repository = Path::new(&request.repository_root)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(
            report.repository_usage[repository].queue_wait_refusals,
            u64::from(!spill)
        );
    }
    f.clock.fetch_add(3_600_000, Ordering::SeqCst);
    assert_eq!(
        runner.runner_status().health.unwrap().queue_wait_1h,
        Some(HealthQueueWait::default())
    );
    assert!(!Path::new(&f.key).join("must-not-run").exists());
    server.abort();
}

#[test]
fn health_reports_reserved_permits_pending_jobs_and_optional_wire_fields() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    config.max_weight = 8;
    config.free_space_probe = Arc::new(|_| Ok(123_456));
    let runner = Runner::open(config).unwrap();
    let (request, _) = f.run("true");
    runner.accept(request.clone()).unwrap();
    {
        let mut inner = runner.core.inner.lock().unwrap();
        let job = inner.jobs.get_mut(&request.job_id).unwrap();
        job.state = JobState::Queued;
        runner.save(job).unwrap();
        inner.starting.insert(request.job_id);
    }
    let report = runner.runner_status().health.unwrap();
    assert_eq!(report.free_bytes, Some(123_456));
    assert_eq!(report.permits_held, Some(2));
    assert_eq!(report.permits_cap, Some(8));
    assert_eq!(report.queue_depth, 1);
    assert!(report.running.is_empty());
    assert_eq!(report.queue_wait_1h, Some(HealthQueueWait::default()));
    #[cfg(target_os = "linux")]
    {
        assert!(report.load_1m.is_some());
        assert!(report.threads.is_some_and(|n| n > 0));
        assert!(report.mem_available_bytes.is_some_and(|n| n > 0));
    }
    let mut legacy = serde_json::to_value(report).unwrap();
    for key in [
        "load_1m",
        "threads",
        "mem_available_bytes",
        "permits_held",
        "permits_cap",
        "queue_wait_1h",
        "oldest_wait_s",
        "remote_cache",
    ] {
        legacy.as_object_mut().unwrap().remove(key);
    }
    let decoded: RunnerHealth = serde_json::from_value(legacy.clone()).unwrap();
    assert!(decoded.load_1m.is_none());
    assert!(decoded.queue_wait_1h.is_none());
    assert!(decoded.oldest_wait_s.is_none());
    assert!(decoded.remote_cache.is_none());
    assert_eq!(serde_json::to_value(decoded).unwrap(), legacy);
}

#[test]
fn health_oldest_wait_tracks_pending_jobs_and_ignores_running_jobs() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    assert_eq!(
        runner.runner_status().health.unwrap().oldest_wait_s,
        Some(0)
    );
    let (request, _) = f.run("true");
    let mut queued = request.clone();
    queued.job_id = Uuid::now_v7();
    let mut running = request.clone();
    running.job_id = Uuid::now_v7();
    for request in [&request, &queued, &running] {
        runner.accept(request.clone()).unwrap();
    }
    let now = f.clock.load(Ordering::SeqCst);
    {
        let mut inner = runner.core.inner.lock().unwrap();
        let upload = inner.jobs.get_mut(&request.job_id).unwrap();
        upload.accepted_ms = now - 15_999;
        runner.save(upload).unwrap();
        let queued = inner.jobs.get_mut(&queued.job_id).unwrap();
        queued.state = JobState::Queued;
        queued.accepted_ms = now - 60_000;
        queued.queued_ms = Some(now - 5_000);
        runner.save(queued).unwrap();
        let running = inner.jobs.get_mut(&running.job_id).unwrap();
        running.state = JobState::Running;
        running.accepted_ms = now - 120_000;
        runner.save(running).unwrap();
    }
    assert_eq!(
        runner.runner_status().health.unwrap().oldest_wait_s,
        Some(15)
    );
    f.clock.fetch_add(2_000, Ordering::SeqCst);
    assert_eq!(
        runner.runner_status().health.unwrap().oldest_wait_s,
        Some(17)
    );
    {
        let mut inner = runner.core.inner.lock().unwrap();
        let upload = inner.jobs.get_mut(&request.job_id).unwrap();
        upload.state = JobState::Running;
        runner.save(upload).unwrap();
    }
    assert_eq!(
        runner.runner_status().health.unwrap().oldest_wait_s,
        Some(7)
    );
}

fn recorded_job(
    repository: &str,
    workspace: &str,
    weight: u32,
    started_ms: Option<u64>,
    finished_ms: u64,
    outcome: Outcome,
) -> Job {
    let id = Uuid::now_v7();
    let request = Run {
        return_paths: Vec::new(),
        return_max_bytes: motor_protocol::RETURN_MAX_BYTES,
        return_chunked: false,
        job_id: id,
        gate_job: false,
        network: None,
        platform: None,
        workspace_key: workspace.to_owned(),
        workspace_kind: None,
        repository_root: format!("/checkouts/{repository}"),
        cwd: workspace.to_owned(),
        command: "true".into(),
        env: BTreeMap::new(),
        weight_hint: Some(weight),
        timeout: None,
        queue_wait_limit_s: 300,
        snapshot_commit: "a".repeat(40),
        tree_hash: "b".repeat(40),
        integration_tip: "c".repeat(40),
        siblings: Vec::new(),
        bundles: Vec::new(),
        git_dependencies: Vec::new(),
        base_commit: None,
    };
    let mut job = Job::new(id, Some(request), finished_ms, 1, weight);
    job.started_ms = started_ms;
    job.terminal(outcome, finished_ms);
    job
}

#[test]
fn repository_usage_tallies_fake_finished_records_by_repository() {
    let now = 2_000_000;
    let jobs = [
        recorded_job(
            "prefrontal",
            "/workers/head/worktree",
            4,
            Some(now - 5_000),
            now,
            Outcome::Exit { code: 0 },
        ),
        recorded_job(
            "prefrontal",
            "/workers/task/worktree",
            8,
            Some(now - 10_000),
            now - 1_000,
            Outcome::Exit { code: 1 },
        ),
        recorded_job(
            "prefrontal",
            "/workers/queued/worktree",
            2,
            None,
            now - 500,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::QueueWaitExceeded,
            },
        ),
        recorded_job(
            "magic-context",
            "/workers/another/worktree",
            4,
            Some(now - 2_000),
            now,
            Outcome::Exit { code: 0 },
        ),
    ];
    let mut usage = runner_health::RepositoryUsage::from_jobs(jobs.iter(), now);

    assert_eq!(
        usage.snapshot(now),
        BTreeMap::from([
            (
                "magic-context".into(),
                HealthRepositoryUsage {
                    reserved_vcpu_seconds: 8,
                    job_count: 1,
                    jobs_by_vcpu_size: BTreeMap::from([("4".into(), 1)]),
                    queue_wait_refusals: 0,
                },
            ),
            (
                "prefrontal".into(),
                HealthRepositoryUsage {
                    reserved_vcpu_seconds: 92,
                    job_count: 3,
                    jobs_by_vcpu_size: BTreeMap::from([
                        ("2".into(), 1),
                        ("4".into(), 1),
                        ("8".into(), 1)
                    ]),
                    queue_wait_refusals: 1,
                },
            ),
        ])
    );
}

#[test]
fn repository_usage_expires_at_the_exact_24_hour_boundary() {
    let now = 4 * runner_health::REPOSITORY_WINDOW_MS;
    let jobs = [
        recorded_job(
            "expired",
            "/workers/expired",
            4,
            Some(now - runner_health::REPOSITORY_WINDOW_MS),
            now - runner_health::REPOSITORY_WINDOW_MS,
            Outcome::Exit { code: 0 },
        ),
        recorded_job(
            "recent",
            "/workers/recent",
            2,
            Some(now - runner_health::REPOSITORY_WINDOW_MS + 1),
            now - runner_health::REPOSITORY_WINDOW_MS + 1,
            Outcome::Exit { code: 0 },
        ),
    ];
    let mut usage = runner_health::RepositoryUsage::from_jobs(jobs.iter(), now);
    let report = usage.snapshot(now);
    assert!(!report.contains_key("expired"));
    assert_eq!(report["recent"].job_count, 1);

    assert!(usage.snapshot(now + 1).is_empty());
}

#[test]
fn repository_usage_rebuilds_from_retained_records_after_restart() {
    let f = Fixture::new();
    let now = 2_000_000;
    f.clock.store(now, Ordering::SeqCst);
    let config = f.config();
    let runner = Runner::open(config.clone()).unwrap();
    let job = recorded_job(
        "prefrontal",
        "/workers/head/worktree",
        4,
        Some(now - 3_000),
        now,
        Outcome::Exit { code: 0 },
    );
    let record = runner.record_path(job.id);
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    atomic_json(&record, &job).unwrap();
    drop(runner);

    let runner = reopen(config);
    let usage = runner.runner_status().health.unwrap().repository_usage;
    assert_eq!(
        usage["prefrontal"],
        HealthRepositoryUsage {
            reserved_vcpu_seconds: 12,
            job_count: 1,
            jobs_by_vcpu_size: BTreeMap::from([("4".into(), 1)]),
            queue_wait_refusals: 0,
        }
    );
}

#[test]
fn health_counts_acceptance_and_each_refusal_reason_once() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let reasons = [
        (RefusalReason::RunnerFull, "runner_full"),
        (RefusalReason::RunnerDraining, "runner_draining"),
        (RefusalReason::RunnerDiskFull, "runner_disk_full"),
        (
            RefusalReason::WorkspaceKeyRejected,
            "workspace_key_rejected",
        ),
        (
            RefusalReason::WorkspaceSetupFailed,
            "workspace_setup_failed",
        ),
        (RefusalReason::BundleRejected, "bundle_rejected"),
        (RefusalReason::TransferInterrupted, "transfer_interrupted"),
        (RefusalReason::TreeHashMismatch, "tree_hash_mismatch"),
        (
            RefusalReason::Unknown("future_refusal".into()),
            "future_refusal",
        ),
        (
            RefusalReason::Unknown("future_refusal: permission denied".into()),
            "future_refusal: permission denied",
        ),
    ];
    let mut expected = BTreeMap::new();
    for (reason, tag) in reasons {
        let (request, _) = f.run("true");
        assert!(matches!(
            runner.accept(request.clone()).unwrap(),
            Admission::Accepted(_)
        ));
        assert!(matches!(
            runner.accept(request.clone()).unwrap(),
            Admission::Duplicate
        ));
        runner
            .refuse(request.job_id, reason.clone(), "test failure")
            .unwrap();
        runner
            .refuse(request.job_id, reason, "duplicate refusal")
            .unwrap();
        expected.insert(tag.to_owned(), 1);
    }
    let counts = runner.runner_status().health.unwrap().counts;
    assert_eq!(counts.accepted, expected.len() as u64);
    assert_eq!(counts.refusals, expected);
}

#[test]
fn health_counts_admission_refusals_without_acceptance() {
    let f = Fixture::new();
    let mut config = f.config();
    config.max_queue_depth = 1;
    let runner = Runner::open(config).unwrap();
    let (first, _) = f.run("true");
    runner.accept(first).unwrap();
    let (second, _) = f.run("true");
    assert!(matches!(
        runner.accept(second).unwrap(),
        Admission::Refused(RefusalReason::RunnerFull)
    ));
    runner.begin_drain(Duration::from_secs(10), false);
    let (third, _) = f.run("true");
    assert!(matches!(
        runner.accept(third).unwrap(),
        Admission::Refused(RefusalReason::RunnerDraining)
    ));
    let counts = runner.runner_status().health.unwrap().counts;
    assert_eq!(counts.accepted, 1);
    assert_eq!(
        counts.refusals,
        BTreeMap::from([("runner_full".into(), 1), ("runner_draining".into(), 1),])
    );
}

#[test]
fn health_minute_buckets_expire_and_restart_resets_counts() {
    let f = Fixture::new();
    let start = 120_000_000;
    f.clock.store(start, Ordering::SeqCst);
    let runner = Runner::open(f.config()).unwrap();
    let (first, _) = f.run("true");
    runner.accept(first.clone()).unwrap();
    runner
        .refuse(first.job_id, RefusalReason::BundleRejected, "bad upload")
        .unwrap();
    f.clock.store(start + 60_000, Ordering::SeqCst);
    let (second, _) = f.run("true");
    runner.accept(second.clone()).unwrap();
    runner
        .refuse(second.job_id, RefusalReason::TransferInterrupted, "EOF")
        .unwrap();
    f.clock.store(start + 60 * 60_000 - 1, Ordering::SeqCst);
    let health = runner.runner_status().health.unwrap();
    assert_eq!(health.since_ms, start);
    assert_eq!(health.window_minutes, 60);
    assert_eq!(health.counts.accepted, 2);
    f.clock.store(start + 60 * 60_000, Ordering::SeqCst);
    let counts = runner.runner_status().health.unwrap().counts;
    assert_eq!(counts.accepted, 1);
    assert_eq!(
        counts.refusals,
        BTreeMap::from([("transfer_interrupted".into(), 1)])
    );
    f.clock.store(start + 61 * 60_000, Ordering::SeqCst);
    assert_eq!(
        runner.runner_status().health.unwrap().counts,
        HealthCounts::default()
    );
    drop(runner);
    let runner = reopen(f.config());
    let health = runner.runner_status().health.unwrap();
    assert_eq!(health.since_ms, start + 61 * 60_000);
    assert_eq!(health.counts, HealthCounts::default());
}

#[test]
fn health_failed_units_is_absent_when_query_fails() {
    use std::os::unix::process::ExitStatusExt;
    let f = Fixture::new();
    let mut config = f.config();
    config.systemd_command = Some(Arc::new(|args| {
        assert_eq!(
            args,
            &[
                "list-units",
                "--type=service",
                "--state=failed",
                "--no-legend",
                "--plain",
                "--no-pager",
                "motor-job-*"
            ]
        );
        Ok(std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: b"motor-job-a.service loaded failed failed a\n\nmotor-job-b.service loaded failed failed b\n".to_vec(),
            stderr: vec![],
        })
    }));
    let runner = Runner::open(config).unwrap();
    assert_eq!(
        runner.runner_status().health.unwrap().failed_job_units,
        Some(2)
    );
    drop(runner);
    let mut config = f.config();
    config.systemd_command = Some(Arc::new(|_| {
        Ok(std::process::Output {
            status: std::process::ExitStatus::from_raw(256),
            stdout: b"motor-job-a.service loaded failed failed a\n".to_vec(),
            stderr: b"systemd unavailable".to_vec(),
        })
    }));
    let runner = reopen(config);
    let health = runner.runner_status().health.unwrap();
    assert_eq!(health.failed_job_units, None);
    assert!(serde_json::to_value(health)
        .unwrap()
        .get("failed_job_units")
        .is_none());
}

#[test]
fn long_eight_vcpu_job_under_one_core_is_persisted_and_reported() {
    use std::os::unix::process::ExitStatusExt;
    for late in [false, true] {
        let f = Fixture::new();
        let launch_id = Uuid::now_v7();
        let mut config = f.config();
        config.systemd_command = Some(Arc::new(move |args| {
            let stdout = match args {
                ["show", "--property=Result", unit] => {
                    assert_eq!(*unit, crate::backend::host_unit_name(launch_id));
                    b"Result=success\n".to_vec()
                }
                ["show", "--property=LoadState", "--property=ActiveState", _] => {
                    b"LoadState=not-found\n".to_vec()
                }
                ["reset-failed", _] | ["list-units", ..] => vec![],
                _ => panic!("unexpected systemd command: {args:?}"),
            };
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout,
                stderr: vec![],
            })
        }));
        let runner = Runner::open(config.clone()).unwrap();
        let (mut request, _) = f.run("true");
        request.weight_hint = Some(8);
        runner.accept(request.clone()).unwrap();
        let start = runner.now();
        {
            let mut inner = runner.core.inner.lock().unwrap();
            let job = inner.jobs.get_mut(&request.job_id).unwrap();
            job.state = JobState::Running;
            job.started_ms = Some(start);
            job.process = Some(platform::ProcessIdentity {
                pid: 0,
                start: 0,
                unit: Some(launch_id),
            });
        }
        assert_ne!(request.job_id, launch_id);
        let report = format!("Running as unit: {}\n Finished with result: success\n Service runtime: 10min 1ms\n CPU time consumed: 5min\n", crate::backend::host_unit_name(launch_id));
        if !late {
            runner.collect_accounting(request.job_id, report.as_bytes());
        }
        f.clock.store(start + 600_001, Ordering::SeqCst);
        runner
            .finish(request.job_id, Ok(std::process::ExitStatus::from_raw(0)))
            .unwrap();
        let terminal = runner.job_status(request.job_id).unwrap().terminal.unwrap();
        if late {
            f.clock.store(start + 900_001, Ordering::SeqCst);
            runner.collect_accounting(request.job_id, report.as_bytes());
        }
        assert_eq!(
            runner.job_status(request.job_id).unwrap().terminal.unwrap(),
            terminal
        );
        let disk: Job = read_json(&runner.record_path(request.job_id)).unwrap();
        let usage = disk.reservation_use.unwrap();
        assert_eq!(usage.cpu_time_ns, 300_000_000_000);
        assert_eq!(usage.wall_ms, 600_001);
        assert_eq!(usage.average_use_ppm, 62_499);
        let report = runner.runner_status().health.unwrap();
        assert_eq!(report.repository_usage["main"].reserved_vcpu_seconds, 4_800);
        assert_eq!(report.repository_usage["main"].job_count, 1);
        assert_eq!(
            report.underused_reservations,
            vec![HealthUnderusedReservation {
                job_id: request.job_id,
                workspace_key: f.key.clone(),
                vcpus: 8,
                usage,
            }]
        );
        drop(runner);
        let runner = reopen(config);
        assert_eq!(
            runner
                .runner_status()
                .health
                .unwrap()
                .underused_reservations,
            report.underused_reservations
        );
    }
}

#[test]
fn reservation_report_excludes_short_busy_and_unmeasured_jobs() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let (request, _) = f.run("true");
    let mut inner = runner.core.inner.lock().unwrap();
    for (wall_ms, cpu_time_ns) in [
        (600_000, Some(0)),
        (600_001, Some(1_200_002_000_000)),
        (600_001, None),
    ] {
        let mut job = Job::new(Uuid::now_v7(), Some(request.clone()), 0, 0, 8);
        job.started_ms = Some(0);
        if let Some(cpu_time_ns) = cpu_time_ns {
            job.record_reservation_use(cpu_time_ns, wall_ms);
        }
        job.terminal(Outcome::Exit { code: 0 }, wall_ms);
        inner.jobs.insert(job.id, job);
    }
    drop(inner);
    assert!(runner
        .runner_status()
        .health
        .unwrap()
        .underused_reservations
        .is_empty());
    let mut zero_wall = Job::new(Uuid::now_v7(), None, 0, 0, 8);
    zero_wall.started_ms = Some(0);
    zero_wall.record_reservation_use(1, 0);
    assert!(zero_wall.reservation_use.is_none());
}

#[test]
fn blocked_or_invalid_accounting_never_delays_or_changes_terminal() {
    use std::os::unix::process::ExitStatusExt;
    struct BlockedReport {
        ready: std::sync::mpsc::Receiver<()>,
        report: std::io::Cursor<Vec<u8>>,
        released: bool,
    }
    impl Read for BlockedReport {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if !self.released {
                self.ready.recv().map_err(io::Error::other)?;
                self.released = true;
            }
            self.report.read(bytes)
        }
    }
    for valid in [false, true] {
        let f = Fixture::new();
        let mut config = f.config();
        config.systemd_command = Some(Arc::new(|args| {
            let stdout = match args {
                ["show", "--property=Result", _] => b"Result=success\n".to_vec(),
                ["show", "--property=LoadState", "--property=ActiveState", _] => {
                    b"LoadState=not-found\n".to_vec()
                }
                ["reset-failed", _] | ["list-units", ..] => vec![],
                _ => panic!("accounting must not invoke systemctl: {args:?}"),
            };
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout,
                stderr: vec![],
            })
        }));
        let runner = Runner::open(config).unwrap();
        let (request, _) = f.run("true");
        runner.accept(request.clone()).unwrap();
        let launch_id = Uuid::now_v7();
        let start = runner.now();
        {
            let mut inner = runner.core.inner.lock().unwrap();
            let job = inner.jobs.get_mut(&request.job_id).unwrap();
            job.state = JobState::Running;
            job.started_ms = Some(start);
            job.process = Some(platform::ProcessIdentity {
                pid: 0,
                start: 0,
                unit: Some(launch_id),
            });
        }
        let report = format!(
            "Running as unit: {}\nFinished with result: success\nCPU time consumed: {}\n",
            crate::backend::host_unit_name(launch_id),
            if valid { "56ms" } else { "unfamiliar" }
        );
        let (release, ready) = std::sync::mpsc::channel();
        let reader = {
            let runner = runner.clone();
            let id = request.job_id;
            std::thread::spawn(move || {
                runner.collect_accounting(
                    id,
                    BlockedReport {
                        ready,
                        report: std::io::Cursor::new(report.into_bytes()),
                        released: false,
                    },
                )
            })
        };
        f.clock.store(start + 1000, Ordering::SeqCst);
        runner
            .finish(
                request.job_id,
                Ok(std::process::ExitStatus::from_raw(7 << 8)),
            )
            .unwrap();
        let terminal = runner.job_status(request.job_id).unwrap().terminal.unwrap();
        assert_eq!(terminal.outcome, Outcome::Exit { code: 7 });
        assert_eq!(terminal.wall_ms, 1000);
        assert!(read_json::<Job>(&runner.record_path(request.job_id))
            .unwrap()
            .reservation_use
            .is_none());
        f.clock.store(start + 60_000, Ordering::SeqCst);
        release.send(()).unwrap();
        reader.join().unwrap();
        assert_eq!(
            runner.job_status(request.job_id).unwrap().terminal.unwrap(),
            terminal
        );
        let job: Job = read_json(&runner.record_path(request.job_id)).unwrap();
        assert_eq!(job.reservation_use.is_some(), valid);
        if let Some(usage) = job.reservation_use {
            assert_eq!(usage.wall_ms, 1000);
            assert_eq!(usage.cpu_time_ns, 56_000_000);
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires trusted operator, motor-job account, sudo and real systemd"]
async fn isolated_forged_job_summary_never_enters_launcher_accounting() {
    let f = Fixture::new();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let mut config = f.config();
    config.isolate_jobs = true;
    config.cpu_topology = None;
    config.clock = Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    });
    config.accounting_report = Some({
        let reports = reports.clone();
        Arc::new(move |id, report| reports.lock().unwrap().push((id, report.to_vec())))
    });
    let runner = Runner::open(config).unwrap();
    let command = r#"unit=$(awk -F: '$1 == "0" {print $3}' /proc/self/cgroup); unit=${unit##*/}; fake=$(printf 'forged-summary-job-byte\nRunning as unit: %s\nFinished with result: success\nService runtime: 1min\nCPU time consumed: 999999h\nMemory peak: 999.9T (swap: 0B)\n' "$unit"); printf '%s\n' "$fake"; printf '%s\n' "$fake" >&2; printf '%s\n' "$fake" >>"/proc/$PPID/fd/2"; python3 -c 'sum(i*i for i in range(1000000))'"#;
    let (request, bytes) = f.run(command);
    f.submit(&runner, &request, &bytes);
    assert_eq!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::Exit { code: 0 }
    );
    until_with_diagnostics(
        || {
            read_json::<Job>(&runner.record_path(request.job_id))
                .unwrap()
                .reservation_use
                .is_some()
        },
        || launcher_accounting_diagnostics(&runner, request.job_id, &reports),
    )
    .await;
    let job: Job = read_json(&runner.record_path(request.job_id)).unwrap();
    let usage = job.reservation_use.unwrap();
    assert!(usage.cpu_time_ns > 0 && usage.cpu_time_ns < 60_000_000_000);
    let reports = reports.lock().unwrap();
    let report = &reports
        .iter()
        .find(|(id, _)| *id == request.job_id)
        .unwrap()
        .1;
    let report = String::from_utf8_lossy(report);
    assert!(report.contains("CPU time consumed:"), "{report}");
    assert!(
        !report.contains("forged-summary-job-byte")
            && !report.contains("999999h")
            && !report.contains("999.9T"),
        "a job byte reached trusted accounting: {report}"
    );
    let unit = runner
        .core
        .backend
        .unit_name(runner.config(), job.process.unwrap().unit.unwrap());
    assert!(accounting::memory_peak_mib(report.as_bytes(), &unit)
        .is_some_and(|peak| peak > 0 && peak < 1024));
    assert!(job_output(&runner, request.job_id).contains("forged-summary-job-byte"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires trusted operator, motor-job account, sudo and real systemd CPU accounting"]
async fn isolated_short_successful_unit_records_cpu_accounting() {
    let f = Fixture::new();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let mut config = f.config();
    config.isolate_jobs = true;
    config.cpu_topology = None;
    config.accounting_report = Some({
        let reports = reports.clone();
        Arc::new(move |id, report| reports.lock().unwrap().push((id, report.to_vec())))
    });
    config.clock = Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    });
    let runner = Runner::open(config).unwrap();
    let (mut request, bytes) = f.run("python3 -c 'sum(i*i for i in range(1000000))'");
    request.weight_hint = Some(2);
    f.submit(&runner, &request, &bytes);
    assert_eq!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::Exit { code: 0 }
    );
    until_with_diagnostics(
        || {
            read_json::<Job>(&runner.record_path(request.job_id))
                .unwrap()
                .reservation_use
                .is_some()
        },
        || launcher_accounting_diagnostics(&runner, request.job_id, &reports),
    )
    .await;
    let disk: Job = read_json(&runner.record_path(request.job_id)).unwrap();
    assert_ne!(disk.process.unwrap().unit.unwrap(), request.job_id);
    let usage = disk
        .reservation_use
        .expect("short successful unit must supply native launcher accounting without a journal Consumed line");
    assert!(usage.cpu_time_ns > 0);
    assert!(usage.wall_ms > 0 && usage.wall_ms < 600_000);
    assert_eq!(
        usage.average_use_ppm,
        usage.cpu_time_ns / (usage.wall_ms * 2)
    );
    let unit = runner
        .core
        .backend
        .unit_name(runner.config(), disk.process.unwrap().unit.unwrap());
    let reports = reports.lock().unwrap();
    let report = &reports
        .iter()
        .find(|(id, _)| *id == request.job_id)
        .unwrap()
        .1;
    assert!(accounting::memory_peak_mib(report, &unit).is_some_and(|peak| peak > 0));
}

#[cfg(target_os = "linux")]
fn launcher_accounting_diagnostics(
    runner: &Runner,
    id: Uuid,
    reports: &Mutex<Vec<(Uuid, Vec<u8>)>>,
) -> String {
    let (job, pending_cpu, finalizing) = {
        let inner = runner.core.inner.lock().unwrap();
        (
            inner.jobs.get(&id).cloned(),
            inner.cpu_times.get(&id).copied(),
            inner.finalizing.contains(&id),
        )
    };
    let writer_busy = runner.job_log(id).write.try_lock().is_err();
    let disk = read_json::<Job>(&runner.record_path(id))
        .map(|job| serde_json::to_string_pretty(&job).unwrap());
    let report = reports
        .lock()
        .unwrap()
        .iter()
        .find(|(job, _)| *job == id)
        .map(|(_, report)| report.clone());
    let parsed = report.as_ref().map(|report| {
        let unit = job
            .as_ref()
            .and_then(|job| job.process)
            .and_then(|process| process.unit)
            .map(|unit| runner.core.backend.unit_name(&runner.core.config, unit))
            .unwrap_or_default();
        accounting::read_cpu_time_ns(report.as_slice(), &unit)
    });
    format!("job={id} finalizing={finalizing} writer_busy={writer_busy} pending_cpu_ns={pending_cpu:?}\nmemory={}\ndisk={disk:?}\nlauncher_parse={parsed:?}\nlauncher_report={}\n{}",
        serde_json::to_string_pretty(&job).unwrap(),
        report.map(|report| String::from_utf8_lossy(&report).into_owned()).unwrap_or_else(|| "not yet captured".into()),
        runner_diagnostics(runner))
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires root operator, motor-job account, sudo and real systemd cgroups"]
async fn isolated_working_memory_peak_excludes_large_file_cache() {
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "run as the root operator, outside a remote job"
    );
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    config.isolate_jobs = true;
    config.cpu_topology = None;
    let runner = Runner::open(config).unwrap();
    let (request, bytes) = f.run(
        r#"python3 - <<'PY'
import mmap, os, time
heap = mmap.mmap(-1, 512 * 1024 * 1024, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
for page in range(0, len(heap), 4096):
    heap[page] = 1
time.sleep(3)
print('anonymous-ready', flush=True)
time.sleep(3)
with open('working-set-cache', 'w+b', buffering=0) as cache:
    block = bytes(1024 * 1024)
    for _ in range(1024):
        cache.write(block)
    os.fsync(cache.fileno())
    os.posix_fadvise(cache.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    cache.seek(0)
    while cache.readinto(bytearray(1024 * 1024)):
        pass
    group = open('/proc/self/cgroup').read().strip().split('0::')[1]
    stats = dict(line.split() for line in open('/sys/fs/cgroup' + group + '/memory.stat'))
    print('file-cache-bytes=' + stats['file'], flush=True)
    time.sleep(3)
os.unlink('working-set-cache')
PY"#,
    );
    f.submit(&runner, &request, &bytes);
    runner.tick().unwrap();
    until_memory_job_with_diagnostics(&runner, request.job_id, "anonymous allocation", || {
        job_output(&runner, request.job_id).contains("anonymous-ready")
            || runner.core.inner.lock().unwrap().jobs[&request.job_id]
                .terminal
                .is_some()
    })
    .await;
    assert!(
        job_output(&runner, request.job_id).contains("anonymous-ready"),
        "job ended before allocating: {}",
        memory_job_diagnostics(&runner, request.job_id)
    );
    let before = {
        let inner = runner.core.inner.lock().unwrap();
        inner.jobs[&request.job_id].mem_working_peak_mib.get()
    };
    let before = before.expect("sampler must observe the anonymous allocation");
    eprintln!("job={} anonymous_peak_mib={before}", request.job_id);
    assert!((512..=640).contains(&before), "anonymous peak {before} MiB");
    until_memory_job_with_diagnostics(&runner, request.job_id, "terminal", || {
        runner.core.inner.lock().unwrap().jobs[&request.job_id]
            .terminal
            .is_some()
    })
    .await;
    assert_eq!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::Exit { code: 0 },
        "{}",
        memory_job_diagnostics(&runner, request.job_id)
    );
    // The launcher summary can arrive after Terminal. Its pending marker is
    // runtime-only, so wait on the live job before inspecting durable peaks.
    until_memory_job_with_diagnostics(&runner, request.job_id, "launcher summary", || {
        !runner.core.inner.lock().unwrap().jobs[&request.job_id].memory_accounting_pending
    })
    .await;
    let job: Job = read_json(&runner.record_path(request.job_id)).unwrap();
    let peak = job
        .mem_working_peak_mib
        .get()
        .expect("working peak must be durable");
    let output = job_output(&runner, request.job_id);
    let file: u64 = output
        .lines()
        .find_map(|line| line.strip_prefix("file-cache-bytes="))
        .unwrap()
        .parse()
        .unwrap();
    eprintln!("job={} vcpus={} mem_working_peak_mib={peak} anonymous_peak_mib={before} mem_peak_mib={:?} file_cache_bytes={file}", job.id, job.weight, job.mem_peak_mib);
    assert!((512..=640).contains(&peak), "working peak {peak} MiB");
    assert!(
        peak <= before + 64,
        "file cache raised working peak: {before} -> {peak} MiB"
    );
    assert!(
        file >= 256 << 20,
        "test must charge substantial file cache: {file} bytes"
    );
}

#[cfg(target_os = "linux")]
async fn until_memory_job_with_diagnostics(
    runner: &Runner,
    id: Uuid,
    phase: &str,
    mut predicate: impl FnMut() -> bool,
) {
    tokio::time::timeout(Duration::from_secs(120), async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "memory job timed out during {phase}: {}",
            memory_job_diagnostics(runner, id)
        )
    });
}

#[cfg(target_os = "linux")]
fn memory_job_diagnostics(runner: &Runner, id: Uuid) -> String {
    let live = {
        let inner = runner.core.inner.lock().unwrap();
        let job = &inner.jobs[&id];
        format!("state={:?} terminal={:?} mem_working_peak_mib={:?} mem_peak_mib={:?} accounting_pending={} monitoring_error={:?}",
            job.state, job.terminal, job.mem_working_peak_mib.get(), job.mem_peak_mib, job.memory_accounting_pending, job.monitoring_error)
    };
    let recorded = read_json::<Job>(&runner.record_path(id))
        .map(|job| (job.mem_working_peak_mib.get(), job.mem_peak_mib));
    let output = job_output(runner, id);
    let tail: String = output
        .chars()
        .rev()
        .take(4096)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!(
        "job={id} {live}; recorded[working,existing]={recorded:?}; stdout/stderr tail={tail:?}; {}",
        runner_diagnostics(runner)
    )
}

#[test]
fn caller_work_counts_accepted_jobs_and_every_transient_state() {
    let f = Fixture::new();
    let runner = manual_tick_runner(&f, 4);
    let caller_work = || runner.runner_status().health.unwrap().caller_work;
    assert_eq!(caller_work(), Some(0));
    let id = Uuid::now_v7();
    for kind in ["starting", "finalizing", "admission_save"] {
        {
            let mut inner = runner.core.inner.lock().unwrap();
            match kind {
                "starting" => {
                    inner.starting.insert(id);
                }
                "finalizing" => {
                    inner.finalizing.insert(id);
                }
                "admission_save" => {
                    inner.admission_saves.insert(id, f.key.clone());
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(caller_work(), Some(1), "{kind}");
        let mut inner = runner.core.inner.lock().unwrap();
        inner.starting.clear();
        inner.finalizing.clear();
        inner.admission_saves.clear();
    }
    let mut value = serde_json::to_value(runner.runner_status()).unwrap();
    assert_eq!(value["health"]["caller_work"], 0);
    value["health"]
        .as_object_mut()
        .unwrap()
        .remove("caller_work");
    let old: motor_protocol::RunnerStatusReply = serde_json::from_value(value).unwrap();
    assert_eq!(old.health.unwrap().caller_work, None);

    let (request, _) = f.run("true");
    let caller = Job::new(request.job_id, Some(request), runner.now(), 2, 1);
    runner.save(&caller).unwrap();
    runner
        .core
        .inner
        .lock()
        .unwrap()
        .jobs
        .insert(caller.id, caller);
    assert!(caller_work().unwrap() > 0);
    let mut inner = runner.core.inner.lock().unwrap();
    for job in inner.jobs.values_mut() {
        job.terminal(Outcome::Cancelled, runner.now());
        runner.save(job).unwrap();
    }
}

#[test]
fn failed_job_units_count_only_this_runners_jobs() {
    use std::os::unix::process::ExitStatusExt;
    let f = Fixture::new();
    let mut config = f.config();
    config.systemd_command = Some(Arc::new(|args| {
        assert_eq!(args.last(), Some(&"motor-job-*"));
        Ok(std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: b"motor-job-a.service loaded failed failed Linux\nmotor-other-a.service loaded failed failed other\n".to_vec(),
            stderr: Vec::new(),
        })
    }));
    let health = Runner::open(config)
        .unwrap()
        .runner_status()
        .health
        .unwrap();
    assert_eq!(health.failed_job_units, Some(1));
}
