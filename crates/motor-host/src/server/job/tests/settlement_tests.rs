use super::*;
use crate::state::settlement::{StopCause, Winner};
use motor_lease::{OomKill, UsageOutcome};
use motor_protocol::{TenantEvent, TenantEventKind};
use motor_vm_helper::job::ExitReport;

fn event(job: &str, seq: u64, kind: TenantEventKind) -> TenantEvent {
    serde_json::from_value(json!({"type":"event","event_seq":seq,"event":kind,"jti":job})).unwrap()
}

#[test]
fn replayed_job_start_does_not_trigger_the_runtime_backstop() {
    for replay_through in [1, 2] {
        let (runtime, fake, _) = fixture();
        runtime.recover().unwrap();
        let id = claim(&runtime, &claims(JOB));
        let boot = unix_ms();
        let started = boot + 20_000;
        let mut lifecycle = crate::server::LifecycleStream::default();
        assert!(lifecycle
            .boundary(&json!({"type":"event_replay","through_seq":replay_through}))
            .unwrap());
        let lifecycle_started_live = {
            let mut host = runtime.host.lock().unwrap();
            boot_at(&mut host, JOB, boot);
            host.job_runner_hello(JOB).unwrap();
            host.delivered(id).unwrap();
            for (seq, kind) in [
                (1, TenantEventKind::Admitted),
                (2, TenantEventKind::Started),
            ] {
                host.event_observed(JOB, &event(JOB, seq, kind), started, lifecycle.is_live(seq))
                    .unwrap();
            }
            let lifecycle_started_live = host.snapshot.billing[JOB].started_live;
            host.job_started(JOB, started).unwrap();
            assert!(host.snapshot.billing[JOB].started_live);
            host.billing_tick(started).unwrap();
            lifecycle_started_live
        };
        runtime.tick_jobs(started + 1).unwrap();
        let mut host = runtime.host.lock().unwrap();
        let stopped = fake.calls.lock().unwrap().contains(&format!("stop:{JOB}"));
        assert!(
            !stopped,
            "runtime backstop stopped a just-started job: replay_through={replay_through}, started_at_ms={:?}, cancelled_at_cap={}, terminal={:?}",
            host.snapshot.leases[JOB].started_at_ms,
            host.snapshot.billing[JOB].cancelled_at_cap,
            host.snapshot.billing[JOB].terminal,
        );
        assert_eq!(host.snapshot.leases[JOB].started_at_ms, Some(started));
        assert!(lifecycle_started_live);
        assert!(!host.snapshot.billing[JOB].cancelled_at_cap);
        let ended = started + 2;
        host.event_observed(JOB, &event(JOB, 3, TenantEventKind::Terminal), ended, false)
            .unwrap();
        assert_eq!(host.snapshot.leases[JOB].ended_at_ms, Some(ended));
        assert!(host.snapshot.billing[JOB].terminal_live);
    }
}

#[test]
fn adopted_vm_replayed_lifecycle_uses_the_host_outage_bounds() {
    for last_alive in [0, 500] {
        let (previous, fake, storage) = fixture();
        running(&previous, JOB, true, false);
        {
            let mut host = previous.host.lock().unwrap();
            let heartbeat = host.heartbeat_unlogged(last_alive, 0, true);
            host.queue_heartbeat("host", &heartbeat, last_alive)
                .unwrap();
        }
        let (journal, snapshot) = crate::journal::FileJournal::open(storage.root.path()).unwrap();
        let host = Host::new(
            previous.host.lock().unwrap().settings.clone(),
            snapshot,
            Box::new(journal),
        );
        drop(previous);
        let runtime = Runtime::with_job_resources("host".into(), host, fake.clone(), storage);
        runtime.recover().unwrap();
        assert!(fake.calls.lock().unwrap().contains(&format!("adopt:{JOB}")));
        let mut host = runtime.host.lock().unwrap();
        let restart = host.restart_ms;
        assert!(
            restart
                > host.snapshot.per_job.executions[JOB]
                    .boot_started_at_ms
                    .unwrap()
        );
        assert_eq!(host.prior_alive_ms, last_alive);
        assert!(host.snapshot.counter >= restart * 1000);
        host.event_observed(
            JOB,
            &event(JOB, 2, TenantEventKind::Started),
            restart + 1,
            false,
        )
        .unwrap();
        assert_eq!(host.snapshot.leases[JOB].started_at_ms, Some(restart));
        assert!(!host.snapshot.billing[JOB].started_live);
        host.event_observed(
            JOB,
            &event(JOB, 3, TenantEventKind::Terminal),
            restart + 2,
            false,
        )
        .unwrap();
        let expected_end = if last_alive == 0 { restart } else { last_alive };
        assert_eq!(host.snapshot.leases[JOB].ended_at_ms, Some(expected_end));
        assert!(!host.snapshot.billing[JOB].terminal_live);
        // The same end arrives once more as the job's result, on a connection
        // that doesn't say when it happened.
        host.receive_terminal(JOB, terminal(JOB), restart + 3)
            .unwrap();
        assert_eq!(host.snapshot.leases[JOB].ended_at_ms, Some(expected_end));
        host.job_exit_received(&exit(JOB, 0), restart + 4).unwrap();
        let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
        assert_eq!(usage.started_at_ms, usage.ended_at_ms, "no proven run time");
        drop(host);
        runtime.stop_job(JOB, false, true).unwrap();
    }
}

/// The host stopped at `LAST_ALIVE` while a job ran that had started at 200, and
/// begins again now, long afterwards.
const LAST_ALIVE: u64 = 20_000;

fn after_outage(directory: &std::path::Path) -> (Arc<Runtime>, Arc<Fake>) {
    let (runtime, fake, _) = fixture();
    reopen(&runtime, directory);
    let mut host = runtime.host.lock().unwrap();
    host.start_billing(unix_ms()).unwrap();
    assert!(host.restart_ms > host.prior_alive_ms);
    drop(host);
    (runtime, fake)
}

fn job_during_outage() -> (Arc<Storage>, std::path::PathBuf) {
    let storage = Storage::new();
    let directory = storage.root.path().join("journal");
    let (runtime, _, _) = fixture();
    reopen(&runtime, &directory);
    record_resources(&runtime);
    running(&runtime, JOB, true, true);
    let mut host = runtime.host.lock().unwrap();
    let beat = host.heartbeat_unlogged(LAST_ALIVE, 0, true);
    host.queue_heartbeat("host", &beat, LAST_ALIVE).unwrap();
    drop(host);
    (storage, directory)
}

fn billed(runtime: &Runtime) -> (u64, u64) {
    let host = runtime.host.lock().unwrap();
    let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
    (usage.started_at_ms, usage.ended_at_ms)
}

#[test]
fn a_vm_gone_after_an_outage_is_billed_to_the_last_moment_the_host_was_alive() {
    // The helper reports the exit, or nothing is left that could tell.
    for reported in [true, false] {
        let (_storage, directory) = job_during_outage();
        let (runtime, fake) = after_outage(&directory);
        let now = unix_ms();
        if reported {
            let mut host = runtime.host.lock().unwrap();
            host.job_exit_received(&exit(JOB, 0), now).unwrap();
        } else {
            fake.gone.lock().unwrap().insert(JOB.into());
            runtime.tick_jobs(now).unwrap();
            runtime.tick_jobs(now + 1000).unwrap();
        }
        assert_eq!(billed(&runtime), (200, LAST_ALIVE), "{reported}");
        let host = runtime.host.lock().unwrap();
        let billing = &host.snapshot.billing[JOB];
        assert_eq!(billing.usage.as_ref().unwrap().outcome, UsageOutcome::Lost);
        // What is kept for a time after the end counts from when it was learned.
        assert!(billing.ended_observed_ms.unwrap() >= now);
    }
}

#[test]
fn a_second_restart_does_not_move_the_last_known_moment() {
    let (_storage, directory) = job_during_outage();
    let (runtime, fake) = after_outage(&directory);
    fake.gone.lock().unwrap().insert(JOB.into());
    let now = unix_ms();
    runtime.tick_jobs(now).unwrap();
    {
        let mut host = runtime.host.lock().unwrap();
        let beat = host.heartbeat_unlogged(now, 0, true);
        host.queue_heartbeat("host", &beat, now).unwrap();
    }
    drop(runtime);
    let (runtime, fake) = after_outage(&directory);
    assert_eq!(runtime.host.lock().unwrap().prior_alive_ms, now);
    fake.gone.lock().unwrap().insert(JOB.into());
    runtime.tick_jobs(now + 1000).unwrap();
    assert_eq!(billed(&runtime), (200, LAST_ALIVE));
}

/// What the guest reports of a job that has ended.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Report {
    Result,
    Lifecycle,
}

