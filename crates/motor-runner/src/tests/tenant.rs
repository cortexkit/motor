use super::*;
use motor_protocol::{LeasePurpose, RefusedCause, TenantEventKind, VerifiedLease};
use tokio::io::DuplexStream;

#[path = "tenant_accounting.rs"]
mod accounting;
#[path = "tenant_cancellation.rs"]
mod cancellation;
#[path = "tenant_memory.rs"]
#[cfg(target_os = "linux")]
mod memory;

#[path = "tenant_cache_write.rs"]
#[cfg(target_os = "linux")]
mod cache_write;
#[cfg(target_os = "linux")]
#[path = "tenant_cache_write_isolated.rs"]
mod cache_write_isolated;
#[path = "tenant_create_only_probe.rs"]
mod create_only_probe;
#[path = "tenant_have_reports.rs"]
mod have_reports;
#[path = "tenant_per_job.rs"]
mod per_job;
#[path = "tenant_write_block.rs"]
mod write_block;

fn open(f: &Fixture) -> Runner {
    let mut config = f.config();
    config.manual_tick = true;
    config.tenant_vm = true;
    Runner::open(config).unwrap()
}
pub(super) fn lease(id: Uuid, purpose: LeasePurpose) -> VerifiedLease {
    VerifiedLease {
        jti: id,
        purpose,
        sub: "acct:test".into(),
        vcpus: 2,
        workspace_key_hash: None,
        mem_mib: Some(16384),
        mem_burst_mib: None,
        mirror_reports: false,
        cache_write: false,
        platform: crate::tenant::host_platform()
            .unwrap_or("unsupported")
            .into(),
        net: false,
        max_s: 30,
        exp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 60,
    }
}
fn hello() -> Frame {
    hello_with_gate_jobs(false)
}
fn hello_with_gate_jobs(gate_jobs: bool) -> Frame {
    Frame::Hello {
        return_paths: false,
        return_chunked_max_bytes: None,
        job_vm_memory_mib: None,
        return_chunked: false,
        queue_move: false,
        sibling_paths: false,
        dependency_deltas: false,
        protocol_version: motor_protocol::PROTOCOL_VERSION,
        started: true,
        default_branch_tip: false,
        gate_jobs,
        platforms: vec![],
    }
}
pub(super) async fn frame(socket: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<Frame> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match motor_protocol::read_frame_async(socket).await.unwrap() {
                Some(Frame::Heartbeat { .. }) => {}
                other => return other,
            }
        }
    })
    .await
    .expect("tenant response timed out")
}
pub(super) async fn connect(
    runner: &Runner,
    lease: VerifiedLease,
) -> (DuplexStream, tokio::task::JoinHandle<io::Result<()>>) {
    connect_with_gate_jobs(runner, lease, false).await
}
async fn connect_with_gate_jobs(
    runner: &Runner,
    lease: VerifiedLease,
    gate_jobs: bool,
) -> (DuplexStream, tokio::task::JoinHandle<io::Result<()>>) {
    let (mut client, server) = tokio::io::duplex(2 * 1024 * 1024);
    let runner = runner.clone();
    let task = tokio::spawn(crate::server::tenant_channel(runner, server));
    motor_protocol::write_frame_async(&mut client, &Frame::VerifiedLease(lease))
        .await
        .unwrap();
    motor_protocol::write_frame_async(&mut client, &hello_with_gate_jobs(gate_jobs))
        .await
        .unwrap();
    assert!(matches!(
        frame(&mut client).await,
        Some(Frame::Hello { gate_jobs: supported, .. }) if supported == gate_jobs
    ));
    (client, task)
}
fn pending(runner: &Runner) -> Vec<motor_protocol::TenantEvent> {
    let log = runner.tenant_events().unwrap();
    let mut events = vec![];
    while let Some(event) = log.first() {
        log.ack(event.event_seq).unwrap();
        events.push(event);
    }
    events
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tenant_memory_comes_from_verified_lease_not_caller_run_fields() {
    use tokio::io::AsyncWriteExt;
    let f = Fixture::new();
    let mut config = f.config();
    config.tenant_vm = true;
    config.manual_tick = true;
    config.slice_budget_probe = Some(Arc::new(|| Ok((64 << 30, None))));
    let runner = Runner::open(config).unwrap();
    for (stated, burst, expected_limit) in [
        (Some(6144), None, 6144 << 20),
        (Some(6144), Some(3072), 9216 << 20),
        (None, None, 16 << 30),
        (None, Some(3072), 16 << 30),
    ] {
        let (mut request, _) = f.run("true");
        request.weight_hint = Some(2);
        request.timeout = Some(30);
        let mut verified = lease(request.job_id, LeasePurpose::Run);
        verified.mem_mib = stated;
        verified.mem_burst_mib = burst;
        let (mut client, task) = connect(&runner, verified).await;
        let mut caller = serde_json::to_value(Frame::Run(request.clone())).unwrap();
        caller["memory_mib"] = serde_json::json!(1024);
        caller["mem_mib"] = serde_json::json!(1024);
        caller["mem_burst_mib"] = serde_json::json!(8192);
        let bytes = serde_json::to_vec(&caller).unwrap();
        client
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .unwrap();
        client.write_all(&bytes).await.unwrap();
        assert!(matches!(frame(&mut client).await, Some(Frame::Accepted(_))));
        let job: Job = read_json(&runner.record_path(request.job_id)).unwrap();
        assert_eq!(job.memory_stated_mib, stated);
        assert_eq!(job.memory_burst_mib, burst.filter(|_| stated.is_some()));
        assert_eq!(runner.job_unit_memory_max(&job), expected_limit);
        drop(client);
        task.await.unwrap().unwrap();
    }
}

#[test]
fn burst_job_record_preserves_attribution_and_job_local_limits_on_reopen() {
    let f = Fixture::new();
    let runner = open(&f);
    let (burst_run, _) = f.run("true");
    let (legacy_run, _) = f.run("true");
    let burst_id = burst_run.job_id;
    let legacy_id = legacy_run.job_id;
    let mut burst_lease = lease(burst_id, LeasePurpose::Run);
    burst_lease.mem_mib = Some(6144);
    burst_lease.mem_burst_mib = Some(3072);
    runner.accept_tenant(burst_run, &burst_lease).unwrap();
    let mut legacy_lease = lease(legacy_id, LeasePurpose::Run);
    legacy_lease.mem_mib = Some(4096);
    runner.accept_tenant(legacy_run, &legacy_lease).unwrap();
    let legacy_bytes = fs::read(runner.record_path(legacy_id)).unwrap();
    let legacy: serde_json::Value = serde_json::from_slice(&legacy_bytes).unwrap();
    assert!(legacy.get("memory_burst_mib").is_none());
    assert!(legacy.get("mem_over_mib_ms").is_none());
    let loaded: Job = serde_json::from_slice(&legacy_bytes).unwrap();
    assert_eq!(serde_json::to_vec(&loaded).unwrap(), legacy_bytes);
    let burst: Job = read_json(&runner.record_path(burst_id)).unwrap();
    assert_eq!(burst.mem_over_mib_ms.as_ref().unwrap().get(), None);
    assert_eq!(
        serde_json::to_value(&burst).unwrap()["mem_over_mib_ms"],
        serde_json::Value::Null
    );
    drop(runner);

    let runner = open(&f);
    let inner = runner.core.inner.lock().unwrap();
    let burst = inner.jobs.get(&burst_id).unwrap();
    let legacy = inner.jobs.get(&legacy_id).unwrap();
    assert_eq!(burst.memory_stated_mib, Some(6144));
    assert_eq!(burst.memory_burst_mib, Some(3072));
    assert_eq!(runner.job_unit_memory_max(burst), 9216 << 20);
    assert_eq!(runner.job_unit_memory_max(legacy), 4096 << 20);
    assert!(legacy.mem_over_mib_ms.is_none());
}

#[test]
fn memory_results_use_shared_fields_and_omit_unknown_values() {
    let mut job = Job::new(Uuid::now_v7(), None, 1, 0, 2);
    job.terminal_ended(Outcome::Exit { code: 0 }, 2);
    let legacy = serde_json::to_value(&job).unwrap();
    for field in [
        "memory_stated_mib",
        "memory_peak_working_mib",
        "memory_over_s",
        "oom_kill",
    ] {
        assert!(legacy["terminal"].get(field).is_none(), "{field}");
    }
    assert!(legacy.get("memory_stated_mib").is_none());
    job.started_ms = Some(1);
    job.memory_stated_mib = Some(6144);
    job.mem_working_peak_mib = serde_json::from_value(serde_json::json!(123)).unwrap();
    job.terminal_ended(Outcome::Exit { code: 0 }, 2);
    let restored: Job = serde_json::from_value(serde_json::to_value(job).unwrap()).unwrap();
    let terminal = restored.terminal.unwrap();
    assert_eq!(terminal.memory_stated_mib(), Some(6144));
    assert_eq!(terminal.memory_peak_working_mib(), Some(123));
    assert_eq!(terminal.memory_over_s(), None);
    assert_eq!(terminal.oom_kill(), None);
}

#[test]
fn finished_successful_unit_keeps_final_summary_peak_in_durable_lifecycle() {
    for (memory_line, expected) in [
        ("Memory peak: 4.2M (swap: 0B)\n", Some(5)),
        // Below the limit, the top of the displayed interval stands: 1.6 GiB.
        ("Memory peak: 1.5G\n", Some(1639)),
        // A 1-vCPU job's unit limit is the 16 GiB floor. Held at it, systemd
        // shows "16.0G"; the interval's top (16487 MiB) is clamped to 16384.
        ("Memory peak: 16.0G\n", Some(16384)),
        ("", None),
        ("Memory peak: n/a\n", None),
    ] {
        let f = Fixture::new();
        let runner = open(&f);
        let id = Uuid::now_v7();
        let now = runner.now();
        let mut job = Job::new(id, None, now, 0, 1);
        job.started_ms = Some(now);
        job.process = Some(platform::ProcessIdentity {
            pid: 0,
            start: 0,
            unit: Some(id),
        });
        job.memory_accounting_pending = true;
        job.mem_working_peak_mib = serde_json::from_value(serde_json::json!(3)).unwrap();
        job.remote_cache_totals = Some(motor_protocol::RemoteCacheTotals {
            hits: 7,
            misses: 3,
            errors: 1,
            ..Default::default()
        });
        job.execution_ended_ms = Some(now + 100);
        job.terminal_ended(Outcome::Exit { code: 0 }, now + 100);
        runner.tenant_events().unwrap().admit(id).unwrap();
        runner.save(&job).unwrap();
        runner.core.inner.lock().unwrap().jobs.insert(id, job);
        assert!(pending(&runner)
            .iter()
            .all(|e| e.event != TenantEventKind::Terminal));
        // A finished unit can already be unloaded. Its separate launcher's
        // final summary remains available without any post-exit systemctl query.
        let unit = runner.core.backend.unit_name(runner.config(), id);
        let report = format!("Running as unit: {unit}; invocation ID: a7ad6ff018994eb4b96f81c0ca2798c8\nFinished with result: success\nCPU time consumed: 95ms\n{memory_line}");
        runner.collect_accounting(id, report.as_bytes());
        let disk: Job = read_json(&runner.record_path(id)).unwrap();
        assert_eq!(disk.mem_peak_mib, expected);
        assert_eq!(disk.mem_working_peak_mib.get(), Some(3));
        assert_eq!(
            disk.remote_cache_totals,
            Some(motor_protocol::RemoteCacheTotals {
                hits: 7,
                misses: 3,
                errors: 1,
                ..Default::default()
            })
        );
        assert!(!disk.memory_accounting_pending);
        assert_eq!(disk.terminal.unwrap().outcome, Outcome::Exit { code: 0 });
        let events = pending(&runner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, TenantEventKind::Terminal);
        assert_eq!(events[0].mem_peak_mib, expected);
        assert_eq!(events[0].mem_working_peak_mib, Some(3));
        assert_eq!(events[0].remote_cache_totals, disk.remote_cache_totals);
        let counts = runner.core.health.lock().unwrap().counts(runner.now());
        assert_eq!(
            counts.memory_peak_unavailable,
            u64::from(expected.is_none())
        );
        runner.collect_accounting(id, report.as_bytes());
        assert!(pending(&runner).is_empty());
        assert_eq!(
            runner
                .core
                .health
                .lock()
                .unwrap()
                .counts(runner.now())
                .memory_peak_unavailable,
            counts.memory_peak_unavailable
        );
    }
}

#[tokio::test]
async fn tenant_first_frame_is_strict_and_local_ssh_still_uses_hello() {
    let f = Fixture::new();
    let runner = open(&f);
    for first in [
        serde_json::json!({"type":"future_frame"}),
        serde_json::to_value(hello()).unwrap(),
    ] {
        let (mut client, server) = tokio::io::duplex(4096);
        let task = tokio::spawn(crate::server::tenant_channel(runner.clone(), server));
        let bytes = serde_json::to_vec(&first).unwrap();
        use tokio::io::AsyncWriteExt;
        client
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .await
            .unwrap();
        client.write_all(&bytes).await.unwrap();
        assert!(frame(&mut client).await.is_none());
        task.await.unwrap().unwrap();
    }
    assert!(pending(&runner).is_empty());
    let (socket_path, task) = super::listener(&f, &runner);
    let mut socket = tokio::net::UnixStream::connect(&*socket_path)
        .await
        .unwrap();
    motor_protocol::write_frame_async(&mut socket, &hello())
        .await
        .unwrap();
    loop {
        if matches!(
            motor_protocol::read_frame_async(&mut socket).await.unwrap(),
            Some(Frame::Hello { .. })
        ) {
            break;
        }
    }
    task.abort();
}

#[test]
fn working_peak_job_json_is_optional_and_ignored_by_old_record_readers() {
    #[derive(serde::Deserialize)]
    struct OldJob {
        id: Uuid,
        terminal: Option<TerminalRecord>,
    }
    let id = Uuid::now_v7();
    let mut job = Job::new(id, None, 1, 0, 1);
    job.terminal_ended(Outcome::Exit { code: 0 }, 2);
    let old_json = serde_json::to_value(&job).unwrap();
    assert!(old_json.get("mem_working_peak_mib").is_none());
    assert!(serde_json::from_value::<Job>(old_json)
        .unwrap()
        .mem_working_peak_mib
        .is_unknown());
    job.mem_working_peak_mib = serde_json::from_value(serde_json::json!(513)).unwrap();
    let new_json = serde_json::to_value(&job).unwrap();
    assert_eq!(new_json["mem_working_peak_mib"], 513);
    assert!(new_json["terminal"].get("mem_working_peak_mib").is_none());
    let old: OldJob = serde_json::from_value(new_json).unwrap();
    assert_eq!(old.id, id);
    assert_eq!(old.terminal.unwrap(), job.terminal.unwrap());
}

#[tokio::test]
async fn tenant_connection_without_event_log_returns_error_instead_of_panicking() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let (client, task) = connect(&runner, lease(Uuid::now_v7(), LeasePurpose::Run)).await;
    drop(client);
    let error = task
        .await
        .expect("connection task must not panic")
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("tenant event log is not configured"));
}

