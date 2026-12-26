use super::*;
use motor_host::billing::{sign_request, OUTBOX_MAX_AGE_MS};
use motor_host::server::LifecycleStream;
use motor_host::state::LeaseState;
use motor_lease::{JobState, UsageOutcome};
use serde_json::{json, Value};

const MS: u64 = NOW * 1000;

mod lost_guest;

pub(super) fn lost_tick(host: &mut Host, now_ms: u64) {
    host.billing_tick(now_ms - motor_host::billing::LOST_GUEST_CHECK_MS)
        .unwrap();
    host.billing_tick(now_ms).unwrap();
}

#[test]
fn runtime_cap_waits_five_minutes_for_runner_terminal_before_settling_lost() {
    let mut h = host();
    started(&mut h, JOB, 1);
    let cap = MS + 30_000;
    h.billing_tick(cap + 30_000).unwrap();
    assert!(h.snapshot.pending_cancels.contains_key(JOB));
    for delay in [60_000, 101_000, 299_999] {
        h.billing_tick(cap + delay).unwrap();
        assert!(
            !h.snapshot.billing[JOB].host_settled,
            "settled after only {delay}ms"
        );
    }
    lost_tick(&mut h, cap + 330_000);
    assert!(h.snapshot.billing[JOB].host_settled);
    let mut normal = host();
    started(&mut normal, JOB, 1);
    normal.billing_tick(cap + 30_000).unwrap();
    end(&mut normal, JOB, 3, cap + 101_000, terminal(JOB, "exit"));
    normal.billing_tick(cap + 300_000).unwrap();
    assert!(!normal.snapshot.billing[JOB].host_settled);
    assert_eq!(
        normal.snapshot.billing[JOB].usage.as_ref().unwrap().outcome,
        UsageOutcome::Timeout
    );
}

fn admitted(h: &mut Host, job: &str, seq: u64) {
    let (id, _) = h.claim(claims(job), MS).unwrap();
    h.delivered(id).unwrap();
    h.event(
        RUNNER,
        &event(seq, TenantEventKind::Admitted, Some(job), None),
        MS,
    )
    .unwrap();
}
pub(super) fn started(h: &mut Host, job: &str, seq: u64) {
    admitted(h, job, seq);
    h.event(
        RUNNER,
        &event(seq + 1, TenantEventKind::Started, Some(job), None),
        MS,
    )
    .unwrap();
}
pub(super) fn terminal(job: &str, outcome: &str) -> Value {
    json!({"type":"terminal","job_id":job,"outcome":{"type":outcome,"code":7,"signal":9},
        "wall_ms":999999999,"started_at_ms":1,"ended_at_ms":999999999,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null})
}
pub(super) fn end(h: &mut Host, job: &str, seq: u64, at: u64, frame: Value) {
    h.event(
        RUNNER,
        &event(seq, TenantEventKind::Terminal, Some(job), None),
        at,
    )
    .unwrap();
    h.receive_terminal(job, frame, at).unwrap();
}

#[test]
fn terminal_lifecycle_settles_the_job_peak_even_with_another_job_in_the_vm() {
    for overlapping in [false, true] {
        let mut h = host();
        started(&mut h, JOB, 1);
        if overlapping {
            admitted(&mut h, JOB2, 3);
        }
        let mut ended = event(4, TenantEventKind::Terminal, Some(JOB), None);
        ended.mem_peak_mib = Some(481);
        h.event(RUNNER, &ended, MS + 3000).unwrap();
        h.receive_terminal(JOB, terminal(JOB, "exit"), MS + 3000)
            .unwrap();
        h.terminal_delivered(JOB, MS + 3000).unwrap();
        assert_eq!(
            h.snapshot.billing[JOB].usage.as_ref().unwrap().mem_peak_mib,
            Some(481)
        );
        let request = h
            .snapshot
            .outbox
            .iter()
            .find(|r| r.path.ends_with("/usage"))
            .unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["mem_peak_mib"], 481);
    }
}

#[test]
fn an_unstarted_job_cannot_report_a_memory_peak() {
    let mut h = host();
    admitted(&mut h, JOB, 1);
    let mut ended = event(2, TenantEventKind::Terminal, Some(JOB), None);
    ended.mem_peak_mib = Some(481);
    h.event(RUNNER, &ended, MS + 3000).unwrap();
    h.receive_terminal(JOB, terminal(JOB, "refused_before_start"), MS + 3000)
        .unwrap();
    let usage = h.snapshot.billing[JOB].usage.as_ref().unwrap();
    assert_eq!(usage.mem_peak_mib, None);
}