fn report(runtime: &Runtime, report: Report, wall_ms: u64, at: u64) {
    let mut host = runtime.host.lock().unwrap();
    match report {
        Report::Result => {
            let mut frame = terminal(JOB);
            frame["wall_ms"] = json!(wall_ms);
            host.receive_terminal(JOB, frame, at).unwrap();
        }
        Report::Lifecycle => {
            let end = event(JOB, 3, TenantEventKind::Terminal);
            host.event_observed(JOB, &end, at, false).unwrap();
        }
    }
}

#[test]
fn a_job_that_ended_in_an_outage_costs_the_same_whatever_its_guest_says_and_in_any_order() {
    let year = 365 * 24 * 60 * 60 * 1000;
    let orders = [
        [Report::Result, Report::Lifecycle],
        [Report::Lifecycle, Report::Result],
    ];
    for restarts in [1, 2] {
        for order in orders {
            for wall_ms in [0, 100, 25_000, 100 * year] {
                let (_storage, directory) = job_during_outage();
                let (mut runtime, _) = after_outage(&directory);
                if restarts == 2 {
                    // Alive for a while without an answer from the guest, whose VM
                    // still runs.
                    let alive = unix_ms();
                    let mut host = runtime.host.lock().unwrap();
                    let beat = host.heartbeat_unlogged(alive, 0, true);
                    host.queue_heartbeat("host", &beat, alive).unwrap();
                    drop(host);
                    drop(runtime);
                    runtime = after_outage(&directory).0;
                    let host = runtime.host.lock().unwrap();
                    assert_eq!(host.prior_alive_ms, alive);
                }
                let now = unix_ms();
                for (index, kind) in order.into_iter().enumerate() {
                    report(&runtime, kind, wall_ms, now + index as u64);
                }
                let mut host = runtime.host.lock().unwrap();
                host.job_exit_received(&exit(JOB, 0), now + 2).unwrap();
                drop(host);
                assert_eq!(
                    billed(&runtime),
                    (200, LAST_ALIVE),
                    "{restarts} {order:?} {wall_ms}"
                );
            }
        }
    }
}

#[test]
fn an_end_seen_before_the_outage_stays_when_only_the_result_comes_later() {
    let (_storage, directory) = job_during_outage();
    {
        let (runtime, _, _) = fixture();
        reopen(&runtime, &directory);
        let mut host = runtime.host.lock().unwrap();
        let end = event(JOB, 3, TenantEventKind::Terminal);
        host.event_observed(JOB, &end, 15_000, true).unwrap();
    }
    let (runtime, _) = after_outage(&directory);
    let now = unix_ms();
    report(&runtime, Report::Result, 100, now);
    let mut host = runtime.host.lock().unwrap();
    host.job_exit_received(&exit(JOB, 0), now + 1).unwrap();
    drop(host);
    assert_eq!(billed(&runtime), (200, 15_000));
}

#[test]
fn a_job_whose_start_was_not_seen_before_the_outage_costs_nothing_in_any_order() {
    for result_first in [false, true] {
        let storage = Storage::new();
        let directory = storage.root.path().join("journal");
        {
            let (runtime, _, _) = fixture();
            reopen(&runtime, &directory);
            record_resources(&runtime);
            running(&runtime, JOB, true, false);
            let mut host = runtime.host.lock().unwrap();
            let beat = host.heartbeat_unlogged(LAST_ALIVE, 0, true);
            host.queue_heartbeat("host", &beat, LAST_ALIVE).unwrap();
        }
        let (runtime, _) = after_outage(&directory);
        let now = unix_ms() + 5000;
        let started = || {
            let mut host = runtime.host.lock().unwrap();
            if result_first {
                host.job_started(JOB, now).unwrap();
            } else {
                let start = event(JOB, 2, TenantEventKind::Started);
                host.event_observed(JOB, &start, now, false).unwrap();
            }
        };
        started();
        let order = if result_first {
            [Report::Result, Report::Lifecycle]
        } else {
            [Report::Lifecycle, Report::Result]
        };
        for (index, kind) in order.into_iter().enumerate() {
            report(&runtime, kind, 25_000, now + 1000 + index as u64);
        }
        let mut host = runtime.host.lock().unwrap();
        host.job_exit_received(&exit(JOB, 0), now + 2000).unwrap();
        drop(host);
        let (start, end) = billed(&runtime);
        assert_eq!(start, end, "{result_first}");
    }
}

#[test]
fn a_job_seen_running_after_an_outage_is_billed_to_the_end_the_host_sees() {
    let (_storage, directory) = job_during_outage();
    let (runtime, fake) = after_outage(&directory);
    let (host_end, guest) = UnixStream::pair().unwrap();
    *fake.lifecycle.lock().unwrap() = Some(host_end);
    runtime.start_job_events(JOB.into());
    let mut guest = guest;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let unobserved = || {
        let host = runtime.host.lock().unwrap();
        let evidence = host.snapshot.per_job.executions[JOB].evidence.clone();
        evidence.is_some_and(|evidence| evidence.last_known_ms.is_some())
    };
    assert!(unobserved());
    // The guest has nothing to tell from the time of the outage.
    crate::helper::write_json(&mut guest, &json!({"type":"event_replay","through_seq":2})).unwrap();
    while unobserved() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut frame = terminal(JOB);
    frame["wall_ms"] = json!(1);
    let now = unix_ms();
    let mut host = runtime.host.lock().unwrap();
    host.receive_terminal(JOB, frame, now).unwrap();
    assert_eq!(host.snapshot.leases[JOB].ended_at_ms, Some(now));
    host.job_stopped(JOB, false).unwrap();
}

#[test]
fn deadline_stop_records_detail_and_logs_once_across_retries() {
    for (started, reason, measured_from, deadline, outcome, detail) in [
        (
            true,
            "runtime_limit",
            200,
            60_200,
            "outcome_unknown",
            "server stopped the job at its runtime limit",
        ),
        (
            false,
            "boot_deadline",
            100,
            1_100,
            "refused_before_start",
            "server stopped the job at its VM boot deadline",
        ),
    ] {
        let (runtime, fake, _) = fixture();
        short_boot_deadline(&runtime);
        if started {
            running(&runtime, JOB, true, true);
        } else {
            claim(&runtime, &claims(JOB));
            boot_at(&mut runtime.host.lock().unwrap(), JOB, measured_from);
        }
        let lines = crate::test_logs::capture(|| {
            runtime.tick_jobs(deadline - 1).unwrap();
            assert!(!fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
            fake.fail_stop.store(true, Ordering::Release);
            assert!(runtime.tick_jobs(deadline).is_err());
            fake.fail_stop.store(false, Ordering::Release);
            runtime.tick_jobs(deadline + 1).unwrap();
        });
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended);
        let frames = host.host_settled_frames(JOB, 0).unwrap();
        let terminal = frames
            .iter()
            .find(|frame| frame["type"] == "terminal")
            .unwrap();
        assert_eq!(terminal["outcome"]["type"], outcome);
        assert_eq!(terminal["refusal_detail"], detail);
        let stop_lines: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("message=job_deadline_stop"))
            .collect();
        assert_eq!(stop_lines.len(), 1, "{lines:?}");
        let line = stop_lines[0];
        assert!(line.contains(JOB) && line.contains(reason), "{line}");
        assert!(line.contains(&format!("deadline_ms={deadline}")), "{line}");
        assert!(
            line.contains(&format!("measured_from_ms={measured_from}")),
            "{line}"
        );
    }
}

fn running(runtime: &Arc<Runtime>, job: &str, delivered: bool, started: bool) {
    let id = claim(runtime, &claims(job));
    let mut host = runtime.host.lock().unwrap();
    boot_at(&mut host, job, 100);
    host.job_runner_hello(job).unwrap();
    if delivered {
        host.delivered(id).unwrap();
        host.event_observed(job, &event(job, 1, TenantEventKind::Admitted), 100, true)
            .unwrap();
    }
    if started {
        host.event_observed(job, &event(job, 2, TenantEventKind::Started), 200, true)
            .unwrap();
    }
}
fn terminal(job: &str) -> Value {
    json!({"type":"terminal","job_id":job,"outcome":{"type":"exit","code":0},"wall_ms":100,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null,"mem_working_peak_mib":111,"mem_over_mib_ms":222})
}
fn exit(job: &str, count: u64) -> ExitReport {
    ExitReport {
        job_id: job.into(),
        oom_kill: count,
        egress_bytes: Some(321),
    }
}
fn body(runtime: &Arc<Runtime>, job: &str) -> Vec<u8> {
    serde_json::to_vec(
        runtime.host.lock().unwrap().snapshot.billing[job]
            .usage
            .as_ref()
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn delayed_start_still_refuses_never_started_or_revoked_lease() {
    for started in [false, true] {
        let (runtime, _, _) = fixture();
        running(&runtime, JOB, true, started);
        let mut host = runtime.host.lock().unwrap();
        host.event_observed(JOB, &event(JOB, 3, TenantEventKind::Terminal), 300, true)
            .unwrap();
        drop(host);
        if started {
            withdraw(&runtime, true, 320);
        }
        let mut host = runtime.host.lock().unwrap();
        assert_eq!(
            host.snapshot.leases[JOB].refusal,
            started.then_some(Refusal::Auth)
        );
        assert!(!host.snapshot.leases[JOB].ignored);
        let error = host.job_started(JOB, 330).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<crate::state::Error>(),
            Some(crate::state::Error::Refused(Refusal::Auth))
        ));
        assert_eq!(format!("{error:#}"), "job start after lease end: auth");
        assert_eq!(host.snapshot.leases[JOB].state, LeaseState::Ended);
    }
}