#[tokio::test]
async fn tenant_mismatch_refuses_without_admission() {
    let f = Fixture::new();
    let runner = open(&f);
    for case in 0..8 {
        let (mut run, _) = f.run("true");
        run.weight_hint = Some(2);
        run.timeout = Some(30);
        run.platform = None;
        run.network = None;
        let mut token = lease(run.job_id, LeasePurpose::Run);
        match case {
            0 => run.weight_hint = None,
            1 => run.weight_hint = Some(1),
            2 => run.network = Some(Network::Outbound),
            3 => token.net = true,
            4 => run.platform = Some(Platform::Windows),
            5 => run.timeout = None,
            6 => run.timeout = Some(31),
            7 => token.platform = "windows".into(),
            _ => unreachable!(),
        }
        let (mut client, task) = connect(&runner, token).await;
        motor_protocol::write_frame_async(&mut client, &Frame::Run(run.clone()))
            .await
            .unwrap();
        assert!(
            matches!(frame(&mut client).await, Some(Frame::Refusal(r)) if r.reason == RefusalReason::RequestRejected)
        );
        assert!(frame(&mut client).await.is_none());
        task.await.unwrap().unwrap();
        assert!(!runner.has_job_record(run.job_id));
        let events = pending(&runner);
        assert_eq!(events.len(), 1);
        assert_eq!(
            (events[0].event, events[0].jti, events[0].cause),
            (
                TenantEventKind::Refused,
                Some(run.job_id),
                Some(RefusedCause::Mismatch)
            )
        );
    }
}