#[test]
fn guest_working_peak_is_reported_without_changing_billing() {
    for peak in [None, Some(513), Some(1 << 53)] {
        let mut h = host();
        started(&mut h, JOB, 1);
        let mut ended = event(3, TenantEventKind::Terminal, Some(JOB), None);
        ended.mem_peak_mib = Some(1600);
        ended.mem_working_peak_mib = peak;
        h.event(RUNNER, &ended, MS + 3000).unwrap();
        h.receive_terminal(JOB, terminal(JOB, "exit"), MS + 3000)
            .unwrap();
        h.terminal_delivered(JOB, MS + 3000).unwrap();
        let expected = peak.filter(|value| *value < (1 << 53));
        let local = &h.snapshot.billing[JOB];
        assert_eq!(local.mem_working_peak_mib, expected);
        let json = serde_json::to_value(local).unwrap();
        assert_eq!(
            json.get("mem_working_peak_mib").is_some(),
            expected.is_some()
        );
        if let Some(expected) = expected {
            assert_eq!(json["mem_working_peak_mib"], expected);
        }
        let restored: motor_host::billing::JobBilling = serde_json::from_value(json).unwrap();
        assert_eq!(restored.mem_working_peak_mib, expected);
        let request = h
            .snapshot
            .outbox
            .iter()
            .find(|r| r.path.ends_with("/usage"))
            .unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body["mem_working_peak_mib"],
            serde_json::to_value(expected).unwrap()
        );
        assert_eq!(
            body.get("mem_working_peak_mib").is_some(),
            expected.is_some()
        );
        assert_eq!(
            local.usage.as_ref().unwrap().mem_working_peak_mib,
            expected.map(Some)
        );
        assert_eq!(body["mem_peak_mib"], 1600);
        assert_eq!(body["vcpus"], 1);
        assert_eq!(body["started_at_ms"], MS);
        assert_eq!(body["ended_at_ms"], MS + 3000);
        assert_eq!(
            local.hosted_terminal.as_ref().unwrap()["billed_vcpu_ms"],
            3000
        );
        assert!(serde_json::from_slice::<motor_lease::Usage>(&request.body).is_ok());
    }
}

#[test]
fn guest_cache_totals_are_logged_as_integers_and_never_sent_to_broker() {
    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buffer = Buffer::default();
    let capture = tracing::Dispatch::new(motor_protocol::logging::LineSubscriber::new(
        "[host]",
        buffer.clone(),
    ));
    // Two live subscribers disable tracing's single-subscriber interest shortcut.
    let _spare = tracing::Dispatch::new(motor_protocol::logging::LineSubscriber::new(
        "[host]",
        std::io::sink(),
    ));
    for totals in [
        None,
        Some(motor_protocol::RemoteCacheTotals {
            hits: 7,
            misses: 3,
            errors: u64::MAX,
            puts_accepted: 5,
            puts_duplicate: 4,
            puts_failed: 3,
            puts_refused: 2,
            put_bytes_accepted: u64::MAX,
        }),
    ] {
        buffer.0.lock().unwrap().clear();
        let mut h = host();
        started(&mut h, JOB, 1);
        let mut ended = event(3, TenantEventKind::Terminal, Some(JOB), None);
        ended.remote_cache_totals = totals;
        tracing::dispatcher::with_default(&capture, || {
            tracing::callsite::rebuild_interest_cache();
            h.event(RUNNER, &ended, MS + 3000).unwrap();
            h.event(RUNNER, &ended, MS + 3000).unwrap();
        });
        let log = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<_> = log
            .lines()
            .filter(|line| line.contains("job remote cache totals (guest-reported)"))
            .collect();
        assert_eq!(lines.len(), usize::from(totals.is_some()), "{log}");
        if totals.is_some() {
            let line = lines[0];
            for field in [
                format!("job_id={JOB}"),
                "hits=7".into(),
                "misses=3".into(),
                format!("errors={}", u64::MAX),
                "puts_accepted=5".into(),
                "puts_duplicate=4".into(),
                "puts_failed=3".into(),
                "puts_refused=2".into(),
                format!("put_bytes_accepted={}", u64::MAX),
            ] {
                assert!(line.contains(&field), "{line}");
            }
            assert!(!line.contains("Some("), "{line}");
        }
        h.receive_terminal(JOB, terminal(JOB, "exit"), MS + 3000)
            .unwrap();
        h.terminal_delivered(JOB, MS + 3000).unwrap();
        let request = h
            .snapshot
            .outbox
            .iter()
            .find(|r| r.path.ends_with("/usage"))
            .unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body,
            json!({
                "job_id": JOB, "vcpus": 1, "started_at_ms": MS, "ended_at_ms": MS + 3000,
                "mem_peak_mib": null, "egress_bytes": null, "outcome": "exit"
            })
        );
        assert!(serde_json::from_slice::<motor_lease::Usage>(&request.body).is_ok());
        assert!(serde_json::to_value(&h.snapshot.billing[JOB])
            .unwrap()
            .get("remote_cache_totals")
            .is_none());
    }
}

#[test]
fn observed_usage_ignores_guest_clocks_caps_and_maps_all_outcomes() {
    for (outcome, killed, expected) in [
        ("exit", None, UsageOutcome::Exit),
        ("signal", None, UsageOutcome::Signal),
        ("signal", Some("deadline"), UsageOutcome::Timeout),
        ("signal", Some("cancel"), UsageOutcome::Cancelled),
        ("cancelled", None, UsageOutcome::Cancelled),
    ] {
        let mut h = host();
        started(&mut h, JOB, 1);
        let mut frame = terminal(JOB, outcome);
        if let Some(killed) = killed {
            frame["killed"] = json!(killed);
        }
        end(&mut h, JOB, 3, MS + 3000, frame);
        let b = &h.snapshot.billing[JOB];
        let usage = b.usage.as_ref().unwrap();
        assert_eq!((usage.started_at_ms, usage.ended_at_ms), (MS, MS + 3000));
        assert_eq!(usage.outcome, expected);
        assert_eq!((usage.mem_peak_mib, usage.egress_bytes), (None, None));
        assert_eq!(b.hosted_terminal.as_ref().unwrap()["billed_vcpu_ms"], 3000);
    }
    let mut h = host();
    admitted(&mut h, JOB, 1);
    end(
        &mut h,
        JOB,
        2,
        MS + 3000,
        terminal(JOB, "refused_before_start"),
    );
    let usage = h.snapshot.billing[JOB].usage.as_ref().unwrap();
    assert_eq!(
        (usage.started_at_ms, usage.ended_at_ms, usage.outcome),
        (MS + 3000, MS + 3000, UsageOutcome::Cancelled)
    );
}