#[tokio::test]
async fn guest_terminal_accounting_reaches_usage_but_not_the_caller_record() {
    for burst in [false, true] {
        for impossible in [false, true] {
            let (runtime, _, _) = fixture();
            let mut c = claims(JOB);
            c.mem_burst_mib = burst.then_some(50);
            let id = claim(&runtime, &c);
            {
                let mut host = runtime.host.lock().unwrap();
                boot_at(&mut host, JOB, 100);
                host.job_runner_hello(JOB).unwrap();
                host.delivered(id).unwrap();
                host.event_observed(JOB, &event(JOB, 1, TenantEventKind::Admitted), 100, true)
                    .unwrap();
                host.job_started(JOB, 200).unwrap();
            }
            let terminal = motor_protocol::TerminalRecord::new(
                JOB.parse().unwrap(),
                motor_protocol::Outcome::Exit { code: 0 },
                u64::MAX,
                0,
                0,
            );
            let memory = motor_protocol::TerminalMemory {
                mem_peak_mib: Some(if impossible { u64::MAX } else { 99 }),
                mem_working_peak_mib: Some(if impossible { u64::MAX } else { 90 }),
                // A no-burst guest is malicious if it sends this member at all.
                mem_over_mib_ms: Some(if impossible { u64::MAX } else { 222 }),
            };
            let mut wire = Vec::new();
            motor_protocol::write_terminal_with_memory_async(&mut wire, &terminal, &memory)
                .await
                .unwrap();
            let frame: Value = serde_json::from_slice(&wire[4..]).unwrap();
            {
                let mut host = runtime.host.lock().unwrap();
                host.receive_terminal(JOB, frame.clone(), 400).unwrap();
                host.job_exit_received(&exit(JOB, 0), 500).unwrap();
                host.terminal_delivered(JOB, 500).unwrap();
                host.billing_tick(100_000).unwrap();
            }
            let relayed = runtime.observe_job_frame(JOB, &frame).unwrap().unwrap();
            let ordinary = serde_json::to_value(motor_protocol::Frame::Terminal(terminal)).unwrap();
            assert_eq!(
                relayed, ordinary,
                "private accounting must not alter the caller terminal"
            );
            let host = runtime.host.lock().unwrap();
            let requests: Vec<_> = host
                .snapshot
                .outbox
                .iter()
                .filter(|r| r.job.as_deref() == Some(JOB) && r.path.ends_with("/usage"))
                .collect();
            assert_eq!(requests.len(), 1);
            let usage: Value = serde_json::from_slice(&requests[0].body).unwrap();
            let limit = if burst { 150 } else { 100 };
            assert_eq!(usage["mem_peak_mib"], if impossible { limit } else { 99 });
            assert_eq!(
                usage["mem_working_peak_mib"],
                if impossible { limit } else { 90 }
            );
            assert_eq!(usage["started_at_ms"], 200);
            assert_eq!(usage["ended_at_ms"], 400);
            if burst {
                assert_eq!(
                    usage["mem_over_mib_ms"],
                    if impossible { 10_000 } else { 222 }
                );
            } else {
                assert!(usage.get("mem_over_mib_ms").is_none());
            }
        }
    }
}

#[test]
fn invalid_recorded_limit_refuses_memory_telemetry_and_preserves_terminal() {
    for terminal_received in [false, true] {
        let (runtime, _, _) = fixture();
        running(&runtime, JOB, true, true);
        let mut host = runtime.host.lock().unwrap();
        host.snapshot
            .leases
            .get_mut(JOB)
            .unwrap()
            .claims
            .mem_burst_mib = Some(u64::MAX);
        if terminal_received {
            let mut frame = terminal(JOB);
            frame["mem_peak_mib"] = json!(140);
            frame["mem_working_peak_mib"] = json!(120);
            frame["mem_over_mib_ms"] = json!(222);
            host.receive_terminal(JOB, frame, 400).unwrap();
        }
        host.job_host_stop(JOB, StopCause::HostPressure, 400)
            .unwrap();
        host.job_exit_received(&exit(JOB, 0), 500).unwrap();
        let billing = &host.snapshot.billing[JOB];
        let usage = billing.usage.as_ref().unwrap();
        assert_eq!(usage.started_at_ms, 200);
        assert_eq!(usage.ended_at_ms, 400);
        assert_eq!(usage.mem_peak_mib, None);
        assert_eq!(usage.mem_working_peak_mib, None);
        assert_eq!(usage.mem_over_mib_ms, None);
        assert_eq!(usage.oom_kill, None);
        assert_eq!(
            usage.outcome,
            if terminal_received {
                UsageOutcome::Exit
            } else {
                UsageOutcome::Lost
            }
        );
        if terminal_received {
            assert_eq!(
                billing.terminal.as_ref().unwrap()["outcome"],
                terminal(JOB)["outcome"]
            );
        }
    }
}

#[test]
fn old_guest_terminal_does_not_erase_already_observed_memory() {
    let (runtime, _, _) = fixture();
    running(&runtime, JOB, true, true);
    let mut host = runtime.host.lock().unwrap();
    let mut final_event = event(JOB, 3, TenantEventKind::Terminal);
    final_event.mem_peak_mib = Some(140);
    final_event.mem_working_peak_mib = Some(120);
    host.event_observed(JOB, &final_event, 350, true).unwrap();
    let mut frame = terminal(JOB);
    for name in ["mem_peak_mib", "mem_working_peak_mib", "mem_over_mib_ms"] {
        frame.as_object_mut().unwrap().remove(name);
    }
    host.receive_terminal(JOB, frame, 400).unwrap();
    host.job_exit_received(&exit(JOB, 0), 500).unwrap();
    let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
    assert_eq!(usage.mem_peak_mib, Some(140));
    assert_eq!(usage.mem_working_peak_mib, Some(Some(120)));
    assert_eq!(usage.mem_over_mib_ms, Some(None));
}

#[test]
fn impossible_live_samples_are_bounded_on_host_stop_and_unknown_stays_unknown() {
    for sampled in [false, true] {
        let (runtime, _, _) = fixture();
        running(&runtime, JOB, true, true);
        let mut host = runtime.host.lock().unwrap();
        if sampled {
            host.job_memory_sample(motor_protocol::MemorySample {
                jti: JOB.parse().unwrap(),
                mem_working_peak_mib: Some(u64::MAX),
                mem_over_mib_ms: Some(Some(u64::MAX)),
            })
            .unwrap();
        }
        host.job_host_stop(JOB, StopCause::HostPressure, 400)
            .unwrap();
        host.job_exit_received(&exit(JOB, 0), 500).unwrap();
        let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
        assert_eq!(usage.mem_peak_mib, None);
        assert_eq!(usage.mem_working_peak_mib, Some(sampled.then_some(150)));
        assert_eq!(usage.mem_over_mib_ms, Some(sampled.then_some(10_000)));
    }
}

#[test]
fn failed_resource_cleanup_does_not_starve_billing_in_the_same_tick() {
    let (runtime, _, storage) = fixture();
    running(&runtime, JOB, true, true);
    {
        let mut host = runtime.host.lock().unwrap();
        host.receive_terminal(JOB, terminal(JOB), 400).unwrap();
        assert!(host.job_exit_received(&exit(JOB, 0), 400).unwrap());
        host.job_exit_acknowledged(&exit(JOB, 0)).unwrap();
        host.job_stopped_at(JOB, false, 500).unwrap();
    }
    // A directory in place of the spool makes its unlink fail repeatedly.
    // Settlement must still reach the broker outbox on every such tick.
    std::fs::create_dir(storage.spool(JOB)).unwrap();
    assert!(runtime.tick_jobs(100_000).is_err());
    assert!(runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .outbox
        .iter()
        .any(|r| r.job.as_deref() == Some(JOB)));
}