#[tokio::test]
async fn tenant_activation_drain_is_refused_for_run_and_attach_leases() {
    for purpose in [LeasePurpose::Run, LeasePurpose::Attach] {
        let f = Fixture::new();
        let runner = open(&f);
        let id = Uuid::now_v7();
        let (mut client, task) = connect(&runner, lease(id, purpose)).await;
        motor_protocol::write_frame_async(&mut client, &Frame::DrainForActivation)
            .await
            .unwrap();
        assert!(frame(&mut client).await.is_none());
        task.await.unwrap().unwrap();
        assert!(!runner.is_draining());
        assert!(!runner.has_job_record(id));
    }
}

#[tokio::test]
async fn tenant_operations_fail_closed_without_job_changes() {
    let f = Fixture::new();
    let runner = open(&f);
    let (run, _) = f.run("true");
    let id = run.job_id;
    let other = Uuid::now_v7();
    let forbidden = vec![
        Frame::Status,
        Frame::Resume,
        Frame::DrainForActivation,
        Frame::Drain {
            deadline_s: 1,
            exit_after: false,
        },
        Frame::JobStatus { job_id: other },
        Frame::Withdraw {
            job_id: other,
            reason: None,
            spill: false,
        },
        Frame::Cancel(CancelRequest::new(other)),
        Frame::Run(run.clone()),
        Frame::Drop(DropRequest::new(f.key.clone())),
        Frame::Prepare(Prepare {
            transfer_id: other,
            workspace_key: run.workspace_key.clone(),
            workspace_kind: None,
            repository_root: run.repository_root.clone(),
            base_commit: run.snapshot_commit.clone(),
            integration_tip: run.integration_tip.clone(),
            siblings: vec![],
            bundles: vec![],
            git_dependencies: vec![],
        }),
        Frame::Have {
            repositories: vec![],
            git_dependencies: vec![],
        },
    ];
    for operation in forbidden {
        let (mut client, task) = connect(&runner, lease(id, LeasePurpose::Attach)).await;
        motor_protocol::write_frame_async(&mut client, &operation)
            .await
            .unwrap();
        assert!(frame(&mut client).await.is_none());
        task.await.unwrap().unwrap();
        assert!(!runner.has_job_record(id));
        assert!(
            pending(&runner).is_empty(),
            "attach leases never reserve or settle"
        );
    }
    let (mut client, task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
    motor_protocol::write_frame_async(&mut client, &Frame::Status)
        .await
        .unwrap();
    assert!(frame(&mut client).await.is_none());
    task.await.unwrap().unwrap();
    assert_eq!(pending(&runner)[0].cause, Some(RefusedCause::Disconnect));
}

#[tokio::test]
async fn tenant_attach_keeps_serving_after_connect_expiry_and_allows_repeated_queries() {
    let f = Fixture::new();
    let runner = open(&f);
    let (run, _) = f.run("true");
    let id = run.job_id;
    assert!(matches!(
        runner.accept(run).unwrap(),
        Admission::Accepted(_)
    ));
    let mut token = lease(id, LeasePurpose::Attach);
    token.exp = 1;
    let (mut client, task) = connect(&runner, token).await;
    for _ in 0..2 {
        motor_protocol::write_frame_async(&mut client, &Frame::JobStatus { job_id: id })
            .await
            .unwrap();
        assert!(
            matches!(frame(&mut client).await, Some(Frame::JobStatusReply(status)) if status.job_id == id)
        );
    }
    drop(client);
    task.await.unwrap().unwrap();
    assert!(pending(&runner).is_empty());
}

#[tokio::test]
async fn tenant_rejection_disconnect_and_expiry_are_distinct() {
    let f = Fixture::new();
    let runner = open(&f);
    let (mut run, _) = f.run("true");
    run.weight_hint = Some(2);
    run.timeout = Some(30);
    run.platform = None;
    run.network = None;
    let (client, task) = connect(&runner, lease(run.job_id, LeasePurpose::Run)).await;
    drop(client);
    task.await.unwrap().unwrap();
    assert_eq!(pending(&runner)[0].cause, Some(RefusedCause::Disconnect));
    let mut expired = lease(run.job_id, LeasePurpose::Run);
    expired.exp = 1;
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(crate::server::tenant_channel(runner.clone(), server));
    motor_protocol::write_frame_async(&mut client, &Frame::VerifiedLease(expired))
        .await
        .unwrap();
    assert!(matches!(
        frame(&mut client).await,
        Some(Frame::Refusal(refusal))
            if refusal.job_id == Some(run.job_id)
                && refusal.reason == RefusalReason::RequestRejected
                && refusal.detail.as_deref() == Some("lease expired before runner admission")
    ));
    assert!(frame(&mut client).await.is_none());
    task.await.unwrap().unwrap();
    assert_eq!(pending(&runner)[0].cause, Some(RefusedCause::Expired));
    assert!(!runner.has_job_record(run.job_id));
}

// Only Linux hosts provide a tenant VM platform, so only they can reach the
// valid-run lease path whose drain refusal this test exercises.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tenant_drain_refuses_a_supported_run_lease() {
    let f = Fixture::new();
    let runner = open(&f);
    let (mut run, _) = f.run("true");
    run.weight_hint = Some(2);
    run.timeout = Some(30);
    run.platform = None;
    run.network = None;
    runner.begin_drain(Duration::from_secs(30), false);
    let (mut client, task) = connect(&runner, lease(run.job_id, LeasePurpose::Run)).await;
    motor_protocol::write_frame_async(&mut client, &Frame::Run(run))
        .await
        .unwrap();
    assert!(
        matches!(frame(&mut client).await, Some(Frame::Refusal(r)) if r.reason == RefusalReason::RunnerDraining)
    );
    assert!(frame(&mut client).await.is_none());
    task.await.unwrap().unwrap();
    assert_eq!(pending(&runner)[0].cause, Some(RefusedCause::Rejected));
}