#[test]
fn replay_boundary_distinguishes_outage_events_from_new_live_observations_and_old_runners_bill_zero(
) {
    for boundary in [true, false] {
        let mut h = host();
        admitted(&mut h, JOB, 1);
        admitted(&mut h, JOB2, 2);
        h.snapshot.last_alive = MS + 1000;
        h.start_billing(MS + 5000).unwrap();
        let mut stream = LifecycleStream::default();
        if boundary {
            stream
                .boundary(&json!({"type":"event_replay","through_seq":4}))
                .unwrap();
        }
        for (seq, job, kind, now) in [
            (3, JOB, TenantEventKind::Started, MS + 5100),
            (4, JOB, TenantEventKind::Terminal, MS + 5200),
            (5, JOB2, TenantEventKind::Started, MS + 6000),
            (6, JOB2, TenantEventKind::Terminal, MS + 9000),
        ] {
            h.event_observed(
                RUNNER,
                &event(seq, kind, Some(job), None),
                now,
                stream.is_live(seq),
            )
            .unwrap();
        }
        h.receive_terminal_observed(JOB, terminal(JOB, "exit"), MS + 10000, false)
            .unwrap();
        h.receive_terminal_observed(JOB2, terminal(JOB2, "exit"), MS + 10000, false)
            .unwrap();
        let replay = h.snapshot.billing[JOB].usage.as_ref().unwrap();
        assert_eq!(
            (replay.started_at_ms, replay.ended_at_ms),
            (MS + 5000, MS + 5000)
        );
        let live = h.snapshot.billing[JOB2].usage.as_ref().unwrap();
        assert_eq!(
            live.ended_at_ms - live.started_at_ms,
            if boundary { 3000 } else { 0 }
        );
        if boundary {
            assert_eq!(live.started_at_ms, MS + 6000);
        }
    }
}

#[test]
fn backstop_cancel_waits_thirty_seconds_after_runner_cap() {
    for provider_managed in [false, true] {
        let mut h = host();
        started(&mut h, JOB, 1);
        h.provider_managed = provider_managed;
        let cap = MS + 30_000;
        for now in [cap, cap + 29_999] {
            h.billing_tick(now).unwrap();
            assert!(
                !h.snapshot.pending_cancels.contains_key(JOB),
                "cancel queued at {now}"
            );
            assert!(!h.snapshot.billing[JOB].cancelled_at_cap);
            assert!(!h.snapshot.billing[JOB].host_settled);
        }
        h.billing_tick(cap + 30_000).unwrap();
        assert_eq!(
            h.snapshot.pending_cancels.get(JOB).map(String::as_str),
            Some(RUNNER)
        );
        assert!(!h.snapshot.billing[JOB].host_settled);
        if !provider_managed {
            h.billing_tick(cap + 299_999).unwrap();
            assert!(!h.snapshot.billing[JOB].host_settled);
            lost_tick(&mut h, cap + 330_000);
            assert!(h.snapshot.billing[JOB].host_settled);
        }
    }
}

#[test]
fn watchdog_cancels_drops_share_across_restart_and_settles_once() {
    let dir = scratch();
    let mut h = disk_host(dir.path());
    started(&mut h, JOB, 1);
    started(&mut h, JOB2, 3);
    // The second command starts later and remains inside its own runtime cap.
    h.snapshot.leases.get_mut(JOB2).unwrap().started_at_ms = Some(MS + 20_000);
    h.snapshot.leases.get_mut(JOB2).unwrap().claims.max_s = 600;
    h.billing_tick(MS + 30_000).unwrap();
    assert_eq!(h.checked_share(RUNNER, MS + 30_000), Some(1));
    assert!(!h.snapshot.pending_cancels.contains_key(JOB));
    h.billing_tick(MS + 60_000).unwrap();
    assert!(h.snapshot.pending_cancels.contains_key(JOB));
    h.cancel_delivered(JOB).unwrap();
    drop(h);
    let mut h = disk_host(dir.path());
    assert_eq!(h.checked_share(RUNNER, MS + 31_000), Some(1));
    h.billing_tick(MS + 329_999).unwrap();
    assert!(!h.snapshot.billing[JOB].host_settled);
    lost_tick(&mut h, MS + 360_000);
    assert!(h.snapshot.billing[JOB].host_settled);
    end(&mut h, JOB2, 5, MS + 361_000, terminal(JOB2, "exit"));
    assert_eq!(
        h.snapshot.billing[JOB2].usage.as_ref().unwrap().outcome,
        UsageOutcome::Exit
    );
    h.billing_tick(MS + 420_000).unwrap();
    let original = serde_json::to_vec(&h.snapshot.billing[JOB].usage).unwrap();
    h.event(
        RUNNER,
        &event(6, TenantEventKind::Terminal, Some(JOB), None),
        MS + 420_000,
    )
    .unwrap();
    h.receive_terminal(JOB, terminal(JOB, "exit"), MS + 420_000)
        .unwrap();
    assert_eq!(
        serde_json::to_vec(&h.snapshot.billing[JOB].usage).unwrap(),
        original
    );
    let usage = h.snapshot.billing[JOB].usage.as_ref().unwrap();
    assert_eq!(
        (usage.outcome, usage.ended_at_ms - usage.started_at_ms),
        (UsageOutcome::Lost, 30_000)
    );
    assert_eq!(
        h.snapshot
            .outbox
            .iter()
            .filter(|r| r.job.as_deref() == Some(JOB))
            .count(),
        1
    );
}