#[test]
fn every_terminal_pressure_exit_order_keeps_one_immutable_body() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let (runtime, _, _) = fixture();
        running(&runtime, JOB, true, true);
        let mut original = None;
        for action in order {
            let mut host = runtime.host.lock().unwrap();
            match action {
                0 => host.receive_terminal(JOB, terminal(JOB), 400).unwrap(),
                1 => host
                    .job_host_stop(JOB, StopCause::HostPressure, 400)
                    .unwrap(),
                _ => {
                    assert!(host.job_exit_received(&exit(JOB, 0), 400).unwrap());
                }
            }
            if host.snapshot.per_job.executions[JOB]
                .evidence
                .as_ref()
                .unwrap()
                .exit
                .is_none()
            {
                assert!(host.snapshot.billing[JOB].usage.is_none());
            } else {
                drop(host);
                let actual = body(&runtime, JOB);
                assert_eq!(*original.get_or_insert(actual.clone()), actual);
            }
        }
        runtime.host.lock().unwrap().billing_tick(100_000).unwrap();
        let host = runtime.host.lock().unwrap();
        let requests: Vec<_> = host
            .snapshot
            .outbox
            .iter()
            .filter(|r| r.job.as_deref() == Some(JOB))
            .collect();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body, original.unwrap());
        assert_eq!(
            host.snapshot.billing[JOB]
                .usage
                .as_ref()
                .unwrap()
                .egress_bytes,
            Some(321)
        );
    }
}