// Tenant Run admission is Linux-only because host_platform() deliberately
// returns None on hosts that cannot run the tenant VM.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tenant_cut_mid_upload_then_host_cancel_keeps_next_lease_reachable() {
    use tokio::io::AsyncWriteExt;

    let f = Fixture::new();
    let runner = open(&f);
    let (mut run, bundles) = f.run("true");
    run.weight_hint = Some(2);
    run.queue_wait_limit_s = 0;
    run.timeout = Some(30);
    run.platform = None;
    run.network = None;
    let id = run.job_id;
    let (mut client, task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
    motor_protocol::write_frame_async(&mut client, &Frame::Run(run))
        .await
        .unwrap();
    assert!(matches!(frame(&mut client).await, Some(Frame::Accepted(_))));
    let mut chunk = Vec::new();
    motor_protocol::write_frame(
        &mut chunk,
        &Frame::BundleChunk {
            index: 0,
            offset: 0,
            data: BytePayload(bundles[0].clone()),
        },
    )
    .unwrap();
    client.write_all(&chunk[..chunk.len() / 2]).await.unwrap();
    drop(client);
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("cut upload must release its tenant connection")
        .unwrap();
    if let Err(error) = result {
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    // The guest admin channel's cancel operation calls the same runner method,
    // independently of the lost job connection and its incomplete frame.
    runner.cancel(id).unwrap();
    let status = runner.job_status(id).unwrap();
    assert_eq!(
        status.terminal.unwrap().ran,
        Some(motor_protocol::Ran::None)
    );
    let next_id = Uuid::now_v7();
    let (client, task) = connect(&runner, lease(next_id, LeasePurpose::Run)).await;
    assert!(!runner.has_job_record(next_id));
    drop(client);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("next lease must close independently")
        .unwrap()
        .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tenant_accepted_is_admitted_and_withdraw_is_terminal() {
    let f = Fixture::new();
    let runner = open(&f);
    let (mut run, bytes) = f.run("true");
    run.weight_hint = Some(2);
    run.queue_wait_limit_s = 0;
    run.timeout = Some(30);
    run.platform = None;
    run.network = None;
    let id = run.job_id;
    let (mut client, task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
    motor_protocol::write_frame_async(&mut client, &Frame::Run(run))
        .await
        .unwrap();
    assert!(matches!(frame(&mut client).await, Some(Frame::Accepted(_))));
    for (index, bytes) in bytes.into_iter().enumerate() {
        motor_protocol::write_frame_async(
            &mut client,
            &Frame::BundleChunk {
                index: index as u32,
                offset: 0,
                data: BytePayload(bytes),
            },
        )
        .await
        .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while runner.job_status(id).unwrap().state != "queued" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let events = pending(&runner);
    assert_eq!(
        events.iter().map(|e| e.event).collect::<Vec<_>>(),
        [TenantEventKind::Admitted]
    );
    motor_protocol::write_frame_async(
        &mut client,
        &Frame::Withdraw {
            job_id: id,
            reason: None,
            spill: false,
        },
    )
    .await
    .unwrap();
    loop {
        match frame(&mut client).await {
            Some(Frame::Output(_)) => {}
            Some(Frame::WithdrawReply {
                outcome: motor_protocol::WithdrawOutcome::Withdrawn,
            }) => break,
            other => panic!("expected withdrawal acknowledgement, got {other:?}"),
        }
    }
    loop {
        match frame(&mut client).await {
            Some(Frame::Output(_)) => {}
            Some(Frame::Terminal(record)) => {
                assert!(matches!(record.outcome, Outcome::RefusedBeforeStart { .. }));
                break;
            }
            other => panic!("expected withdrawal terminal, got {other:?}"),
        }
    }
    assert_eq!(
        pending(&runner).iter().map(|e| e.event).collect::<Vec<_>>(),
        [TenantEventKind::Terminal]
    );
    task.await.unwrap().unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tenant_gated_run_gets_permits_before_an_older_queued_worker() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    config.tenant_vm = true;
    config.max_weight = 2;
    config.cpu_topology = Some(CpuTopology::new((0..2).map(|cpu| vec![cpu]).collect()).unwrap());
    let runner = Runner::open(config).unwrap();
    let mut clients = Vec::new();
    let mut ids = Vec::new();
    for gate in [false, true] {
        let (mut run, bundles) = f.run("true");
        run.weight_hint = Some(2);
        run.timeout = Some(30);
        run.network = None;
        run.platform = None;
        run.gate_job = gate;
        let id = run.job_id;
        let (mut client, task) =
            connect_with_gate_jobs(&runner, lease(id, LeasePurpose::Run), gate).await;
        motor_protocol::write_frame_async(&mut client, &Frame::Run(run))
            .await
            .unwrap();
        assert!(matches!(frame(&mut client).await, Some(Frame::Accepted(_))));
        for (index, bytes) in bundles.into_iter().enumerate() {
            motor_protocol::write_frame_async(
                &mut client,
                &Frame::BundleChunk {
                    index: index as u32,
                    offset: 0,
                    data: BytePayload(bytes),
                },
            )
            .await
            .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while runner.job_status(id).unwrap().state != "queued" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        ids.push(id);
        clients.push((client, task));
    }
    {
        let mut inner = runner.core.inner.lock().unwrap();
        assert!(!inner.jobs[&ids[0]].gate_job());
        assert!(inner.jobs[&ids[1]].gate_job());
        assert!(inner.jobs[&ids[0]].order < inner.jobs[&ids[1]].order);
        runner.dispatch(&mut inner, runner.now()).unwrap();
        assert_eq!(inner.starting, BTreeSet::from([ids[1]]));
        assert!(inner.jobs[&ids[0]].setup_ms.is_none());
    }
    for (_, task) in clients {
        task.abort();
        let _ = task.await;
    }
}

#[tokio::test]
async fn tenant_event_channel_replays_unacked_frames_in_order() {
    let f = Fixture::new();
    let runner = open(&f);
    let id = Uuid::now_v7();
    let log = runner.tenant_events().unwrap();
    log.refused(id, RefusedCause::Disconnect).unwrap();
    log.admit(id).unwrap();
    let first = log.first().unwrap();
    for _ in 0..2 {
        let (mut client, server) = tokio::io::duplex(4096);
        let r = runner.clone();
        let task = tokio::spawn(async move { crate::tenant::event_session(&r, server).await });
        assert_eq!(frame(&mut client).await, Some(Frame::Event(first.clone())));
        drop(client);
        assert!(task.await.unwrap().is_err());
        assert_eq!(log.first().unwrap(), first);
    }
    let (mut client, server) = tokio::io::duplex(4096);
    let r = runner.clone();
    let task = tokio::spawn(async move { crate::tenant::event_session(&r, server).await });
    assert_eq!(frame(&mut client).await, Some(Frame::Event(first.clone())));
    motor_protocol::write_frame_async(
        &mut client,
        &Frame::Ack {
            event_seq: first.event_seq,
        },
    )
    .await
    .unwrap();
    let Some(Frame::Event(second)) = frame(&mut client).await else {
        panic!("expected next event")
    };
    assert_eq!(
        (second.event_seq, second.event),
        (first.event_seq + 1, TenantEventKind::Admitted)
    );
    motor_protocol::write_frame_async(
        &mut client,
        &Frame::Ack {
            event_seq: second.event_seq + 1,
        },
    )
    .await
    .unwrap();
    assert!(frame(&mut client).await.is_none());
    assert!(task.await.unwrap().is_err());
    assert_eq!(log.first().unwrap(), second);
}

#[tokio::test]
async fn tenant_event_replay_boundary_precedes_backlog_and_excludes_later_events() {
    use tokio::io::AsyncReadExt;
    let f = Fixture::new();
    let runner = open(&f);
    let log = runner.tenant_events().unwrap();
    let id = Uuid::now_v7();
    log.admit(id).unwrap();
    let (mut client, server) = tokio::io::duplex(4096);
    let r = runner.clone();
    let task = tokio::spawn(async move { crate::tenant::event_session(&r, server).await });
    let len = client.read_u32().await.unwrap();
    let mut bytes = vec![0; len as usize];
    client.read_exact(&mut bytes).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        serde_json::json!({"type":"event_replay","through_seq":1})
    );
    log.refused(Uuid::now_v7(), RefusedCause::Disconnect)
        .unwrap();
    assert!(matches!(
        frame(&mut client).await,
        Some(Frame::Event(TenantEvent { event_seq: 1, .. }))
    ));
    motor_protocol::write_frame_async(&mut client, &Frame::Ack { event_seq: 1 })
        .await
        .unwrap();
    assert!(matches!(
        frame(&mut client).await,
        Some(Frame::Event(TenantEvent { event_seq: 2, .. }))
    ));
    drop(client);
    assert!(task.await.unwrap().is_err());
}

#[tokio::test]
async fn tenant_no_burst_job_keeps_event_channel_lifecycle_only() {
    let f = Fixture::new();
    let runner = open(&f);
    let (mut request, _) = f.run("true");
    request.weight_hint = Some(2);
    request.timeout = Some(30);
    let id = request.job_id;
    let (mut caller, caller_task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
    motor_protocol::write_frame_async(&mut caller, &Frame::Run(request))
        .await
        .unwrap();
    assert!(matches!(frame(&mut caller).await, Some(Frame::Accepted(_))));
    let job: Job = read_json(&runner.record_path(id)).unwrap();
    assert_eq!(job.memory_burst_mib, None);
    pending(&runner);

    let log = runner.tenant_events().unwrap();
    log.refused(Uuid::now_v7(), RefusedCause::Disconnect)
        .unwrap();
    let first = log.first().unwrap();
    log.sample(
        motor_protocol::MemorySample {
            jti: id,
            mem_working_peak_mib: Some(123),
            mem_over_mib_ms: None,
        },
        job.memory_burst_mib,
    );
    log.refused(Uuid::now_v7(), RefusedCause::Mismatch).unwrap();
    let (mut client, server) = tokio::io::duplex(4096);
    let r = runner.clone();
    let task = tokio::spawn(async move { crate::tenant::event_session(&r, server).await });
    assert_eq!(frame(&mut client).await, Some(Frame::Event(first.clone())));
    motor_protocol::write_frame_async(
        &mut client,
        &Frame::Ack {
            event_seq: first.event_seq,
        },
    )
    .await
    .unwrap();
    let Some(Frame::Event(second)) = frame(&mut client).await else {
        panic!("expected the next lifecycle event, not a memory sample")
    };
    assert_eq!(second.event_seq, first.event_seq + 1);
    assert_eq!(second.cause, Some(RefusedCause::Mismatch));
    motor_protocol::write_frame_async(
        &mut client,
        &Frame::Ack {
            event_seq: second.event_seq,
        },
    )
    .await
    .unwrap();
    drop(client);
    assert!(task.await.unwrap().is_err());
    drop(caller);
    caller_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn tenant_memory_samples_flow_during_unacked_lifecycle_and_final_values_survive_reopen() {
    use motor_protocol::MemorySample;
    let f = Fixture::new();
    let runner = open(&f);
    let log = runner.tenant_events().unwrap();
    let id = Uuid::now_v7();
    log.admit(id).unwrap();
    let (mut client, server) = tokio::io::duplex(4096);
    let r = runner.clone();
    let task = tokio::spawn(async move { crate::tenant::event_session(&r, server).await });
    assert!(matches!(frame(&mut client).await, Some(Frame::Event(_))));
    for over in [None, Some(Some(0)), Some(Some(500)), Some(None)] {
        let sample = MemorySample {
            jti: id,
            mem_working_peak_mib: Some(3),
            mem_over_mib_ms: over,
        };
        log.sample(sample.clone(), Some(1));
        assert_eq!(frame(&mut client).await, Some(Frame::MemorySample(sample)));
    }
    assert_eq!(
        log.first().unwrap().event_seq,
        1,
        "samples do not advance lifecycle acks"
    );
    drop(client);
    assert!(task.await.unwrap().is_err());
    let events = pending(&runner);
    assert_eq!(events[0].event, TenantEventKind::Admitted);
    assert!(events[1..]
        .iter()
        .all(|event| event.event == TenantEventKind::Idle));

    for over in [None, Some(None), Some(Some(0)), Some(Some(500))] {
        let id = Uuid::now_v7();
        log.admit(id).unwrap();
        let admitted = log.first().unwrap();
        log.ack(admitted.event_seq).unwrap();
        let mut job = Job::new(id, None, 1, 0, 1);
        job.mem_working_peak_mib = serde_json::from_value(serde_json::json!(3)).unwrap();
        if let Some(value) = over {
            job.memory_burst_mib = Some(1);
            job.mem_over_mib_ms = Some(serde_json::from_value(serde_json::json!(value)).unwrap());
        }
        job.terminal_ended(Outcome::Exit { code: 0 }, 2);
        let job: Job = serde_json::from_slice(&serde_json::to_vec(&job).unwrap()).unwrap();
        runner.save(&job).unwrap();
        let reopened = crate::tenant::EventLog::open(&runner.config().state_dir()).unwrap();
        let terminal = reopened.first().unwrap();
        assert_eq!(terminal.event, TenantEventKind::Terminal);
        assert_eq!(terminal.mem_working_peak_mib, Some(3));
        assert_eq!(terminal.mem_over_mib_ms, over);
        log.ack(terminal.event_seq).unwrap();
    }
}

#[tokio::test]
async fn tenant_retained_records_cannot_be_run_again_in_any_state() {
    let f = Fixture::new();
    let runner = open(&f);
    for state in [
        JobState::AwaitingBundles,
        JobState::Running,
        JobState::Terminal,
    ] {
        let (mut run, _) = f.run("true");
        run.weight_hint = Some(2);
        run.timeout = Some(30);
        let id = run.job_id;
        assert!(matches!(
            runner.accept(run.clone()).unwrap(),
            Admission::Accepted(_)
        ));
        {
            let mut inner = runner.core.inner.lock().unwrap();
            let job = inner.jobs.get_mut(&id).unwrap();
            if state == JobState::Terminal {
                job.terminal(Outcome::Cancelled, runner.now());
            }
            job.state = state;
            runner.save(job).unwrap();
        }
        let before = fs::read(runner.record_path(id)).unwrap();
        let (mut client, task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
        motor_protocol::write_frame_async(&mut client, &Frame::Run(run))
            .await
            .unwrap();
        assert!(frame(&mut client).await.is_none());
        task.await.unwrap().unwrap();
        assert_eq!(fs::read(runner.record_path(id)).unwrap(), before);
        let events = pending(&runner);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].cause, Some(RefusedCause::Disconnect));
        let mut inner = runner.core.inner.lock().unwrap();
        inner
            .jobs
            .get_mut(&id)
            .unwrap()
            .terminal(Outcome::Cancelled, runner.now());
    }
}

// This requires the runner to accept a valid tenant Run lease, which is only
// supported on Linux hosts.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tenant_second_run_after_started_detaches_but_original_finishes() {
    let f = Fixture::new();
    let runner = open(&f);
    let (mut run, bytes) = f.run("sleep 1; printf original");
    run.weight_hint = Some(2);
    run.timeout = Some(30);
    run.platform = None;
    run.network = None;
    let id = run.job_id;
    let (mut client, task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
    motor_protocol::write_frame_async(&mut client, &Frame::Run(run.clone()))
        .await
        .unwrap();
    assert!(matches!(frame(&mut client).await, Some(Frame::Accepted(_))));
    for (index, bytes) in bytes.into_iter().enumerate() {
        motor_protocol::write_frame_async(
            &mut client,
            &Frame::BundleChunk {
                index: index as u32,
                offset: 0,
                data: BytePayload(bytes),
            },
        )
        .await
        .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while runner.job_status(id).unwrap().state != "queued" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    runner.tick().unwrap();
    loop {
        if matches!(frame(&mut client).await, Some(Frame::Started { .. })) {
            break;
        }
    }
    motor_protocol::write_frame_async(&mut client, &Frame::Run(run))
        .await
        .unwrap();
    while frame(&mut client).await.is_some() {}
    task.await.unwrap().unwrap();
    let terminal = terminal(&runner, id).await;
    assert!(matches!(terminal.outcome, Outcome::Exit { code: 0 }));
    let events = pending(&runner);
    assert!(events
        .iter()
        .any(|e| e.event == TenantEventKind::SetupPhase && e.setup.is_some()));
    assert_eq!(
        events
            .iter()
            .map(|e| e.event)
            .filter(|e| *e != TenantEventKind::SetupPhase)
            .collect::<Vec<_>>(),
        [
            TenantEventKind::Admitted,
            TenantEventKind::Started,
            TenantEventKind::Terminal
        ]
    );
}

// This requires the runner to accept a valid tenant Run lease, which is only
// supported on Linux hosts.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tenant_failed_accepted_write_is_not_admitted_and_can_reconnect() {
    use std::{
        pin::Pin,
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Poll, Waker},
    };
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    #[derive(Default)]
    struct Gate {
        blocked: AtomicBool,
        release: AtomicBool,
        waker: Mutex<Option<Waker>>,
    }
    struct BrokenAccepted {
        socket: DuplexStream,
        gate: Arc<Gate>,
    }
    impl AsyncRead for BrokenAccepted {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.socket).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for BrokenAccepted {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if buf
                .windows(b"\"type\":\"accepted\"".len())
                .any(|window| window == b"\"type\":\"accepted\"")
            {
                *self.gate.waker.lock().unwrap() = Some(cx.waker().clone());
                self.gate.blocked.store(true, Ordering::SeqCst);
                if self.gate.release.load(Ordering::SeqCst) {
                    return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
                }
                return Poll::Pending;
            }
            Pin::new(&mut self.socket).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.socket).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.socket).poll_shutdown(cx)
        }
    }
    let f = Fixture::new();
    let runner = open(&f);
    let (mut run, _) = f.run("true");
    run.weight_hint = Some(2);
    run.timeout = Some(30);
    run.network = None;
    run.platform = None;
    let id = run.job_id;
    let gate = Arc::new(Gate::default());
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(crate::server::tenant_channel(
        runner.clone(),
        BrokenAccepted {
            socket: server,
            gate: gate.clone(),
        },
    ));
    motor_protocol::write_frame_async(
        &mut client,
        &Frame::VerifiedLease(lease(id, LeasePurpose::Run)),
    )
    .await
    .unwrap();
    motor_protocol::write_frame_async(&mut client, &hello())
        .await
        .unwrap();
    assert!(matches!(
        frame(&mut client).await,
        Some(Frame::Hello { .. })
    ));
    motor_protocol::write_frame_async(&mut client, &Frame::Run(run))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !gate.blocked.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        pending(&runner).is_empty(),
        "accepted is still blocked on the actual writer"
    );
    gate.release.store(true, Ordering::SeqCst);
    gate.waker.lock().unwrap().take().unwrap().wake();
    task.await.unwrap().unwrap();
    assert!(!runner.has_job_record(id));
    assert_eq!(
        pending(&runner)
            .iter()
            .map(|e| (e.event, e.cause))
            .collect::<Vec<_>>(),
        [(TenantEventKind::Refused, Some(RefusedCause::Disconnect))]
    );
    let (client, task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
    drop(client);
    task.await.unwrap().unwrap();
    assert_eq!(pending(&runner)[0].cause, Some(RefusedCause::Disconnect));
}

#[tokio::test]
async fn tenant_wrong_architecture_refuses_before_admission() {
    let f = Fixture::new();
    let runner = open(&f);
    let (mut run, _) = f.run("true");
    run.weight_hint = Some(2);
    run.timeout = Some(30);
    run.platform = Some(Platform::Linux);
    let mut token = lease(run.job_id, LeasePurpose::Run);
    token.platform = if cfg!(target_arch = "aarch64") {
        "linux-x64"
    } else {
        "linux-arm64"
    }
    .into();
    assert!(!crate::tenant::matches(
        crate::tenant::host_platform(),
        &token,
        &run
    ));
    let (mut client, task) = connect(&runner, token).await;
    motor_protocol::write_frame_async(&mut client, &Frame::Run(run.clone()))
        .await
        .unwrap();
    assert!(
        matches!(frame(&mut client).await, Some(Frame::Refusal(refusal)) if refusal.reason == RefusalReason::RequestRejected)
    );
    task.await.unwrap().unwrap();
    assert!(!runner.has_job_record(run.job_id));
    let events = pending(&runner);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].cause, Some(RefusedCause::Mismatch));
}