#[test]
fn port52_terminal_disarms_watchdog_and_preserves_real_result_with_port53_down() {
    for receipt in [61_000, 89_000] {
        let mut h = host();
        started(&mut h, JOB, 1);
        h.billing_tick(MS + 60_000).unwrap();
        h.receive_terminal(JOB, terminal(JOB, "exit"), MS + receipt)
            .unwrap();
        h.billing_tick(MS + 90_000).unwrap();
        h.billing_tick(MS + receipt + 30_000).unwrap();
        let b = &h.snapshot.billing[JOB];
        assert!(!b.host_settled);
        assert_eq!(b.terminal.as_ref().unwrap()["outcome"]["type"], "exit");
        let usage = b.usage.as_ref().unwrap();
        assert_eq!(
            (usage.outcome, usage.ended_at_ms - usage.started_at_ms),
            (UsageOutcome::Timeout, 30_000)
        );
    }
}

#[test]
fn synthesized_frames_are_durable_identical_unsequenced_and_cursor_filtered() {
    let dir = scratch();
    let mut h = disk_host(dir.path());
    started(&mut h, JOB, 1);
    h.watermark(JOB, 7).unwrap();
    lost_tick(&mut h, MS + 360_000);
    let expected = h.host_settled_frames(JOB, 0).unwrap();
    h.watermark(JOB, 100).unwrap();
    assert_eq!(h.host_settled_frames(JOB, 0).unwrap(), expected);
    assert_eq!(expected[0]["seq"], 8);
    assert_eq!(expected[0]["truncated_before_seq"], 8);
    assert!(expected[1].get("seq").is_none());
    assert!(expected[2].get("seq").is_none());
    // Use the actual protocol decoder, not just a JSON proxy for a terminal.
    for frame in &expected {
        motor_protocol::decode_frame(&serde_json::to_vec(frame).unwrap()).unwrap();
    }
    drop(h);
    let h = disk_host(dir.path());
    for _ in 0..2 {
        assert_eq!(h.host_settled_frames(JOB, 0).unwrap(), expected);
        assert_eq!(h.host_settled_frames(JOB, 8).unwrap(), expected);
        assert_eq!(h.host_settled_frames(JOB, 9).unwrap(), expected[1..]);
    }
}

#[test]
fn hosted_terminal_delivery_or_sixty_second_grace_enqueues_usage_once() {
    for delivered in [true, false] {
        let mut h = host();
        started(&mut h, JOB, 1);
        end(&mut h, JOB, 3, MS + 3000, terminal(JOB, "exit"));
        h.billing_tick(MS + 62_999).unwrap();
        assert!(h.snapshot.outbox.is_empty());
        if delivered {
            h.terminal_delivered(JOB, MS + 62_999).unwrap();
        } else {
            h.billing_tick(MS + 63_000).unwrap();
        }
        assert_eq!(h.snapshot.outbox.len(), 1);
        h.terminal_delivered(JOB, MS + 70_000).unwrap();
        assert_eq!(h.snapshot.outbox.len(), 1);
        let figure = h.snapshot.billing[JOB].hosted_terminal.clone();
        let request = h.snapshot.outbox[0].clone();
        assert!(h
            .finish_request(
                &request,
                200,
                &json!({"job_id":JOB,"settled_vcpu_ms":2000,"released_vcpu_ms":0})
            )
            .unwrap());
        assert!(h.snapshot.outbox.is_empty());
        assert_eq!(h.snapshot.billing[JOB].hosted_terminal, figure);
    }
}

#[test]
fn an_undelivered_lease_is_queued_and_a_released_one_is_reported_reserved() {
    let mut h = host();
    let (id, _) = h.claim(claims(JOB), MS).unwrap();
    let hb = h.heartbeat(MS, 123, true);
    assert_eq!((hb.free_mem_mib, hb.queued), (123, 1));
    // Admission alone does not establish that the guest holds a workspace.
    assert!(hb.warm.is_empty());
    h.close(id).unwrap();
    let hb = h.heartbeat(MS, 123, true);
    assert_eq!(hb.running[0].state, JobState::Reserved);
}