#[test]
fn concurrent_terminal_pressure_and_exit_commit_one_winner() {
    let (runtime, _, _) = fixture();
    running(&runtime, JOB, true, true);
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let threads: Vec<_> = (0..3)
        .map(|action| {
            let runtime = runtime.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut host = runtime.host.lock().unwrap();
                match action {
                    0 => host.receive_terminal(JOB, terminal(JOB), 400).unwrap(),
                    1 => host
                        .job_host_stop(JOB, StopCause::HostPressure, 400)
                        .unwrap(),
                    _ => {
                        host.job_exit_received(&exit(JOB, 0), 400).unwrap();
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let original = body(&runtime, JOB);
    runtime
        .host
        .lock()
        .unwrap()
        .receive_terminal(JOB, terminal(JOB2), 600)
        .unwrap();
    assert_eq!(body(&runtime, JOB), original);
}

/// The normal end of a job: the host acknowledges the stored terminal, the
/// guest ends its own VM, and the helper reports the exit. The disk must come
/// back clean (no recovery VM) and the helper must release it exactly once.
#[test]
fn guest_ended_vm_after_terminal_stored_releases_its_disk_clean() {
    let (runtime, fake, _) = fixture();
    running(&runtime, JOB, true, true);
    runtime
        .host
        .lock()
        .unwrap()
        .job_stop_intent(JOB, false)
        .unwrap();
    // Live order: a tick sees the VMM gone before the helper's exit report is
    // collected, and the report arrives on a later poll.
    fake.gone.lock().unwrap().insert(JOB.into());
    runtime.tick_jobs(500).unwrap();
    fake.exits.lock().unwrap().push(exit(JOB, 0));
    runtime.tick_jobs(1600).unwrap();
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .filter(|c| *c == &format!("stop:{JOB}"))
            .count(),
        1,
        "{calls:?}"
    );
    let host = runtime.host.lock().unwrap();
    let execution = &host.snapshot.per_job.executions[JOB];
    assert!(execution.ended);
    let disk = &host.snapshot.per_job.disks[&execution.disk_id];
    assert!(
        !disk.quarantined,
        "a clean guest exit must not need recovery"
    );
    assert!(disk.recovery.is_none());
}

#[test]
fn a_forced_stop_after_a_clean_intent_still_quarantines() {
    let (runtime, _, _) = fixture();
    running(&runtime, JOB, true, true);
    let mut host = runtime.host.lock().unwrap();
    host.job_stop_intent(JOB, false).unwrap();
    host.job_stop_intent(JOB, true).unwrap();
    let execution = &host.snapshot.per_job.executions[JOB];
    assert_eq!(
        execution.evidence.as_ref().unwrap().unclean_stop,
        Some(true)
    );
    assert!(host.snapshot.per_job.disks[&execution.disk_id].quarantined);
}

#[test]
fn receipt_is_the_only_oom_evidence_and_never_corrects_an_earlier_usage() {
    for count in [0, 4] {
        let (runtime, fake, storage) = fixture();
        running(&runtime, JOB, true, true);
        fake.gone.lock().unwrap().insert(JOB.into());
        runtime.tick_jobs(300).unwrap();
        assert!(runtime.host.lock().unwrap().snapshot.billing[JOB]
            .usage
            .is_none());
        fake.exits.lock().unwrap().push(exit(JOB, count));
        runtime.tick_jobs(500).unwrap();
        let first = body(&runtime, JOB);
        let host = runtime.host.lock().unwrap();
        let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
        assert_eq!(
            usage.outcome,
            if count > 0 {
                UsageOutcome::Signal
            } else {
                UsageOutcome::Lost
            }
        );
        assert_eq!(usage.oom_kill, (count > 0).then_some(OomKill::HostOom));
        if count > 0 {
            let terminal = host.snapshot.billing[JOB].terminal.as_ref().unwrap();
            assert_eq!(terminal["memory_stated_mib"], 100);
            assert!(terminal.get("memory_peak_working_mib").is_none());
        }
        // Lost or killed, a job is billed up to when the host settled it, never
        // for its whole requested runtime.
        assert_eq!(usage.ended_at_ms, 500);
        assert!(usage.ended_at_ms - usage.started_at_ms < 30_000);
        assert_eq!(
            host.snapshot.per_job.executions[JOB]
                .evidence
                .as_ref()
                .unwrap()
                .exit
                .as_ref()
                .unwrap()
                .oom_kill,
            count
        );
        assert!(host.snapshot.per_job.executions[JOB].ended);
        drop(host);
        assert!(!storage.held.lock().unwrap().contains(JOB));
        fake.exits.lock().unwrap().push(exit(JOB, count));
        runtime.tick_jobs(100_000).unwrap();
        assert_eq!(body(&runtime, JOB), first);
        assert_eq!(fake.acknowledgements.lock().unwrap().len(), 1);
    }
}

#[test]
fn delivery_is_the_no_start_boundary_for_exit_and_pressure() {
    for (delivered, started, pressure) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let (runtime, fake, _) = fixture();
        running(&runtime, JOB, delivered, started);
        if pressure {
            runtime.stop_job_pressure(JOB, 400).unwrap();
        } else {
            fake.exits.lock().unwrap().push(exit(JOB, 0));
            runtime.tick_jobs(400).unwrap();
        }
        let host = runtime.host.lock().unwrap();
        let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
        if delivered {
            assert_eq!(usage.outcome, UsageOutcome::Lost);
            // Billed for observed running time only, up to settlement at 400.
            if started {
                assert_eq!(usage.ended_at_ms, 400);
                assert!(usage.started_at_ms < 400);
            } else {
                assert_eq!(usage.ended_at_ms, usage.started_at_ms);
            }
            let frames = host.host_settled_frames(JOB, 0).unwrap();
            assert_eq!(frames[1]["outcome"]["type"], "outcome_unknown");
            assert_eq!(frames[1]["ran"], "remote");
            assert!(host.snapshot.leases[JOB].delivered);
        } else {
            assert_eq!(
                host.snapshot.leases[JOB].refusal,
                Some(Refusal::InternalFailure)
            );
            assert_eq!(usage.started_at_ms, usage.ended_at_ms);
            assert_eq!(usage.outcome, UsageOutcome::Cancelled);
        }
        assert!(host.snapshot.per_job.executions[JOB].ended);
        drop(host);
        assert!(runtime
            .host
            .lock()
            .unwrap()
            .begin_job_boot(JOB)
            .unwrap()
            .is_none());
    }
}

#[test]
fn pressure_terminal_uses_latest_sample_and_unobserved_results_are_null() {
    for sampled in [false, true] {
        let (runtime, _, _) = fixture();
        running(&runtime, JOB, true, true);
        if sampled {
            let mut host = runtime.host.lock().unwrap();
            for peak in [110, 120] {
                host.job_memory_sample(motor_protocol::MemorySample {
                    jti: JOB.parse().unwrap(),
                    mem_working_peak_mib: Some(peak),
                    mem_over_mib_ms: Some(Some(1000)),
                })
                .unwrap();
            }
        }
        runtime.stop_job_pressure(JOB, 400).unwrap();
        let host = runtime.host.lock().unwrap();
        let b = &host.snapshot.billing[JOB];
        let usage = b.usage.as_ref().unwrap();
        assert_eq!(usage.outcome, UsageOutcome::Signal);
        assert_eq!(usage.oom_kill, Some(OomKill::HostPressure));
        assert_eq!(usage.ended_at_ms, 400);
        assert_eq!(usage.mem_working_peak_mib, Some(sampled.then_some(120)));
        assert_eq!(usage.mem_over_mib_ms, Some(sampled.then_some(1000)));
        let terminal = b.terminal.as_ref().unwrap();
        assert_eq!(terminal["memory_stated_mib"], 100);
        assert_eq!(
            terminal.get("memory_peak_working_mib"),
            sampled.then_some(&json!(120))
        );
        serde_json::from_value::<motor_protocol::Frame>(terminal.clone()).unwrap();
        assert_eq!(terminal["outcome"]["type"], "signal");
        assert!(terminal["workspace_changes"].is_null());
        assert!(terminal["returns"].is_null());
        assert!(!b.host_settled);
        assert!(host.host_settled_frames(JOB, 0).is_some());
    }
}

#[test]
fn guest_cannot_forge_a_host_stop() {
    for cause in ["host_oom", "host_pressure"] {
        let (runtime, _, _) = fixture();
        running(&runtime, JOB, true, true);
        let mut frame = terminal(JOB);
        frame["oom_kill"] = json!({"cause":cause});
        runtime
            .host
            .lock()
            .unwrap()
            .receive_terminal(JOB, frame, 400)
            .unwrap();
        let mut host = runtime.host.lock().unwrap();
        host.job_exit_received(&exit(JOB, 0), 500).unwrap();
        assert_eq!(
            host.snapshot.billing[JOB].usage.as_ref().unwrap().oom_kill,
            None
        );
        assert!(host.snapshot.billing[JOB]
            .terminal
            .as_ref()
            .unwrap()
            .get("oom_kill")
            .is_none());
    }
}

fn record_resources(runtime: &Runtime) {
    let mut host = runtime.host.lock().unwrap();
    host.record_host_resources(HostResources {
        at_ms: unix_ms(),
        job_vm_headroom_mib: u64::MAX,
        available_mem_mib: 1000,
        vcpu_ceiling: 2,
        permit_budget: 4,
    });
}

fn reopen(runtime: &Arc<Runtime>, directory: &std::path::Path) {
    let (journal, snapshot) = crate::store::SqliteJournal::open(directory).unwrap();
    let mut host = runtime.host.lock().unwrap();
    let settings = host.settings.clone();
    *host = Host::new(settings, snapshot, Box::new(journal));
}

#[test]
fn reboot_gap_bound_starts_at_first_gone_observation_and_survives_restart() {
    let storage_root = Storage::new();
    let directory = storage_root.root.path().join("journal");
    let (runtime, fake, _) = fixture();
    reopen(&runtime, &directory);
    // The host rebooted long after the VM's start. No helper evidence survived.
    record_resources(&runtime);
    running(&runtime, JOB, true, true);
    fake.gone.lock().unwrap().insert(JOB.into());
    runtime.tick_jobs(1_000_000).unwrap();
    assert!(runtime.host.lock().unwrap().snapshot.billing[JOB]
        .usage
        .is_none());
    drop(runtime);
    let (runtime, fake, _) = fixture();
    reopen(&runtime, &directory);
    fake.gone.lock().unwrap().insert(JOB.into());
    runtime.tick_jobs(1_000_999).unwrap();
    assert!(runtime.host.lock().unwrap().snapshot.billing[JOB]
        .usage
        .is_none());
    runtime.tick_jobs(1_001_000).unwrap();
    let host = runtime.host.lock().unwrap();
    let evidence = host.snapshot.per_job.executions[JOB]
        .evidence
        .as_ref()
        .unwrap();
    assert_eq!(evidence.gone_at_ms, Some(1_000_000));
    assert_eq!(evidence.winner, Some(Winner::EvidenceExpired));
    assert!(evidence.exit.is_none());
    assert_eq!(
        host.snapshot.billing[JOB].usage.as_ref().unwrap().oom_kill,
        None
    );
    assert_eq!(
        host.snapshot.billing[JOB].usage.as_ref().unwrap().outcome,
        UsageOutcome::Lost
    );
}

#[test]
fn evidence_gap_stops_helper_before_detaching_disk_and_late_exit_retries_release() {
    let (runtime, fake, _) = fixture();
    running(&runtime, JOB, true, true);
    let now = unix_ms();
    fake.gone.lock().unwrap().insert(JOB.into());
    runtime.tick_jobs(now).unwrap();
    fake.fail_stop.store(true, Ordering::Release);
    let logs = crate::test_logs::capture(|| {
        assert!(runtime.tick_jobs(now + 1000).is_err());
        for at in (now + 1001..now + 6000).step_by(100) {
            runtime.tick_jobs(at).unwrap();
        }
        runtime.tick_jobs(now + 5999).unwrap();
        assert_eq!(
            fake.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| *c == &format!("stop:{JOB}"))
                .count(),
            1
        );
        assert!(runtime.tick_jobs(now + 6000).is_err());
    });
    assert_eq!(
        logs.iter()
            .filter(|line| line.contains("job_tick_step_failed")
                && line.contains("release_gone_vm"))
            .count(),
        2
    );
    let disk = {
        let host = runtime.host.lock().unwrap();
        let e = &host.snapshot.per_job.executions[JOB];
        assert!(!e.ended);
        assert_eq!(
            e.replay_completion,
            Some(crate::state::jobs::storage::ReplayCompletion::Terminal)
        );
        assert_eq!(
            host.snapshot.billing[JOB].terminal.as_ref().unwrap()["outcome"]["type"],
            "outcome_unknown"
        );
        assert_eq!(
            host.snapshot.per_job.disks[&e.disk_id]
                .attached_job
                .as_deref(),
            Some(JOB)
        );
        e.disk_id.clone()
    };
    fake.fail_stop.store(false, Ordering::Release);
    runtime.tick_jobs(now + 6001).unwrap();
    assert!(!runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
    runtime.tick_jobs(now + 11000).unwrap();
    assert!(runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
    assert!(runtime.host.lock().unwrap().snapshot.per_job.disks[&disk]
        .attached_job
        .is_none());
    // An old host could have ended the job without stopping its VM. A late
    // receipt must repair release even if acknowledgement already succeeded.
    runtime.helper_stopped_jobs.lock().unwrap().clear();
    fake.exits.lock().unwrap().clear();
    fake.fail_stop.store(true, Ordering::Release);
    fake.exits.lock().unwrap().push(exit(JOB, 0));
    assert!(runtime.collect_job_exits(now + 13000).is_err());
    assert!(fake.exits.lock().unwrap().is_empty());
    fake.fail_stop.store(false, Ordering::Release);
    runtime.collect_job_exits(now + 13001).unwrap();
    assert!(runtime.helper_stopped_jobs.lock().unwrap().contains(JOB));
}

#[test]
fn late_terminal_replaces_gap_only_before_any_outward_commitment() {
    for commitment in ["none", "replay", "delivered", "enqueued", "accepted", "oom"] {
        let (runtime, _, _) = fixture();
        running(&runtime, JOB, true, true);
        let mut host = runtime.host.lock().unwrap();
        host.job_vmm_gone(JOB, 300).unwrap();
        host.job_vmm_gone(JOB, 1300).unwrap();
        host.job_stopped_at(JOB, true, 1300).unwrap();
        host.job_exit_received(&exit(JOB, if commitment == "oom" { 3 } else { 0 }), 1400)
            .unwrap();
        match commitment {
            "replay" => host
                .job_replay_closed(JOB, crate::state::jobs::storage::ReplayCompletion::Terminal)
                .unwrap(),
            "delivered" => host.terminal_delivered(JOB, 1400).unwrap(),
            "enqueued" => {
                host.snapshot.billing.get_mut(JOB).unwrap().enqueued = true;
            }
            "accepted" => {
                host.snapshot
                    .per_job
                    .executions
                    .get_mut(JOB)
                    .unwrap()
                    .usage_accepted_at_ms = Some(1400);
            }
            _ => (),
        }
        host.receive_terminal(JOB, terminal(JOB), 1500).unwrap();
        let b = &host.snapshot.billing[JOB];
        assert_eq!(
            b.terminal.as_ref().unwrap()["outcome"]["type"],
            if commitment == "none" {
                "exit"
            } else {
                "outcome_unknown"
            },
            "{commitment}"
        );
        assert_eq!(
            b.usage.as_ref().unwrap().outcome,
            if commitment == "none" {
                UsageOutcome::Exit
            } else {
                UsageOutcome::Lost
            },
            "{commitment}"
        );
    }
}

#[test]
fn helper_restart_re_adopts_running_jobs_and_keeps_their_outcomes_separate() {
    let (runtime, _, storage) = fixture();
    running(&runtime, JOB, true, true);
    // A distinct workspace lets both VMs run concurrently.
    let mut second = claims(JOB2);
    second.workspace_key_hash = Some(motor_lease::base64url(&[6; 32]));
    let id = claim(&runtime, &second);
    {
        let mut host = runtime.host.lock().unwrap();
        boot_at(&mut host, JOB2, 100);
        host.job_runner_hello(JOB2).unwrap();
        host.delivered(id).unwrap();
        host.event_observed(JOB2, &event(JOB2, 1, TenantEventKind::Admitted), 100, true)
            .unwrap();
        host.event_observed(JOB2, &event(JOB2, 2, TenantEventKind::Started), 200, true)
            .unwrap();
    }
    // A fresh helper RPC fixture represents a restarted helper. Adoption must
    // reconnect to the existing VMs without authorizing another launch.
    let fake = Arc::new(Fake::default());
    let snapshot = runtime.host.lock().unwrap().snapshot.clone();
    let (journal, _) = crate::journal::FileJournal::open(storage.root.path()).unwrap();
    let host = Host::new(
        runtime.host.lock().unwrap().settings.clone(),
        snapshot,
        Box::new(journal),
    );
    let restarted = Runtime::with_job_resources("host".into(), host, fake.clone(), storage);
    restarted.recover_jobs().unwrap();
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("adopt:"))
            .count(),
        2
    );
    assert!(!fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.starts_with("start:")));
    restarted
        .host
        .lock()
        .unwrap()
        .receive_terminal(JOB, terminal(JOB), 400)
        .unwrap();
    fake.exits
        .lock()
        .unwrap()
        .extend([exit(JOB, 0), exit(JOB2, 3)]);
    restarted.tick_jobs(500).unwrap();
    let host = restarted.host.lock().unwrap();
    assert_eq!(
        host.snapshot.billing[JOB].usage.as_ref().unwrap().outcome,
        UsageOutcome::Exit
    );
    assert_eq!(
        host.snapshot.billing[JOB2].usage.as_ref().unwrap().oom_kill,
        Some(OomKill::HostOom)
    );
}