#[test]
fn tenant_compile_target_determines_lease_platform() {
    let expected = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x64")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("linux-arm64")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("macos-arm64")
    } else {
        None
    };
    assert_eq!(crate::tenant::host_platform(), expected);
    let f = Fixture::new();
    let (mut run, _) = f.run("true");
    run.weight_hint = Some(2);
    run.timeout = Some(30);
    run.platform = (expected == Some("macos-arm64")).then_some(Platform::Macos);
    let mut token = lease(run.job_id, LeasePurpose::Run);
    assert_eq!(
        crate::tenant::matches(expected, &token, &run),
        expected.is_some()
    );
    token.platform = "linux".into();
    assert!(!crate::tenant::matches(expected, &token, &run));
}

// This exercises the Linux tenant checkout and its return paths.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn return_paths_tenant_cap_one_returns_failure_before_real_terminal_and_replays() {
    let f = Fixture::new();
    let runner = open(&f);
    let (mut request, bytes) = f.run("printf xy > returned; exit 17");
    request.return_paths = vec![format!("{}/returned", f.key)];
    request.return_max_bytes = 1;
    request.timeout = Some(30);
    request.weight_hint = Some(2);
    let id = request.job_id;
    let (mut socket, task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
    write_frame_async(&mut socket, &Frame::Run(request.clone()))
        .await
        .unwrap();
    assert!(matches!(frame(&mut socket).await, Some(Frame::Accepted(_))));
    for (index, data) in bytes.iter().enumerate() {
        write_frame_async(
            &mut socket,
            &Frame::BundleChunk {
                index: index as u32,
                offset: 0,
                data: BytePayload(data.clone()),
            },
        )
        .await
        .unwrap();
    }
    until(|| runner.job_status(id).unwrap().state == "queued").await;
    runner.tick().unwrap();
    let mut returned = None;
    loop {
        match frame(&mut socket).await.unwrap() {
            Frame::ReturnResult(result) => returned = Some(result),
            Frame::Terminal(t) => {
                assert_eq!(t.outcome, Outcome::Exit { code: 17 });
                assert_eq!(t.ran, Some(Ran::Remote));
                break;
            }
            _ => {}
        }
    }
    let result = returned.unwrap();
    assert_eq!(result.returned_files, None);
    assert_eq!(
        result.return_paths_failed,
        Some(ReturnPathsFailed {
            measured_bytes: 2,
            cap_bytes: 1,
            cause: ReturnFailureCause::OverCap
        })
    );
    drop(socket);
    task.await.unwrap().unwrap();
    let (mut socket, task) = connect(&runner, lease(id, LeasePurpose::Attach)).await;
    write_frame_async(
        &mut socket,
        &Frame::Attach(AttachRequest::new(id, result.seq)),
    )
    .await
    .unwrap();
    assert_eq!(frame(&mut socket).await, Some(Frame::ReturnResult(result)));
    assert!(matches!(frame(&mut socket).await, Some(Frame::Terminal(_))));
    drop(socket);
    task.await.unwrap().unwrap();
}