#[test]
fn usage_outbox_finals_advance_retry_bodies_are_unchanged_and_counter_is_durable() {
    let dir = scratch();
    let mut h = disk_host(dir.path());
    h.start_billing(MS).unwrap();
    started(&mut h, JOB, 1);
    end(&mut h, JOB, 3, MS + 3000, terminal(JOB, "exit"));
    h.terminal_delivered(JOB, MS + 3000).unwrap();
    let r = h.snapshot.outbox[0].clone();
    let key = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
    let first = sign_request(&mut h, "host", &r, MS + 3000, &key).unwrap();
    let bytes = r.body.clone();
    assert!(!h.finish_request(&r, 503, &json!({})).unwrap());
    drop(h);
    let mut h = disk_host(dir.path());
    h.start_billing(MS + 90_000).unwrap();
    let retry = h.snapshot.outbox[0].clone();
    let second = sign_request(&mut h, "host", &retry, MS + 90_000, &key).unwrap();
    assert!(second.counter > first.counter);
    assert!(second.timestamp > first.timestamp);
    assert_ne!(first.signature, second.signature);
    assert_eq!(h.snapshot.outbox[0].body, bytes);
    for (status, error) in [
        (409, "usage_conflict"),
        (409, "job_settled"),
        (404, "job_unknown"),
    ] {
        let mut next = h.snapshot.clone();
        next.outbox = vec![r.clone()];
        let mut h = Host::new(settings(), next, Box::<MemoryJournal>::default());
        assert!(h
            .finish_request(&r, status, &json!({"error":error}))
            .unwrap());
        assert!(h.snapshot.outbox.is_empty());
    }
    h.expire_outbox(MS + 3000 + OUTBOX_MAX_AGE_MS).unwrap();
    assert!(h.snapshot.outbox.is_empty());
    assert_eq!(
        std::fs::read_dir(dir.path().join("outbox-expired"))
            .unwrap()
            .count(),
        1
    );
}

#[derive(Clone, Default)]
pub(super) struct Logs(pub(super) Arc<Mutex<Vec<String>>>);
impl tracing::Subscriber for Logs {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Visitor(String);
        impl tracing::field::Visit for Visitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{}={value:?} ", field.name()));
            }
        }
        let mut visitor = Visitor(format!("{} ", event.metadata().level()));
        event.record(&mut visitor);
        self.0.lock().unwrap().push(visitor.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

type JobStatusHook = Box<dyn Fn(&Value) -> Value + Send>;

struct DiagnosticsControl {
    requests: Mutex<Vec<Value>>,
    arrived: std::sync::mpsc::Sender<String>,
    release: (Mutex<bool>, std::sync::Condvar),
    reply: Option<Value>,
    cancels: Mutex<Vec<String>>,
    job_status_hook: Mutex<Option<JobStatusHook>>,
}
impl DiagnosticsControl {
    fn new(reply: Option<Value>, blocked: bool) -> (Arc<Self>, std::sync::mpsc::Receiver<String>) {
        let (arrived, receive) = std::sync::mpsc::channel();
        (
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                arrived,
                release: (Mutex::new(!blocked), std::sync::Condvar::new()),
                reply,
                cancels: Mutex::new(Vec::new()),
                job_status_hook: Mutex::new(None),
            }),
            receive,
        )
    }
    fn release(&self) {
        *self.release.0.lock().unwrap() = true;
        self.release.1.notify_all();
    }
}
impl motor_host::helper::Control for DiagnosticsControl {
    fn host_available_mib(&self) -> anyhow::Result<u64> {
        Ok(100_000)
    }
    fn online_cpus(&self) -> anyhow::Result<u32> {
        Ok(4)
    }
    fn admin(&self, _: &str, request: &Value) -> anyhow::Result<Value> {
        if request["op"] == "job_status" {
            if let Some(hook) = self.job_status_hook.lock().unwrap().as_ref() {
                return Ok(hook(request));
            }
        }
        if request["op"] != "diagnostics" {
            if request["op"] == "cancel" {
                self.cancels
                    .lock()
                    .unwrap()
                    .push(request["job_id"].as_str().unwrap().to_owned());
            }
            return Ok(json!({"ok":true}));
        }
        self.requests.lock().unwrap().push(request.clone());
        let _ = self
            .arrived
            .send(request["jti"].as_str().unwrap().to_owned());
        let _released = self
            .release
            .1
            .wait_while(self.release.0.lock().unwrap(), |released| !*released)
            .unwrap();
        self.reply
            .clone()
            .ok_or_else(|| anyhow::anyhow!("diagnostic transport failed"))
    }
    fn available_bytes(&self) -> anyhow::Result<u64> {
        Ok(u64::MAX)
    }
}