#[test]
fn failed_ack_retains_reservations_and_retries_the_exact_receipt() {
    let (runtime, fake, storage) = fixture();
    running(&runtime, JOB, true, true);
    fake.exits.lock().unwrap().push(exit(JOB, 7));
    fake.fail_ack.store(true, Ordering::Release);
    assert!(runtime.tick_jobs(500).is_err());
    let original = body(&runtime, JOB);
    assert!(storage.held.lock().unwrap().contains(JOB));
    assert!(!runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
    fake.fail_ack.store(false, Ordering::Release);
    runtime.tick_jobs(600).unwrap();
    assert_eq!(body(&runtime, JOB), original);
    assert!(!storage.held.lock().unwrap().contains(JOB));
}

#[test]
#[ignore = "subprocess crash fixture, invoked only by crash_boundaries_recover_one_captured_settlement"]
fn crash_child() {
    let directory =
        std::path::PathBuf::from(std::env::var_os("MOTOR_SETTLEMENT_CRASH_DIR").unwrap());
    let stage = std::env::var("MOTOR_SETTLEMENT_CRASH_STAGE").unwrap();
    let (runtime, _, _) = fixture();
    reopen(&runtime, &directory);
    runtime
        .host
        .lock()
        .unwrap()
        .record_host_resources(HostResources {
            at_ms: unix_ms(),
            job_vm_headroom_mib: u64::MAX,
            available_mem_mib: 1000,
            vcpu_ceiling: 2,
            permit_budget: 4,
        });
    running(&runtime, JOB, true, true);
    if stage == "delivery" {
        std::process::exit(77)
    }
    runtime
        .host
        .lock()
        .unwrap()
        .job_exit_received(&exit(JOB, 5), 400)
        .unwrap();
    if stage == "receipt" {
        std::process::exit(77)
    }
    let ack = std::fs::File::create(directory.join("helper-ack")).unwrap();
    ack.sync_all().unwrap();
    std::fs::File::open(&directory).unwrap().sync_all().unwrap();
    if stage == "helper-ack" {
        std::process::exit(77)
    }
    runtime
        .host
        .lock()
        .unwrap()
        .job_exit_acknowledged(&exit(JOB, 5))
        .unwrap();
    if stage == "host-ack" {
        std::process::exit(77)
    }
    runtime.host.lock().unwrap().job_stopped(JOB, true).unwrap();
    std::process::exit(77)
}

#[test]
fn crash_boundaries_recover_one_captured_settlement() {
    for stage in ["delivery", "receipt", "helper-ack", "host-ack", "release"] {
        let storage = Storage::new();
        let directory = storage.root.path().join("journal");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server::job::tests::settlement_tests::crash_child",
                "--ignored",
                "--nocapture",
            ])
            .env("MOTOR_SETTLEMENT_CRASH_DIR", &directory)
            .env("MOTOR_SETTLEMENT_CRASH_STAGE", stage)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(77), "crash stage {stage}");
        let (runtime, fake, storage) = fixture();
        reopen(&runtime, &directory);
        storage.held.lock().unwrap().insert(JOB.into());
        if !directory.join("helper-ack").exists() {
            fake.exits.lock().unwrap().push(exit(JOB, 5));
        }
        runtime.recover_jobs().unwrap();
        runtime.tick_jobs(unix_ms() + 100_000).unwrap();
        let original = body(&runtime, JOB);
        let host = runtime.host.lock().unwrap();
        let e = &host.snapshot.per_job.executions[JOB];
        assert!(e.ended, "stage {stage}");
        let evidence = e.evidence.as_ref().unwrap();
        assert!(evidence.acknowledged);
        assert_eq!(evidence.exit.as_ref().unwrap().oom_kill, 5);
        assert_eq!(
            host.snapshot.billing[JOB].usage.as_ref().unwrap().oom_kill,
            Some(OomKill::HostOom)
        );
        assert_eq!(
            host.snapshot
                .outbox
                .iter()
                .filter(|r| r.job.as_deref() == Some(JOB))
                .count(),
            1
        );
        assert!(!storage.held.lock().unwrap().contains(JOB));
        drop(host);
        runtime.tick_jobs(unix_ms() + 100_001).unwrap();
        assert_eq!(body(&runtime, JOB), original);
    }
}

#[test]
fn host_originated_usage_resend_is_accepted_without_409() {
    use ed25519_dalek::SigningKey;
    use motor_lease::fake::{BrokerRequest, FakeBroker, FakeConfig};
    let now = unix_ms();
    let key = SigningKey::from_bytes(&[4; 32]);
    let mut broker = FakeBroker::new(
        "settlement-test",
        FakeConfig {
            worker_bearer: "worker".into(),
            subject: claims(JOB).sub,
            placement: motor_lease::Placement {
                host: "host".into(),
                vm: None,
            },
            endpoint: "127.0.0.1:4443".into(),
            endpoint_spki_sha256: motor_lease::base64url(&[8; 32]),
            kid: "current".into(),
            signing_key: SigningKey::from_bytes(&[1; 32]),
            announced_keys: vec![],
        },
    )
    .unwrap();
    broker.register_host("host".into(), key.verifying_key());
    let request = json!({"job_id":JOB,"vcpus":1,"platform":"linux-x64","net":false,"workspace_key_hash":motor_lease::base64url(&[5;32]),"repo_hash":motor_lease::base64url(&[6;32]),"placement_hint":null,"avoid_host":null,"timeout_s":30,"allow_spill":true,"requester_jwk":motor_lease::RequesterJwk::from_key(&SigningKey::from_bytes(&[3;32]).verifying_key())});
    let body = serde_json::to_vec(&request).unwrap();
    let reply = broker.handle(
        BrokerRequest {
            content_type: Some("application/json"),
            method: "POST",
            path: "/v1/leases",
            bearer: Some("worker"),
            host_headers: None,
            body: &body,
        },
        now,
    );
    assert_eq!(reply.status, 201, "{}", reply.body);
    let issued: motor_lease::LeaseResponse = serde_json::from_value(reply.body).unwrap();
    let mut keys = motor_lease::KeySet::default();
    keys.refresh(Ok(broker.jwks())).unwrap();
    let claims = motor_lease::verify_token(
        &issued.job_token,
        &keys,
        "host",
        Some(JOB),
        Purpose::Run,
        now / 1000,
    )
    .unwrap();
    let (runtime, _, _) = fixture();
    let request = {
        let mut host = runtime.host.lock().unwrap();
        host.record_host_resources(HostResources {
            at_ms: now,
            job_vm_headroom_mib: u64::MAX,
            available_mem_mib: 100_000,
            vcpu_ceiling: 2,
            permit_budget: 4,
        });
        let id = host.claim(claims, now).unwrap().0;
        host.begin_job_boot_at(JOB, now).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
        host.event_observed(JOB, &event(JOB, 1, TenantEventKind::Admitted), now, true)
            .unwrap();
        host.event_observed(JOB, &event(JOB, 2, TenantEventKind::Started), now, true)
            .unwrap();
        host.job_host_stop(JOB, StopCause::HostPressure, now + 1000)
            .unwrap();
        assert!(host.snapshot.billing[JOB].usage.is_none());
        host.job_exit_received(&exit(JOB, 0), now + 2000).unwrap();
        host.billing_tick(now + 100_000).unwrap();
        host.snapshot
            .outbox
            .iter()
            .find(|r| r.job.as_deref() == Some(JOB))
            .unwrap()
            .clone()
    };
    for counter in [1, 2] {
        let headers = motor_lease::HostHeaders::sign(
            "host",
            "POST",
            &request.path,
            &request.body,
            now + 100_000,
            counter,
            &key,
        )
        .unwrap();
        let reply = broker.handle(
            BrokerRequest {
                content_type: Some("application/json"),
                method: "POST",
                path: &request.path,
                bearer: None,
                host_headers: Some(&headers),
                body: &request.body,
            },
            now + 100_000,
        );
        assert_eq!(reply.status, 200, "resend {counter}: {}", reply.body);
    }
}