// Hosted jobs run this same runner code over the tenant socket; chunked
// returned files must reach the host relay there too, on the run and on a
// later attach.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn return_chunked_tenant_sends_chunks_and_manifest_before_terminal_and_replays() {
    let f = Fixture::new();
    let runner = open(&f);
    let (mut request, bytes) = f.run("head -c 600000 /dev/urandom > returned; exit 17");
    request.return_paths = vec![format!("{}/returned", f.key)];
    request.return_max_bytes = RETURN_CHUNKED_MAX_BYTES_CAP;
    request.return_chunked = true;
    request.timeout = Some(30);
    request.weight_hint = Some(2);
    let id = request.job_id;
    let (mut socket, task) = connect(&runner, lease(id, LeasePurpose::Run)).await;
    write_frame_async(&mut socket, &Frame::Run(request.clone()))
        .await
        .unwrap();
    assert!(matches!(frame(&mut socket).await, Some(Frame::Accepted(_))));
    for (index, data) in bytes.iter().enumerate() {
        write_frame_async(
            &mut socket,
            &Frame::BundleChunk {
                index: index as u32,
                offset: 0,
                data: BytePayload(data.clone()),
            },
        )
        .await
        .unwrap();
    }
    until(|| runner.job_status(id).unwrap().state == "queued").await;
    runner.tick().unwrap();
    let mut returned = Vec::new();
    loop {
        match frame(&mut socket).await.unwrap() {
            frame @ (Frame::ReturnChunk(_) | Frame::ReturnManifest(_)) => returned.push(frame),
            Frame::ReturnResult(_) => panic!("chunked request got return_result"),
            Frame::Terminal(t) => {
                assert_eq!(t.outcome, Outcome::Exit { code: 17 });
                break;
            }
            _ => {}
        }
    }
    let Some(Frame::ReturnManifest(manifest)) = returned.last().cloned() else {
        panic!("manifest precedes the terminal: {returned:?}")
    };
    let mut assembler = ReturnAssembler::new(&request.return_paths, RETURN_CHUNKED_MAX_BYTES_CAP);
    let mut received = Vec::new();
    for frame in &returned[..returned.len() - 1] {
        let Frame::ReturnChunk(chunk) = frame else {
            panic!("only chunks before the manifest")
        };
        received.extend_from_slice(assembler.accept_chunk(chunk).unwrap());
    }
    assert!(assembler.finish(&manifest).unwrap()[0].is_returned());
    assert_eq!(
        received,
        fs::read(Path::new(&f.key).join("returned")).unwrap()
    );
    drop(socket);
    task.await.unwrap().unwrap();
    let (mut socket, task) = connect(&runner, lease(id, LeasePurpose::Attach)).await;
    let Frame::ReturnChunk(first) = &returned[0] else {
        unreachable!()
    };
    write_frame_async(
        &mut socket,
        &Frame::Attach(AttachRequest::new(id, first.seq)),
    )
    .await
    .unwrap();
    for expected in &returned {
        assert_eq!(frame(&mut socket).await.as_ref(), Some(expected));
    }
    assert!(matches!(frame(&mut socket).await, Some(Frame::Terminal(_))));
    drop(socket);
    task.await.unwrap().unwrap();
}