#[test]
fn lost_settlement_fetches_each_job_once_caps_jobs_and_never_blocks_a_tick() {
    let logs = Logs::default();
    let captured = logs.0.clone();
    tracing::subscriber::with_default(logs, || {
        let mut h = host();
        h.settings = HostSettings::Sandbox { vcpu_ceiling: 8 };
        let lost: Vec<_> = (0..4)
            .map(|i| format!("00000000-0000-7000-8000-{:012x}", i + 100))
            .collect();
        for (index, job) in lost.iter().enumerate() {
            started(&mut h, job, index as u64 * 2 + 1);
        }
        started(&mut h, JOB, 9);
        h.snapshot.leases.get_mut(JOB).unwrap().claims.max_s = 600;
        h.guest_ready(RUNNER, 1).unwrap();
        let (control, arrived) =
            DiagnosticsControl::new(Some(json!({"ok":true,"journal":{"entries":[]}})), true);
        let runtime = motor_host::server::Runtime::new("host".into(), h, control.clone());
        runtime.tick(MS + 330_000).unwrap();
        runtime.tick(MS + 360_000).unwrap();
        let jobs: std::collections::BTreeSet<_> = (0..3)
            .map(|_| {
                arrived
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
            })
            .collect();
        assert_eq!(jobs, lost[..3].iter().cloned().collect());
        runtime.tick(MS + 360_001).unwrap();
        assert_eq!(control.requests.lock().unwrap().len(), 3);
        for request in control.requests.lock().unwrap().iter() {
            assert_eq!(request["op"], "diagnostics");
            assert_eq!(request["since_unix_s"], MS / 1000);
        }
        end(
            &mut runtime.host.lock().unwrap(),
            JOB,
            11,
            MS + 361_000,
            terminal(JOB, "exit"),
        );
        let (done, completed) = std::sync::mpsc::channel();
        let tick_runtime = runtime.clone();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let tick = std::thread::spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                let _ = done.send(tick_runtime.tick(MS + 361_000));
            })
        });
        let result = completed.recv_timeout(std::time::Duration::from_secs(5));
        // Always release the blocked read-only queries, including on a failed assertion.
        control.release();
        result
            .expect("a tick waited on a diagnostics query")
            .unwrap();
        tick.join().unwrap();
    });
    let captured = captured.lock().unwrap();
    let lost: Vec<_> = captured
        .iter()
        .filter(|s| s.contains("lease_settled_lost_guest_unconfirmed"))
        .collect();
    assert_eq!(lost.len(), 4);
    for event in lost {
        assert!(event.starts_with("WARN "));
        for field in [
            "job_id=",
            "tenant=",
            "started_at_ms=",
            "max_s=30",
            "cap_ms=",
        ] {
            assert!(event.contains(field), "{event}");
        }
    }
}

#[test]
fn lost_diagnostics_bound_journal_entries_and_unicode_lines() {
    let entries: Vec<_> = (0..55).map(|index| json!({"unix_us":MS * 1000,
        "message":if index == 0 { "first\nsecond".into() } else { format!("{}SHOULD_NOT_APPEAR", "é".repeat(300)) }
    })).collect();
    let (control, _) = DiagnosticsControl::new(
        Some(json!({"ok":true,"journal":{"entries":entries}})),
        false,
    );
    let logs = Logs::default();
    let captured = logs.0.clone();
    tracing::subscriber::with_default(logs, || {
        crate::lost_diagnostics::collect(
            control,
            RUNNER,
            vec![(JOB.into(), MS / 1000)],
            std::time::Duration::from_secs(5),
        )
    });
    let captured = captured.lock().unwrap();
    let lines: Vec<_> = captured
        .iter()
        .filter(|s| s.contains("lost_job_runner_log"))
        .collect();
    assert_eq!(lines.len(), 50);
    assert!(lines[0].contains("line=first second"), "{}", lines[0]);
    for line in &lines[1..] {
        assert_eq!(line.chars().filter(|c| *c == 'é').count(), 300);
        assert!(!line.contains("SHOULD_NOT_APPEAR"));
        assert!(line.contains(JOB));
    }
    assert!(captured
        .iter()
        .any(|s| s.contains("lost_job_diagnostics_finished") && s.contains("truncated=true")));
}

#[test]
fn lost_diagnostics_failures_and_shared_timeout_are_logged_without_late_entries() {
    for reply in [
        None,
        Some(json!({"ok":false})),
        Some(json!({"ok":true,"journal":{"unavailable":true}})),
        Some(json!({"ok":true,"journal":{"unavailable":true,"error":{
            "type":"journal_command_failed", "exit_status":7, "stderr_tail":"Permission denied"
        }}})),
    ] {
        let command_failure = reply
            .as_ref()
            .is_some_and(|reply| reply["journal"]["error"]["type"] == "journal_command_failed");
        let (control, _) = DiagnosticsControl::new(reply, false);
        let logs = Logs::default();
        let captured = logs.0.clone();
        tracing::subscriber::with_default(logs, || {
            crate::lost_diagnostics::collect(
                control,
                RUNNER,
                vec![(JOB.into(), MS / 1000)],
                std::time::Duration::from_secs(5),
            )
        });
        let captured = captured.lock().unwrap();
        assert_eq!(
            captured
                .iter()
                .filter(|s| s.starts_with("WARN ") && s.contains("lost_job_diagnostics_failed"))
                .count(),
            1
        );
        assert!(!captured.iter().any(|s| s.contains("lost_job_runner_log")));
        if command_failure {
            assert!(captured
                .iter()
                .any(|s| s.contains("exit_status") && s.contains("Permission denied")));
        }
    }
    let (control, _) = DiagnosticsControl::new(
        Some(json!({"ok":true,"journal":{"entries":[{"message":"LATE_ENTRY"}]}})),
        true,
    );
    let logs = Logs::default();
    let captured = logs.0.clone();
    tracing::subscriber::with_default(logs, || {
        crate::lost_diagnostics::collect(
            control.clone(),
            RUNNER,
            vec![(JOB.into(), MS / 1000), (JOB2.into(), MS / 1000)],
            std::time::Duration::from_millis(10),
        )
    });
    control.release();
    let captured = captured.lock().unwrap();
    assert_eq!(
        captured
            .iter()
            .filter(|s| s.starts_with("WARN ") && s.contains("lost_job_diagnostics_timed_out"))
            .count(),
        2
    );
    assert!(!captured.iter().any(|s| s.contains("LATE_ENTRY")));
}