#[test]
fn relay_started_precedes_lifecycle_and_terminal_uses_the_recorded_body() {
    let (runtime, fake, _) = fixture();
    running(&runtime, JOB, true, false);
    runtime
        .observe_job_frame(JOB, &json!({"type":"started","job_id":JOB}))
        .unwrap();
    let mut forged = terminal(JOB);
    forged["oom_kill"] = json!({"cause":"host_pressure"});
    let actual = runtime.observe_job_frame(JOB, &forged).unwrap().unwrap();
    assert!(actual.get("oom_kill").is_none());
    assert!(runtime.host.lock().unwrap().snapshot.billing[JOB]
        .usage
        .is_none());
    fake.exits.lock().unwrap().push(exit(JOB, 0));
    runtime.tick_jobs(unix_ms()).unwrap();
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.billing[JOB]
            .usage
            .as_ref()
            .unwrap()
            .outcome,
        UsageOutcome::Exit
    );
}

#[test]
fn every_host_stop_and_missing_evidence_gap_is_logged_with_jti() {
    let (runtime, _, _) = fixture();
    running(&runtime, JOB, true, true);
    let (vanished, _, _) = fixture();
    running(&vanished, JOB, true, true);
    let lines = crate::test_logs::capture(|| {
        let mut host = runtime.host.lock().unwrap();
        host.receive_terminal(JOB, terminal(JOB), 300).unwrap();
        // Even a stop that loses to a guest terminal must be visible.
        host.job_host_stop(JOB, StopCause::HostPressure, 400)
            .unwrap();
        host.job_exit_received(&exit(JOB, 2), 500).unwrap();
        host.job_vmm_gone(JOB, 600).unwrap();
        let mut host = vanished.host.lock().unwrap();
        host.job_vmm_gone(JOB, 1000).unwrap();
        host.job_vmm_gone(JOB, 2000).unwrap();
    });
    for cause in ["host_pressure", "host_oom"] {
        assert!(
            lines
                .iter()
                .any(|line| line.contains("message=job_host_stop")
                    && line.contains(cause)
                    && line.contains(JOB)),
            "{lines:?}"
        );
    }
    assert!(lines
        .iter()
        .any(|line| line.contains("message=job_exit_evidence_gap") && line.contains(JOB)));
}

#[test]
fn evidence_deadline_runs_through_poll_failure_but_never_releases_an_unacked_receipt() {
    let (runtime, fake, storage) = fixture();
    running(&runtime, JOB, true, true);
    fake.gone.lock().unwrap().insert(JOB.into());
    runtime.tick_jobs(300).unwrap();
    fake.fail_poll.store(true, Ordering::Release);
    assert!(runtime.tick_jobs(1300).is_err());
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.billing[JOB]
            .usage
            .as_ref()
            .unwrap()
            .outcome,
        UsageOutcome::Lost
    );
    assert!(!storage.held.lock().unwrap().contains(JOB));

    let (runtime, fake, storage) = fixture();
    running(&runtime, JOB, true, true);
    fake.gone.lock().unwrap().insert(JOB.into());
    runtime.tick_jobs(300).unwrap();
    fake.exits.lock().unwrap().push(exit(JOB, 4));
    fake.fail_ack.store(true, Ordering::Release);
    assert!(runtime.tick_jobs(1300).is_err());
    assert!(storage.held.lock().unwrap().contains(JOB));
    assert!(!runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
}

#[test]
fn late_receipt_after_bound_cannot_add_egress_or_change_the_guest_winner() {
    let (runtime, fake, _) = fixture();
    fake.defer_stop_exit.store(true, Ordering::Release);
    running(&runtime, JOB, true, true);
    let result = runtime
        .observe_job_frame(JOB, &terminal(JOB))
        .unwrap()
        .unwrap();
    assert_eq!(result["outcome"]["type"], "exit");
    assert!(runtime.host.lock().unwrap().snapshot.billing[JOB]
        .usage
        .is_none());
    fake.gone.lock().unwrap().insert(JOB.into());
    runtime.tick_jobs(500).unwrap();
    runtime.tick_jobs(1499).unwrap();
    assert!(runtime.host.lock().unwrap().snapshot.billing[JOB]
        .usage
        .is_none());
    runtime.tick_jobs(1500).unwrap();
    let original = body(&runtime, JOB);
    {
        let host = runtime.host.lock().unwrap();
        let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
        assert_eq!(usage.outcome, UsageOutcome::Exit);
        assert_eq!(usage.egress_bytes, None);
        assert_eq!(usage.oom_kill, None);
        assert_eq!(
            host.snapshot.per_job.executions[JOB]
                .evidence
                .as_ref()
                .unwrap()
                .winner,
            Some(Winner::Guest)
        );
    }
    fake.exits.lock().unwrap().push(exit(JOB, 3));
    runtime.tick_jobs(unix_ms() + 100_000).unwrap();
    assert_eq!(body(&runtime, JOB), original);
    let host = runtime.host.lock().unwrap();
    let requests: Vec<_> = host
        .snapshot
        .outbox
        .iter()
        .filter(|r| r.job.as_deref() == Some(JOB))
        .collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, original);
    assert_eq!(
        fake.acknowledgements.lock().unwrap().as_slice(),
        &[exit(JOB, 3)]
    );
}

#[tokio::test]
async fn host_stop_client_result_does_not_wait_for_usage_or_exit_delivery() {
    let (runtime, fake, storage) = fixture();
    running(&runtime, JOB, true, true);
    runtime
        .host
        .lock()
        .unwrap()
        .job_host_stop(JOB, StopCause::HostPressure, 400)
        .unwrap();
    fake.fail_poll.store(true, Ordering::Release);
    let (mut client, mut server) = tokio::io::duplex(8192);
    failed(&runtime, &claims(JOB), &mut server).await.unwrap();
    let frame = read_frame(&mut client).await.unwrap();
    assert_eq!(frame["type"], "terminal");
    assert_eq!(frame["outcome"]["type"], "signal");
    assert!(runtime.host.lock().unwrap().snapshot.billing[JOB]
        .usage
        .is_none());
    assert!(storage.held.lock().unwrap().contains(JOB));
    fake.fail_poll.store(false, Ordering::Release);
    runtime.tick_jobs(500).unwrap();
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.billing[JOB]
            .usage
            .as_ref()
            .unwrap()
            .egress_bytes,
        None
    );
    assert!(!storage.held.lock().unwrap().contains(JOB));
}

#[test]
fn a_vm_the_helper_is_slow_to_stop_holds_up_no_other_job() {
    // The first job's VM is stopped once by the host, and once because the
    // tick found that it had exited by itself.
    for exited_by_itself in [false, true] {
        let (runtime, fake, _) = fixture();
        let now = unix_ms();
        for (job, workspace) in [(JOB, 5), (JOB2, 6)] {
            let mut claims = claims(job);
            claims.workspace_key_hash = Some(motor_lease::base64url(&[workspace; 32]));
            let id = claim(&runtime, &claims);
            let mut host = runtime.host.lock().unwrap();
            host.begin_job_boot_at(job, now).unwrap().unwrap();
            host.job_runner_hello(job).unwrap();
            host.delivered(id).unwrap();
            host.job_started(job, now).unwrap();
        }
        if exited_by_itself {
            fake.exits.lock().unwrap().push(exit(JOB, 0));
        }
        let (arrived, go_on) = fake.park_stop(JOB);
        let r = runtime.clone();
        let slow = std::thread::spawn(move || {
            if exited_by_itself {
                r.tick_jobs(now)
            } else {
                r.stop_job(JOB, true, true)
            }
        });
        arrived.recv_timeout(STUCK).unwrap();
        let (sent, stopped) = std::sync::mpsc::channel();
        let r = runtime.clone();
        std::thread::spawn(move || sent.send(r.stop_job(JOB2, true, true)).unwrap());
        stopped
            .recv_timeout(STUCK)
            .expect("the second job waits for the first one's VM")
            .unwrap();
        {
            let host = runtime.host.lock().unwrap();
            let executions = &host.snapshot.per_job.executions;
            assert!(executions[JOB2].ended);
            assert!(!executions[JOB].ended);
        }
        go_on.send(()).unwrap();
        slow.join().unwrap().unwrap();
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended);
        let stop = format!("stop:{JOB}");
        let stops = fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| **c == stop)
            .count();
        assert_eq!(stops, 1);
    }
}