#[test]
fn replaced_job_usage_conflict_is_final_and_logged_as_expected_once() {
    let logs = Logs::default();
    let captured = logs.0.clone();
    tracing::subscriber::with_default(logs, || {
        let mut h = host();
        started(&mut h, JOB, 1);
        end(&mut h, JOB, 3, MS + 3000, terminal(JOB, "exit"));
        h.terminal_delivered(JOB, MS + 3000).unwrap();
        let request = h.snapshot.outbox[0].clone();
        assert!(h
            .finish_request(&request, 409, &json!({"error":"job_conflict"}))
            .unwrap());
        assert!(h.snapshot.outbox.is_empty());
        h.billing_tick(MS + 4000).unwrap();
        assert!(h.snapshot.outbox.is_empty());
    });
    let captured = captured.lock().unwrap();
    assert_eq!(
        captured
            .iter()
            .filter(|s| s.contains("usage_ignored_after_replace"))
            .count(),
        1
    );
    assert!(!captured.iter().any(
        |s| s.contains("usage_billing_diverged") || s.contains("usage_reconciliation_required")
    ));
}

#[test]
fn differing_settlement_and_final_409_log_divergence_but_never_change_caller_figure() {
    let logs = Logs::default();
    let captured = logs.0.clone();
    tracing::subscriber::with_default(logs, || {
        for (status, reply) in [
            (
                200,
                json!({"job_id":JOB,"settled_vcpu_ms":1,"released_vcpu_ms":29999}),
            ),
            (409, json!({"error":"job_settled"})),
        ] {
            let mut h = host();
            started(&mut h, JOB, 1);
            end(&mut h, JOB, 3, MS + 3000, terminal(JOB, "exit"));
            h.terminal_delivered(JOB, MS + 3000).unwrap();
            let figure = h.snapshot.billing[JOB].hosted_terminal.clone();
            let request = h.snapshot.outbox[0].clone();
            h.finish_request(&request, status, &reply).unwrap();
            assert_eq!(h.snapshot.billing[JOB].hosted_terminal, figure);
        }
    });
    assert_eq!(
        captured
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.contains("usage_billing_diverged"))
            .count(),
        2
    );
    assert_eq!(
        captured
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.contains("usage_reconciliation_required"))
            .count(),
        1
    );
}

#[test]
fn retention_deletes_records_just_past_the_retention_period_and_keeps_unsettled_reports() {
    use motor_host::billing::{RECORD_RETENTION_MS, RETENTION_INTERVAL_MS};
    let dir = scratch();
    let mut h = disk_host(dir.path());
    h.consume_nonce("nonce".into(), NOW, NOW).unwrap();
    // JOB ends one millisecond before JOB2. Its usage report is never
    // confirmed, so after the 30-day retry window it is set aside.
    started(&mut h, JOB, 1);
    end(&mut h, JOB, 3, MS + 3000, terminal(JOB, "exit"));
    h.terminal_delivered(JOB, MS + 3000).unwrap();
    started(&mut h, JOB2, 4);
    end(&mut h, JOB2, 6, MS + 3001, terminal(JOB2, "exit"));
    h.terminal_delivered(JOB2, MS + 3001).unwrap();
    let settled = h.snapshot.outbox[1].clone();
    assert!(h
        .finish_request(
            &settled,
            200,
            &json!({"job_id":JOB2,"settled_vcpu_ms":3001,"released_vcpu_ms":0})
        )
        .unwrap());
    h.expire_outbox(MS + 3000 + OUTBOX_MAX_AGE_MS).unwrap();
    assert_eq!(h.snapshot.expired_outbox.len(), 1);
    let archive = dir.path().join("outbox-expired");
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 1);
    // JOB3 finished as long ago as JOB, but its report is still queued and
    // inside its retry window (re-queued a day before the pass).
    started(&mut h, JOB3, 7);
    end(&mut h, JOB3, 9, MS + 3000, terminal(JOB3, "exit"));
    h.terminal_delivered(JOB3, MS + 3000).unwrap();
    let boundary = MS + 3001 + RECORD_RETENTION_MS;
    h.snapshot.outbox[0].created_ms = boundary - 86_400_000;

    // JOB2 finished exactly one retention period ago: not more, so it stays.
    assert_eq!(h.prune_retention(boundary - 1).unwrap(), 0);
    assert_eq!(h.retention_tick(boundary).unwrap(), 1);
    assert!(h.snapshot.nonces.is_empty());
    for (job, kept) in [(JOB, false), (JOB2, true), (JOB3, true)] {
        assert_eq!(h.snapshot.leases.contains_key(job), kept, "{job} lease");
        assert_eq!(h.snapshot.billing.contains_key(job), kept, "{job} billing");
    }
    assert!(h.snapshot.expired_outbox.is_empty());
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 0);
    // The pruned state is what the journal holds after a restart.
    drop(h);
    let mut h = disk_host(dir.path());
    assert!(!h.snapshot.leases.contains_key(JOB));
    assert!(h.snapshot.leases.contains_key(JOB2));
    // A pass is not repeated before its interval: the tick one millisecond
    // later skips JOB2 even though it is then past the retention period.
    assert_eq!(h.retention_tick(boundary).unwrap(), 0);
    assert_eq!(h.retention_tick(boundary + 1).unwrap(), 0);
    assert!(h.snapshot.leases.contains_key(JOB2));
    // A pass at that instant deletes JOB2. JOB3 is far older but still
    // unsettled inside its retry window, so it survives.
    assert_eq!(h.prune_retention(boundary + 1).unwrap(), 1);
    assert!(!h.snapshot.leases.contains_key(JOB2));
    assert!(h.snapshot.leases.contains_key(JOB3));
    assert_eq!(
        h.retention_tick(boundary + RETENTION_INTERVAL_MS).unwrap(),
        0
    );
    assert!(h.snapshot.leases.contains_key(JOB3));
    // Once the retry window lapses the report is set aside, and the next pass
    // deletes it with the rest of JOB3's records.
    let lapsed = boundary - 86_400_000 + OUTBOX_MAX_AGE_MS;
    h.expire_outbox(lapsed).unwrap();
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 1);
    assert_eq!(h.prune_retention(lapsed).unwrap(), 1);
    assert!(h.snapshot.leases.is_empty() && h.snapshot.billing.is_empty());
    assert!(h.snapshot.outbox.iter().all(|r| r.job.is_none()));
    assert!(h.snapshot.expired_outbox.is_empty());
    assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 0);
}

#[test]
fn retention_never_deletes_a_running_lease_and_drains_a_backlog_in_bounded_passes() {
    use motor_host::billing::{RECORD_RETENTION_MS, RETENTION_BATCH};
    let mut h = host();
    started(&mut h, JOB, 1);
    end(&mut h, JOB, 3, MS + 3000, terminal(JOB, "exit"));
    h.billing_tick(MS + 63_000).unwrap();
    let request = h.snapshot.outbox[0].clone();
    h.finish_request(
        &request,
        200,
        &json!({"job_id":JOB,"settled_vcpu_ms":3000,"released_vcpu_ms":0}),
    )
    .unwrap();
    let finished = h.snapshot.leases[JOB].clone();
    let total = RETENTION_BATCH + 10;
    for n in 0..total {
        h.snapshot
            .leases
            .insert(format!("old-{n:04}"), finished.clone());
    }
    started(&mut h, JOB2, 4);
    let later = MS + 3000 + RECORD_RETENTION_MS + 1;
    assert_eq!(h.retention_tick(later).unwrap(), RETENTION_BATCH);
    // A full batch leaves the next pass due at once, on the next tick.
    assert_eq!(
        h.retention_tick(later).unwrap(),
        total + 1 - RETENTION_BATCH
    );
    assert_eq!(h.snapshot.leases.keys().collect::<Vec<_>>(), vec![JOB2]);
}

#[test]
fn absent_burst_telemetry_preserves_heartbeat_and_usage_bytes() {
    let mut h = host();
    assert_eq!(
        serde_json::to_string(&h.heartbeat(MS, 245760, true)).unwrap(),
        r#"{"free_vcpus":0,"free_mem_mib":245760,"queued":0,"warm":[],"running":[],"healthy":true}"#
    );
    started(&mut h, JOB, 1);
    end(&mut h, JOB, 3, MS + 3000, terminal(JOB, "exit"));
    h.terminal_delivered(JOB, MS + 3000).unwrap();
    let request = h
        .snapshot
        .outbox
        .iter()
        .find(|r| r.path.ends_with("/usage"))
        .unwrap();
    assert_eq!(
        std::str::from_utf8(&request.body).unwrap(),
        r#"{"job_id":"00000000-0000-7000-8000-000000000001","vcpus":1,"started_at_ms":1800000000000,"ended_at_ms":1800000003000,"mem_peak_mib":null,"egress_bytes":null,"outcome":"exit"}"#
    );
}

#[test]
fn usage_reports_only_observed_memory_kill_causes_and_never_invents_overage() {
    for burst in [None, Some(8192)] {
        for cause in [
            None,
            Some("job_limit"),
            Some("host_pressure"),
            Some("host_oom"),
            Some("unknown"),
        ] {
            let mut h = host();
            let mut c = claims(JOB);
            c.mem_burst_mib = burst;
            let (connection, _) = h.claim(c, MS).unwrap();
            h.delivered(connection).unwrap();
            for (seq, kind) in [
                (1, TenantEventKind::Admitted),
                (2, TenantEventKind::Started),
            ] {
                h.event(RUNNER, &event(seq, kind, Some(JOB), None), MS)
                    .unwrap();
            }
            let mut frame = serde_json::to_value(
                motor_protocol::TerminalRecord::new(
                    JOB.parse().unwrap(),
                    motor_protocol::Outcome::Signal { signal: 9 },
                    3000,
                    0,
                    0,
                )
                .with_ran(motor_protocol::Ran::Remote),
            )
            .unwrap();
            if let Some(cause) = cause {
                frame["oom_kill"] =
                    serde_json::to_value(motor_protocol::OomKill::new(cause)).unwrap();
            }
            end(&mut h, JOB, 3, MS + 3000, frame);
            h.terminal_delivered(JOB, MS + 3000).unwrap();
            let request = h
                .snapshot
                .outbox
                .iter()
                .find(|r| r.path.ends_with("/usage"))
                .unwrap();
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let expected = cause.filter(|cause| *cause != "unknown");
            assert_eq!(
                body.get("oom_kill"),
                expected.map(|cause| json!(cause)).as_ref()
            );
            assert!(body.get("mem_over_mib_ms").is_none());
            assert_eq!(
                h.snapshot.billing[JOB].hosted_terminal.as_ref().unwrap()["billed_vcpu_ms"],
                3000
            );
        }
    }
}