/// Applies a heartbeat reply in which the broker withdraws the job.
fn withdraw(runtime: &Runtime, revoked: bool, at: u64) {
    let reply = if revoked {
        let until_ms = (at + 600_000).to_string();
        json!({"ignored":[],"revoked":[{"job_id":JOB,"until_ms":until_ms}]})
    } else {
        json!({"ignored":[JOB]})
    };
    let heartbeat = crate::billing::Request {
        path: "/v1/hosts/test/heartbeat".into(),
        body: vec![],
        created_ms: at,
        job: None,
    };
    let mut host = runtime.host.lock().unwrap();
    assert!(host.finish_request_at(&heartbeat, 200, &reply, at).unwrap());
}

#[test]
fn a_job_withdrawn_just_before_it_starts_is_stopped_all_the_same() {
    // Reported by the runner's lifecycle or on its job connection.
    for lifecycle in [true, false] {
        for revoked in [true, false] {
            let (runtime, fake, _) = fixture();
            running(&runtime, JOB, true, false);
            withdraw(&runtime, revoked, 150);
            {
                let mut host = runtime.host.lock().unwrap();
                if lifecycle {
                    let start = event(JOB, 2, TenantEventKind::Started);
                    host.event_observed(JOB, &start, 200, true).unwrap();
                } else {
                    host.job_started(JOB, 200).unwrap();
                }
                assert_eq!(host.snapshot.leases[JOB].state, LeaseState::Started);
                assert!(host.snapshot.pending_cancels.contains_key(JOB));
            }
            runtime.tick_jobs(300).unwrap();
            assert!(
                fake.stopped.load(Ordering::Acquire),
                "{lifecycle} {revoked}"
            );
            let host = runtime.host.lock().unwrap();
            assert!(host.snapshot.per_job.executions[JOB].ended);
            assert!(host.snapshot.pending_cancels.is_empty());
        }
    }
}

#[test]
fn a_queued_withdrawal_does_not_stop_a_job_that_started_first() {
    let (runtime, fake, _) = fixture();
    running(&runtime, JOB, true, false);
    {
        let mut host = runtime.host.lock().unwrap();
        let mut next = host.snapshot.clone();
        next.pending_cancels.insert(JOB.into(), JOB.into());
        host.save(next).unwrap();
        let start = event(JOB, 2, TenantEventKind::Started);
        host.event_observed(JOB, &start, 200, true).unwrap();
        assert!(host.snapshot.pending_cancels.is_empty());
    }
    runtime.tick_jobs(300).unwrap();
    assert!(!fake.stopped.load(Ordering::Acquire));
}

#[test]
fn a_withdrawn_job_gets_no_vm_and_no_run_connection() {
    for revoked in [true, false] {
        let (runtime, fake, _) = fixture();
        let c = claims(JOB);
        let id = claim(&runtime, &c);
        let now = unix_ms();
        withdraw(&runtime, revoked, now);
        let claim_again = |purpose| {
            let mut c = c.clone();
            c.purpose = purpose;
            let mut host = runtime.host.lock().unwrap();
            let claimed = host.claim(c, now);
            claimed.map(|(id, _)| host.close(id).unwrap()).is_ok()
        };
        {
            let mut host = runtime.host.lock().unwrap();
            assert!(host.begin_job_boot_at(JOB, now).unwrap().is_none());
            assert!(host.delivered(id).is_err());
            host.close(id).unwrap();
        }
        assert!(!claim_again(Purpose::Run));
        runtime.tick_jobs(now + 1).unwrap();
        assert!(!claim_again(Purpose::Run));
        // Only the lease tells the two apart once the revocation has expired.
        let mut host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended);
        host.snapshot.revocations.remove(JOB);
        drop(host);
        assert!(!claim_again(Purpose::Run));
        assert_eq!(claim_again(Purpose::Attach), !revoked);
        let calls = fake.calls.lock().unwrap();
        assert!(!calls.iter().any(|call| call.starts_with("start:")));
    }
}

/// The broker settled this job because it didn't hear from the server for too
/// long. The server had stored its output and result by then.
#[tokio::test]
async fn the_output_and_result_of_a_finished_job_survive_that_the_broker_ignores_it() {
    for (revoked, lifecycle_first) in [(false, false), (true, false), (false, true)] {
        let (runtime, fake, _) = fixture();
        let c = claims(JOB);
        let id = claim(&runtime, &c);
        let now = unix_ms();
        {
            let mut host = runtime.host.lock().unwrap();
            host.begin_job_boot_at(JOB, now).unwrap().unwrap();
            host.job_runner_hello(JOB).unwrap();
            host.delivered(id).unwrap();
        }
        if lifecycle_first {
            // While the output stream was cut off, the lifecycle channel
            // reported the whole run and the broker stopped counting it.
            let mut host = runtime.host.lock().unwrap();
            for (seq, kind) in [
                TenantEventKind::Admitted,
                TenantEventKind::Started,
                TenantEventKind::Terminal,
            ]
            .into_iter()
            .enumerate()
            {
                host.event_observed(JOB, &event(JOB, seq as u64 + 1, kind), now, true)
                    .unwrap();
            }
            assert_eq!(host.snapshot.leases[JOB].state, LeaseState::Ended);
            drop(host);
            withdraw(&runtime, false, now);
        }
        let output = [("aGVsbG8K", 1), ("AP8AZG9uZQ==", 2)]
            .map(|(bytes, seq)| json!({"type":"output","seq":seq,"stream":"stdout","bytes":bytes}));
        let result = json!({"type":"terminal","job_id":JOB,"outcome":{"type":"exit","code":0},
            "wall_ms":100,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,
            "workspace_changes":null});
        let (relay, guest) = UnixStream::pair().unwrap();
        guest.set_nonblocking(true).unwrap();
        let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
        let started = json!({"type":"started","seq":0,"job_id":JOB});
        let sent = [vec![started], output.to_vec(), vec![result]].concat();
        for frame in &sent {
            write_frame(&mut guest, frame).await.unwrap();
        }
        let (collected, ()) = tokio::join!(
            stream::collect_for_test(&runtime, &c, relay, None, unix_ms),
            async {
                let reply = read_frame(&mut guest).await.unwrap();
                assert_eq!(reply["type"], "terminal_stored");
                drop(guest);
            }
        );
        collected.unwrap();
        runtime.host.lock().unwrap().close(id).unwrap();
        fake.exits.lock().unwrap().push(exit(JOB, 0));
        runtime.tick_jobs(unix_ms()).unwrap();
        assert!(runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);

        withdraw(&runtime, revoked, unix_ms());
        runtime.tick_jobs(unix_ms()).unwrap();
        let mut attach = c.clone();
        attach.purpose = Purpose::Attach;
        if revoked {
            let mut host = runtime.host.lock().unwrap();
            assert!(host.claim(attach.clone(), unix_ms()).is_err());
            host.snapshot.revocations.remove(JOB);
            assert!(host.claim(attach, unix_ms()).is_err());
            continue;
        }
        let id = claim(&runtime, &attach);
        let (mut client, task) = start(runtime.clone(), attach, id).await;
        next_type(&mut client, "lease_ok").await;
        write_frame(&mut client, &hello()).await.unwrap();
        next_type(&mut client, "hello").await;
        let from_start = json!({"type":"attach","job_id":JOB,"from_seq":0});
        write_frame(&mut client, &from_start).await.unwrap();
        for frame in &sent {
            assert_eq!(
                &next_type(&mut client, frame["type"].as_str().unwrap()).await,
                frame
            );
        }
        task.await.unwrap().unwrap();
        // It is no way to run the job a second time.
        assert!(runtime.host.lock().unwrap().claim(c, unix_ms()).is_err());
        let calls = fake.calls.lock().unwrap();
        assert!(!calls.iter().any(|call| call.starts_with("start:")));
    }
}
