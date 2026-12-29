use super::heartbeat_tests::{hold_disk_waiter_memory, memory_sample};
use super::*;
use std::sync::atomic::AtomicU64;

#[tokio::test]
async fn cancelling_a_memory_waiter_releases_its_hold() {
    let (runtime, _, _) = fixture();
    let ready = hold_disk_waiter_memory(&mut runtime.host.lock().unwrap());
    let frame = json!({"type":"cancel", "job_id":JOB2});
    assert!(cancel(
        &runtime,
        &claims(JOB2),
        &mut tokio::io::sink(),
        &frame,
        0,
        None
    )
    .await
    .unwrap());
    let host = runtime.host.lock().unwrap();
    assert!(host.snapshot.per_job.executions[JOB2].ended);
    assert_eq!(host.job_placeable_mem_mib(ready + 60_000), 70);
}

#[test]
fn queue_wait_limit_releases_the_memory_hold_without_extending_the_deadline() {
    let (runtime, _, _) = fixture();
    let ready = hold_disk_waiter_memory(&mut runtime.host.lock().unwrap());
    let launch = Arc::new(Launch::default());
    *launch.boot_ready_at_ms.lock().unwrap() = Some(ready);
    *launch.prestart_limit_ms.lock().unwrap() = Some(70_000);
    runtime
        .job_launches
        .lock()
        .unwrap()
        .insert(JOB2.into(), launch);

    let deadline = ready + 70_000 + crate::billing::BACKSTOP_CANCEL_GRACE_MS;
    memory_sample(&mut runtime.host.lock().unwrap(), deadline - 1, 140);
    runtime.tick_jobs(deadline - 1).unwrap();
    assert_eq!(
        runtime
            .host
            .lock()
            .unwrap()
            .job_placeable_mem_mib(deadline - 1),
        0
    );
    let logs = crate::test_logs::capture(|| runtime.tick_jobs(deadline).unwrap());
    assert_eq!(
        logs.iter()
            .filter(|line| line.contains("job_memory_hold_ended ")
                && line.contains(JOB2)
                && line.contains("reason=\"ended\" "))
            .count(),
        1,
        "{logs:?}"
    );
    let host = runtime.host.lock().unwrap();
    assert_eq!(host.job_placeable_mem_mib(deadline), 70);
    assert!(host.snapshot.per_job.executions[JOB2].ended);
    assert!(host
        .host_settled_frames(JOB2, 0)
        .unwrap()
        .iter()
        .any(|frame| frame["type"] == "terminal"
            && frame["outcome"]["reason"] == "queue_wait_exceeded"));
}

#[test]
fn disk_wait_outlives_token_expiry_before_booting() {
    let (runtime, _, _) = fixture();
    let mut owner = claims(JOB);
    owner.max_s = 3600;
    let id = claim(&runtime, &owner);
    {
        let mut host = runtime.host.lock().unwrap();
        host.begin_job_boot(JOB).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
        host.job_started(JOB, unix_ms()).unwrap();
    }
    let waiting = claims(JOB2);
    claim(&runtime, &waiting);
    let launch = Arc::new(Launch::default());
    *launch.prestart_limit_ms.lock().unwrap() = Some(2_000);
    runtime
        .job_launches
        .lock()
        .unwrap()
        .insert(JOB2.into(), launch);

    let after_expiry = waiting.exp * 1000 + 1;
    runtime.tick_jobs(after_expiry).unwrap();
    let mut host = runtime.host.lock().unwrap();
    assert!(!host.snapshot.per_job.executions[JOB2].ended);
    assert!(!host.snapshot.per_job.executions[JOB2].boot_started);
    assert!(host
        .heartbeat(after_expiry, 0, true)
        .running
        .iter()
        .any(|job| job.job_id == JOB2));
    host.job_stopped_at(JOB, false, after_expiry).unwrap();
    host.record_host_resources(HostResources {
        at_ms: after_expiry,
        available_mem_mib: 1000,
        job_vm_headroom_mib: u64::MAX,
        vcpu_ceiling: 2,
        permit_budget: 4,
    });
    let boot = host.begin_job_boot_at(JOB2, after_expiry).unwrap().unwrap();
    assert_eq!(boot.boot_started_at_ms, Some(after_expiry));
}

const BILLING_ISSUED_S: u64 = 1_800_000_000;
const BILLING_BOOT_MS: u64 = 1_234;

fn billing_claim(job: &str, issued_s: u64) -> Claims {
    let mut c = claims(job);
    c.iat = issued_s;
    c.exp = issued_s + 300;
    c
}

fn billing_launch(runtime: &Runtime) -> Launch {
    let mut host = runtime.host.lock().unwrap();
    let crate::config::HostSettings::PerJob(settings) = &mut host.settings else {
        unreachable!();
    };
    settings.boot_deadline_ms = BILLING_BOOT_MS;
    let launch = Launch::default();
    launch.pending.store(true, Ordering::SeqCst);
    launch
}

fn assert_billing_window_refusal(host: &Host, job: &str) {
    let terminal = host.snapshot.billing[job].terminal.as_ref().unwrap();
    assert_eq!(
        terminal["outcome"],
        json!({"type":"refused_before_start","reason":"transfer_interrupted"})
    );
    assert_eq!(terminal["ran"], "none");
    assert_eq!(
        terminal["refusal_detail"],
        "the job waited 13 minutes; too little time was left to run it on this server, so it never started"
    );
    assert!(!host.snapshot.leases[job].delivered);
    assert!(host.snapshot.per_job.executions[job].ended);
    assert!(host.snapshot.zero_usage.contains_key(job));
}

#[test]
fn billing_window_allows_queued_boot_at_and_just_before_boundary() {
    for before_ms in [1, 0] {
        let (runtime, _, _) = fixture();
        let launch = billing_launch(&runtime);
        let waiting = billing_claim(JOB2, BILLING_ISSUED_S);
        let admitted = BILLING_ISSUED_S * 1000;
        let start = waiting.exp * 1000 + 540_000 - BILLING_BOOT_MS - before_ms;
        {
            let mut host = runtime.host.lock().unwrap();
            memory_sample(&mut host, admitted, 1000);
            host.claim(billing_claim(JOB, BILLING_ISSUED_S), admitted)
                .unwrap();
            host.begin_job_boot_at(JOB, admitted).unwrap().unwrap();
            host.claim(waiting, admitted).unwrap();
            assert!(!host.job_boot_disk_ready(JOB2));
            host.job_stopped_at(JOB, false, start).unwrap();
            memory_sample(&mut host, start, 1000);
        }
        let (boot, _) = runtime
            .authorize_job_boot(JOB2, &launch, || start)
            .unwrap()
            .unwrap();
        assert_eq!(boot.boot_started_at_ms, Some(start));
    }
}

#[test]
fn billing_window_refuses_overrun_and_advances_checkout_queue() {
    const NEXT: &str = "00000000-0000-7000-8000-000000000003";
    let (runtime, fake, storage) = fixture();
    let launch = billing_launch(&runtime);
    let waiting = billing_claim(JOB2, BILLING_ISSUED_S);
    let admitted = BILLING_ISSUED_S * 1000;
    let last_start = waiting.exp * 1000 + 540_000 - BILLING_BOOT_MS;
    let ready = last_start - 60_000;
    let refused_at = last_start + 1;
    let execution = {
        let mut host = runtime.host.lock().unwrap();
        memory_sample(&mut host, admitted, 1000);
        host.claim(billing_claim(JOB, BILLING_ISSUED_S), admitted)
            .unwrap();
        host.begin_job_boot_at(JOB, admitted).unwrap().unwrap();
        host.claim(waiting.clone(), admitted).unwrap();
        host.claim(billing_claim(NEXT, BILLING_ISSUED_S + 1), admitted + 1000)
            .unwrap();
        assert!(!host.job_boot_disk_ready(JOB2));
        assert!(!host.job_boot_disk_ready(NEXT));
        host.job_stopped_at(JOB, false, ready).unwrap();
        memory_sample(&mut host, ready, 140);
        host.snapshot.per_job.executions[JOB2].clone()
    };
    storage.acquire(&execution).unwrap();

    assert!(runtime
        .authorize_job_boot(JOB2, &launch, || ready)
        .unwrap()
        .is_none());
    memory_sample(&mut runtime.host.lock().unwrap(), last_start, 140);
    assert!(runtime
        .authorize_job_boot(JOB2, &launch, || last_start)
        .unwrap()
        .is_none());
    memory_sample(&mut runtime.host.lock().unwrap(), refused_at, 140);
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(host.job_placeable_mem_mib(refused_at), 0);
        assert_eq!(host.job_free_vcpus(refused_at), 6);
    }
    let logs = crate::test_logs::capture(|| {
        assert!(runtime
            .authorize_job_boot(JOB2, &launch, || refused_at)
            .unwrap()
            .is_none());
    });
    {
        let mut host = runtime.host.lock().unwrap();
        assert!(
            host.snapshot.per_job.executions[JOB2].ended,
            "late checkout waiter must end before boot"
        );
        assert!(!host.snapshot.per_job.executions[JOB2].boot_started);
        assert_billing_window_refusal(&host, JOB2);
        assert_eq!(host.job_placeable_mem_mib(refused_at), 70);
        assert_eq!(host.job_free_vcpus(refused_at), 7);
        memory_sample(&mut host, refused_at, 1000);
    }
    assert!(
        fake.calls.lock().unwrap().is_empty(),
        "refusal must not start or stop a VM"
    );
    assert_eq!(storage.releases.lock().unwrap()[JOB2], 1);
    let deadline = waiting.exp * 1000 + 630_000;
    let lines: Vec<_> = logs
        .iter()
        .filter(|line| line.contains("job_billing_window_refused"))
        .collect();
    assert_eq!(lines.len(), 1, "{logs:?}");
    assert!(lines[0].contains(JOB2));
    assert!(lines[0].contains(&format!("deadline_ms={deadline}")));
    assert!(lines[0].contains(&format!("latest_finish_ms={}", deadline + 1)));
    assert!(runtime
        .authorize_job_boot(NEXT, &launch, || refused_at)
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn billing_window_rechecked_before_spooled_run_reaches_guest() {
    let (runtime, fake, storage) = fixture();
    let launch = billing_launch(&runtime);
    let c = billing_claim(JOB, BILLING_ISSUED_S);
    let admitted = BILLING_ISSUED_S * 1000;
    let last_start = c.exp * 1000 + 540_000 - BILLING_BOOT_MS;
    let id = {
        let mut host = runtime.host.lock().unwrap();
        memory_sample(&mut host, admitted, 1000);
        let (id, _) = host.claim(c.clone(), admitted).unwrap();
        memory_sample(&mut host, last_start, 1000);
        id
    };
    let (execution, _) = runtime
        .authorize_job_boot(JOB, &launch, || last_start)
        .unwrap()
        .unwrap();
    runtime.host.lock().unwrap().job_runner_hello(JOB).unwrap();
    let assignment = storage.acquire(&execution).unwrap();
    let mut spool = Spool::create(&assignment.spool).unwrap();
    let value = run(JOB);
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &value).await.unwrap();
    spool
        .append(&Raw {
            bytes,
            value,
            chunk: None,
        })
        .await
        .unwrap();
    let prelude = Replay {
        spool,
        reader: Reader::default(),
        have_replies: 0,
        withdraw_replies: 0,
        hello_len: 0,
    };
    let (relay, mut guest) = UnixStream::pair().unwrap();
    tokio::time::timeout(
        Duration::from_secs(30),
        stream::collect_for_test(&runtime, &c, relay, Some((id, prelude)), || last_start + 1),
    )
    .await
    .unwrap()
    .unwrap();
    let mut received = Vec::new();
    std::io::Read::read_to_end(&mut guest, &mut received).unwrap();
    assert!(
        received.is_empty(),
        "the guest must not receive Run after the window closes"
    );
    assert!(fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
    assert_eq!(storage.releases.lock().unwrap()[JOB], 1);
    assert_billing_window_refusal(&runtime.host.lock().unwrap(), JOB);
}

/// The broker gives up on such a job 75 minutes after its issue:
/// 5 minutes until the token expires, one hour of runtime, 10 more minutes.
const LONG_RUN_S: u64 = 3600;
const LONG_GIVE_UP_MS: u64 = (BILLING_ISSUED_S + 300 + LONG_RUN_S + 600) * 1000;

/// A delivered job whose command has not started, booted by this process.
fn delivered_job(runtime: &Arc<Runtime>, max_s: u64) {
    let mut c = billing_claim(JOB, BILLING_ISSUED_S);
    c.max_s = max_s;
    let at = BILLING_ISSUED_S * 1000;
    let mut host = runtime.host.lock().unwrap();
    memory_sample(&mut host, at, 1000);
    let id = host.claim(c, at).unwrap().0;
    host.begin_job_boot_at(JOB, at).unwrap().unwrap();
    host.job_runner_hello(JOB).unwrap();
    host.delivered(id).unwrap();
    let launch = Launch::default();
    launch.started.store(true, Ordering::Release);
    let launch = Arc::new(launch);
    *launch.boot_ready_at_ms.lock().unwrap() = Some(at);
    *launch.prestart_limit_ms.lock().unwrap() = Some(12 * 60 * 60 * 1000);
    let mut launches = runtime.job_launches.lock().unwrap();
    launches.insert(JOB.into(), launch);
}

fn terminal_of(runtime: &Runtime) -> Option<Value> {
    let host = runtime.host.lock().unwrap();
    host.snapshot.billing.get(JOB)?.terminal.clone()
}

fn acknowledge_deadline(host: &mut Host, at: u64, until: Option<u64>) {
    let hb = host.heartbeat(at, 1000, true);
    host.queue_heartbeat("host", &hb, at).unwrap();
    let request = host.snapshot.outbox.last().unwrap().clone();
    let mut reply = json!({"ignored":[], "closed_subjects":[]});
    if let Some(until) = until {
        reply["deadlines"] = json!([{"job_id":JOB, "until_ms":until.to_string()}]);
    }
    assert!(host.finish_request_at(&request, 200, &reply, at).unwrap());
}

#[test]
fn a_confirmed_deadline_survives_restart_and_a_broker_rollback() {
    let (runtime, _, storage) = fixture();
    let directory = storage.root.path().join("deadline-journal");
    let reopen = |runtime: &Runtime| {
        let (journal, snapshot) = crate::store::SqliteJournal::open(&directory).unwrap();
        let mut host = runtime.host.lock().unwrap();
        *host = Host::new(host.settings.clone(), snapshot, Box::new(journal));
    };
    reopen(&runtime);
    delivered_job(&runtime, LONG_RUN_S);
    let at = BILLING_ISSUED_S * 1000 + 1_200_000;
    let confirmed = LONG_GIVE_UP_MS + 900_000;
    {
        let mut host = runtime.host.lock().unwrap();
        acknowledge_deadline(&mut host, at, Some(confirmed));
        assert_eq!(
            billing_window::window_end_ms(&host.snapshot.leases[JOB]),
            LONG_GIVE_UP_MS,
            "a reserved job cannot extend its checkout wait"
        );
        let event =
            serde_json::from_value(json!({"event_seq":1,"event":"admitted","jti":JOB})).unwrap();
        host.event(JOB, &event, at).unwrap();
        acknowledge_deadline(&mut host, at, Some(confirmed));
        assert_eq!(
            billing_window::window_end_ms(&host.snapshot.leases[JOB]),
            confirmed
        );
    }
    drop(runtime);
    let (runtime, _, _) = fixture();
    reopen(&runtime);
    let mut host = runtime.host.lock().unwrap();
    acknowledge_deadline(&mut host, at + 1, None);
    acknowledge_deadline(&mut host, at + 2, Some(confirmed - 1));
    assert_eq!(
        billing_window::last_finish_ms(&host.snapshot.leases[JOB]),
        confirmed - 60_000
    );
    let started = at + 300_000;
    host.job_started(JOB, started).unwrap();
    let end = started + LONG_RUN_S * 1000;
    acknowledge_deadline(&mut host, started, Some(end + 600_000));
    let execution = &host.snapshot.per_job.executions[JOB];
    assert!(runtime
        .expired_job_deadline(&host, execution, end - 1)
        .is_none());
    let stop = runtime
        .expired_job_deadline(
            &host,
            execution,
            end + crate::billing::BACKSTOP_CANCEL_GRACE_MS,
        )
        .unwrap();
    assert_eq!(stop.limit_source, "claim_runtime_limit");
    assert_eq!(stop.measured_from_ms, Some(started));
}

#[test]
fn a_confirmation_needs_a_matching_admitted_heartbeat_and_a_valid_deadline() {
    let (runtime, _, _) = fixture();
    delivered_job(&runtime, LONG_RUN_S);
    let mut host = runtime.host.lock().unwrap();
    let at = BILLING_ISSUED_S * 1000 + 1_200_000;
    let reserved = host.heartbeat(at, 1000, true);
    host.queue_heartbeat("host", &reserved, at).unwrap();
    let old = host.snapshot.outbox.last().unwrap().clone();
    let event =
        serde_json::from_value(json!({"event_seq":1,"event":"admitted","jti":JOB})).unwrap();
    host.event(JOB, &event, at).unwrap();
    let cap = LONG_GIVE_UP_MS + 6_600_000;
    let reply = json!({"ignored":[], "closed_subjects":[], "deadlines":[{"job_id":JOB,"until_ms":cap.to_string()}]});
    host.finish_request_at(&old, 200, &reply, at).unwrap();
    assert_eq!(
        billing_window::window_end_ms(&host.snapshot.leases[JOB]),
        LONG_GIVE_UP_MS
    );
    acknowledge_deadline(&mut host, at, Some(cap + 1));
    assert_eq!(
        billing_window::window_end_ms(&host.snapshot.leases[JOB]),
        LONG_GIVE_UP_MS
    );
    let admitted = host.heartbeat(at, 1000, true);
    let mut repeated = admitted.clone();
    repeated.running.push(admitted.running[0].clone());
    host.queue_heartbeat("host", &repeated, at).unwrap();
    let duplicate = host.snapshot.outbox.last().unwrap().clone();
    host.finish_request_at(&duplicate, 200, &reply, at).unwrap();
    assert_eq!(
        billing_window::window_end_ms(&host.snapshot.leases[JOB]),
        LONG_GIVE_UP_MS
    );
    host.queue_heartbeat("host", &admitted, at).unwrap();
    let request = host.snapshot.outbox.last().unwrap().clone();
    for bad in [
        Value::Null,
        json!([]),
        json!([{"job_id":JOB,"until_ms":cap}]),
        json!([{"job_id":JOB,"until_ms":format!("0{cap}")}]),
        json!([reply["deadlines"][0], reply["deadlines"][0]]),
        json!([{"job_id":JOB2,"until_ms":cap.to_string()},reply["deadlines"][0]]),
    ] {
        let mut malformed = reply.clone();
        malformed["deadlines"] = bad;
        host.finish_request_at(&request, 200, &malformed, at)
            .unwrap();
        assert_eq!(
            billing_window::window_end_ms(&host.snapshot.leases[JOB]),
            LONG_GIVE_UP_MS
        );
    }
    host.finish_request_at(&request, 503, &reply, at).unwrap();
    assert_eq!(
        billing_window::window_end_ms(&host.snapshot.leases[JOB]),
        LONG_GIVE_UP_MS
    );
    let mut withdrawn = reply;
    withdrawn["ignored"] = json!([JOB]);
    host.finish_request_at(&request, 200, &withdrawn, at)
        .unwrap();
    assert!(host.snapshot.leases[JOB].ignored);
    assert_eq!(
        billing_window::window_end_ms(&host.snapshot.leases[JOB]),
        LONG_GIVE_UP_MS
    );
}

#[test]
fn a_short_command_can_still_start_after_a_long_confirmed_upload() {
    let (runtime, _, _) = fixture();
    delivered_job(&runtime, 12);
    let start = BILLING_ISSUED_S * 1000;
    {
        let mut host = runtime.host.lock().unwrap();
        let event =
            serde_json::from_value(json!({"event_seq":1,"event":"admitted","jti":JOB})).unwrap();
        host.event(JOB, &event, start).unwrap();
    }
    for step in 1..=5 {
        let now = start + step * 300_000;
        assert!(!runtime.end_unfinished_upload(JOB, now).unwrap());
        let mut host = runtime.host.lock().unwrap();
        acknowledge_deadline(&mut host, now, Some(now + 612_000));
    }
    let actual_start = start + 1_799_000;
    let mut host = runtime.host.lock().unwrap();
    host.job_started(JOB, actual_start).unwrap();
    let execution = &host.snapshot.per_job.executions[JOB];
    assert!(runtime
        .expired_job_deadline(&host, execution, actual_start + 11_999)
        .is_none());
    let stop = runtime
        .expired_job_deadline(
            &host,
            execution,
            actual_start + 12_000 + crate::billing::BACKSTOP_CANCEL_GRACE_MS,
        )
        .unwrap();
    assert_eq!(stop.limit_source, "claim_runtime_limit");
}

fn assert_never_started(runtime: &Runtime, detail: &str) {
    let terminal = terminal_of(runtime).unwrap();
    assert_eq!(
        terminal["outcome"],
        json!({"type":"refused_before_start","reason":"transfer_interrupted"})
    );
    assert_eq!(terminal["ran"], "none");
    assert_eq!(terminal["refusal_detail"], detail);
    let host = runtime.host.lock().unwrap();
    assert_eq!(host.snapshot.leases[JOB].started_at_ms, None);
    let inputs = host.snapshot.per_job.executions[JOB]
        .evidence
        .as_ref()
        .and_then(|evidence| evidence.usage_inputs.as_ref())
        .unwrap();
    assert_eq!(
        inputs.started_at_ms, inputs.ended_at_ms,
        "nothing is billed"
    );
}

#[test]
fn a_late_start_shortens_the_time_limit_and_says_so_when_it_ends_the_job() {
    let (runtime, fake, _) = fixture();
    delivered_job(&runtime, LONG_RUN_S);
    let last_finish = LONG_GIVE_UP_MS - 60_000;
    let started = last_finish - 20 * 60_000;
    runtime.tick_jobs(started - 1).unwrap();
    runtime
        .host
        .lock()
        .unwrap()
        .job_started(JOB, started)
        .unwrap();
    runtime.tick_jobs(last_finish - 1).unwrap();
    assert!(!fake.stopped.load(Ordering::Acquire));
    let logs = crate::test_logs::capture(|| runtime.tick_jobs(last_finish).unwrap());
    assert!(fake.stopped.load(Ordering::Acquire));
    assert!(
        logs.iter().any(|line| line.contains("job_deadline_stop")
            && line.contains("limit_source=\"billing_window\"")),
        "{logs:?}"
    );
    let terminal = terminal_of(&runtime).unwrap();
    assert_eq!(terminal["outcome"]["type"], "outcome_unknown");
    assert_eq!(
        terminal["refusal_detail"],
        "server stopped the job: its time limit was shortened to 20 minutes, because it waited or uploaded for 54 minutes before it started"
    );
    let host = runtime.host.lock().unwrap();
    let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
    assert_eq!(usage.ended_at_ms - usage.started_at_ms, 20 * 60_000);
}

#[test]
fn a_job_with_its_full_time_left_keeps_its_time_limit() {
    let (runtime, fake, _) = fixture();
    delivered_job(&runtime, LONG_RUN_S);
    let started = LONG_GIVE_UP_MS - 60_000 - LONG_RUN_S * 1000;
    runtime
        .host
        .lock()
        .unwrap()
        .job_started(JOB, started)
        .unwrap();
    let end = started + LONG_RUN_S * 1000 + crate::billing::BACKSTOP_CANCEL_GRACE_MS;
    runtime.tick_jobs(end - 1).unwrap();
    assert!(!fake.stopped.load(Ordering::Acquire));
    runtime.tick_jobs(end).unwrap();
    assert_eq!(
        terminal_of(&runtime).unwrap()["refusal_detail"],
        "server stopped the job at its runtime limit"
    );
}

/// A claimed job whose Run and the first `sent` of 6 upload bytes wait to be
/// passed on to its booted VM.
async fn spooled_upload(
    runtime: &Arc<Runtime>,
    storage: &Arc<Storage>,
    max_s: u64,
    sent: u64,
) -> (Claims, u64, Replay) {
    let mut c = billing_claim(JOB, BILLING_ISSUED_S);
    c.max_s = max_s;
    let at = BILLING_ISSUED_S * 1000;
    let (id, execution) = {
        let mut host = runtime.host.lock().unwrap();
        memory_sample(&mut host, at, 1000);
        let id = host.claim(c.clone(), at).unwrap().0;
        let execution = host.begin_job_boot_at(JOB, at).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        (id, execution)
    };
    let launch = Launch::default();
    launch.started.store(true, Ordering::Release);
    *launch.boot_ready_at_ms.lock().unwrap() = Some(at);
    *launch.prestart_limit_ms.lock().unwrap() = Some(12 * 60 * 60 * 1000);
    let launches = &runtime.job_launches;
    launches
        .lock()
        .unwrap()
        .insert(JOB.into(), Arc::new(launch));
    let mut request = run(JOB);
    request["timeout"] = json!(max_s);
    request["bundles"] = json!([{
        "index": 0, "repository": request["repository_root"],
        "length": 6, "sha256": "0".repeat(64),
    }]);
    let assignment = storage.acquire(&execution).unwrap();
    let mut spool = Spool::create(&assignment.spool).unwrap();
    let chunk = |offset| json!({"type":"bundle_chunk","index":0,"offset":offset,"data":"YWJj"});
    let chunks = (0..sent / 3).map(|index| chunk(index * 3));
    for value in std::iter::once(request).chain(chunks) {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &value).await.unwrap();
        let frame = Raw {
            bytes,
            value,
            chunk: None,
        };
        spool.append(&frame).await.unwrap();
    }
    let prelude = Replay {
        spool,
        reader: Reader::default(),
        have_replies: 0,
        withdraw_replies: 0,
        hello_len: 0,
    };
    (c, id, prelude)
}

fn first_record(runtime: &Runtime) -> Value {
    let stream = runtime.job_stream(JOB).unwrap();
    stream
        .with_store(|store| Ok(store.cursor_value(0, 0)?.unwrap().2))
        .unwrap()
}

/// Reads what the host passes on, up to the last of `chunks` upload parts.
async fn upload_arrives(guest: &mut tokio::net::UnixStream, chunks: u64) {
    assert_eq!(next_type(guest, "run").await["job_id"], JOB);
    for _ in 0..chunks {
        next_type(guest, "bundle_chunk").await;
    }
}

#[tokio::test]
async fn an_upload_that_trickles_past_the_last_useful_start_ends_as_never_started() {
    // A tenth of an hour must be left, a minute of ten minutes, and never more
    // than the whole limit.
    for (max_s, shortest_s) in [(LONG_RUN_S, 360), (300, 60), (30, 30)] {
        let (runtime, fake, storage) = fixture();
        let (c, id, prelude) = spooled_upload(&runtime, &storage, max_s, 3).await;
        let issued = BILLING_ISSUED_S * 1000;
        let last_start = issued + (300 + max_s + 600 - 60 - shortest_s) * 1000;
        runtime.note_upload_moved(JOB, issued);
        let clock = AtomicU64::new(issued + 2 * 60_000);
        let (relay, guest) = UnixStream::pair().unwrap();
        guest.set_nonblocking(true).unwrap();
        let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
        let collector = stream::collect_for_test(&runtime, &c, relay, Some((id, prelude)), || {
            clock.load(Ordering::Acquire)
        });
        let watch = async {
            upload_arrives(&mut guest, 1).await;
            clock.store(last_start, Ordering::Release);
            // Longer than the pause between two checks.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(terminal_of(&runtime), None, "{max_s}");
            clock.store(last_start + 1, Ordering::Release);
            while !fake.stopped.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            drop(guest);
        };
        let _ = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(collector, watch)
        })
        .await
        .unwrap();
        assert_never_started(
            &runtime,
            "the upload took 2 minutes; too little time was left to run it on this server, so it never started; on a slow connection a smaller upload helps",
        );
        let stored = first_record(&runtime);
        assert_eq!(stored["outcome"]["reason"], "transfer_interrupted");
    }
}

/// The runner lets a command go without waiting for the host. Once it has the
/// whole upload, only its own word tells whether the command started.
#[tokio::test]
async fn a_start_reported_late_counts_and_the_job_ends_with_its_billing_window() {
    let (runtime, fake, storage) = fixture();
    let (c, id, prelude) = spooled_upload(&runtime, &storage, LONG_RUN_S, 6).await;
    let last_finish = LONG_GIVE_UP_MS - 60_000;
    let started = last_finish - 2 * 60_000;
    assert!(
        started > last_finish - 360_000,
        "after the last useful start"
    );
    let clock = AtomicU64::new(BILLING_ISSUED_S * 1000 + 60_000);
    let (relay, guest) = UnixStream::pair().unwrap();
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    let collector = stream::collect_for_test(&runtime, &c, relay, Some((id, prelude)), || {
        clock.load(Ordering::Acquire)
    });
    let watch = async {
        upload_arrives(&mut guest, 2).await;
        clock.store(started, Ordering::Release);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        runtime.tick_jobs(started).unwrap();
        assert!(!fake.stopped.load(Ordering::Acquire));
        assert_eq!(terminal_of(&runtime), None);
        for (seq, kind) in [
            (1, motor_protocol::TenantEventKind::Admitted),
            (2, motor_protocol::TenantEventKind::Started),
        ] {
            let mut event: motor_protocol::TenantEvent =
                serde_json::from_value(json!({"event_seq":seq,"event":"admitted","jti":JOB}))
                    .unwrap();
            event.event = kind;
            let mut host = runtime.host.lock().unwrap();
            host.event(JOB, &event, started).unwrap();
        }
        let report = json!({"type":"started","seq":0,"job_id":JOB});
        write_frame(&mut guest, &report).await.unwrap();
        // The report was read once the host reads the end of the connection.
        drop(guest);
    };
    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(collector, watch)
    })
    .await
    .unwrap();
    assert_eq!(first_record(&runtime)["type"], "started");
    let lease_start = || runtime.host.lock().unwrap().snapshot.leases[JOB].started_at_ms;
    assert_eq!(lease_start(), Some(started));
    runtime.tick_jobs(last_finish - 1).unwrap();
    assert!(!fake.stopped.load(Ordering::Acquire));
    runtime.tick_jobs(last_finish).unwrap();
    assert!(fake.stopped.load(Ordering::Acquire));
    let terminal = terminal_of(&runtime).unwrap();
    assert_eq!(terminal["outcome"]["type"], "outcome_unknown");
    assert_eq!(terminal["ran"], "remote");
    assert_eq!(
        terminal["refusal_detail"],
        "server stopped the job: its time limit was shortened to 2 minutes, because it waited or uploaded for 72 minutes before it started"
    );
}

#[test]
fn a_job_whose_start_is_unknown_is_stopped_with_its_window_and_not_called_unstarted() {
    let (runtime, fake, _) = fixture();
    delivered_job(&runtime, LONG_RUN_S);
    let last_finish = LONG_GIVE_UP_MS - 60_000;
    runtime.tick_jobs(last_finish).unwrap();
    assert!(!fake.stopped.load(Ordering::Acquire));
    runtime.tick_jobs(last_finish + 1).unwrap();
    assert!(fake.stopped.load(Ordering::Acquire));
    let terminal = terminal_of(&runtime).unwrap();
    assert_eq!(terminal["outcome"]["type"], "outcome_unknown");
    assert_eq!(terminal["ran"], "remote");
    let host = runtime.host.lock().unwrap();
    let usage = host.snapshot.billing[JOB].usage.as_ref().unwrap();
    assert_eq!(usage.started_at_ms, usage.ended_at_ms, "nothing is billed");
}

#[tokio::test]
async fn a_vm_that_does_not_end_after_its_job_is_stopped_and_its_disk_checked() {
    for restarted in [false, true] {
        let (runtime, fake, _) = fixture();
        delivered_job(&runtime, LONG_RUN_S);
        let told = BILLING_ISSUED_S * 1000 + 120_000;
        runtime
            .host
            .lock()
            .unwrap()
            .job_started(JOB, told - 60_000)
            .unwrap();
        let c = runtime.host.lock().unwrap().snapshot.leases[JOB]
            .claims
            .clone();
        let (relay, guest) = UnixStream::pair().unwrap();
        guest.set_nonblocking(true).unwrap();
        let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
        let result = json!({"type":"terminal","job_id":JOB,"outcome":{"type":"exit","code":0},
            "wall_ms":1,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,
            "workspace_changes":null});
        write_frame(&mut guest, &result).await.unwrap();
        let (collected, ()) = tokio::join!(
            stream::collect_for_test(&runtime, &c, relay, None, || told),
            async {
                let reply = read_frame(&mut guest).await.unwrap();
                assert_eq!(reply["type"], "terminal_stored");
                drop(guest);
            }
        );
        collected.unwrap();
        let mut began = told;
        if restarted {
            runtime.guest_ends.lock().unwrap().clear();
            began = told + 5 * 60_000;
            runtime.tick_jobs(began).unwrap();
        }
        let deadline = began + GUEST_END_MS;
        runtime.tick_jobs(deadline - 1).unwrap();
        assert!(!fake.stopped.load(Ordering::Acquire));
        let logs = crate::test_logs::capture(|| runtime.tick_jobs(deadline).unwrap());
        assert!(fake.stopped.load(Ordering::Acquire));
        assert!(
            logs.iter().any(|line| line.contains("job_vm_did_not_end")),
            "{logs:?}"
        );
        let host = runtime.host.lock().unwrap();
        // The result and the bill stay what the job reported.
        let billing = &host.snapshot.billing[JOB];
        assert_eq!(
            billing.terminal.as_ref().unwrap()["outcome"],
            result["outcome"]
        );
        assert_eq!(
            billing.usage.as_ref().unwrap().outcome,
            motor_lease::UsageOutcome::Exit
        );
        let disk = &host.snapshot.per_job.executions[JOB].disk_id;
        assert!(host.snapshot.per_job.disks[disk].quarantined);
    }
}

#[tokio::test]
async fn a_job_that_used_its_whole_time_limit_may_still_end_its_vm() {
    let (runtime, fake, _) = fixture();
    delivered_job(&runtime, 300);
    let started = BILLING_ISSUED_S * 1000 + 1000;
    let over = started + 300_000;
    {
        let mut host = runtime.host.lock().unwrap();
        host.job_started(JOB, started).unwrap();
        let result = json!({"type":"terminal","job_id":JOB,"outcome":{"type":"signal","signal":9},
            "wall_ms":1,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,
            "workspace_changes":null,"killed":"deadline"});
        host.receive_terminal(JOB, result, over).unwrap();
        host.job_stop_intent(JOB, false).unwrap();
    }
    runtime.tick_jobs(over).unwrap();
    runtime.tick_jobs(over + GUEST_END_MS - 1).unwrap();
    assert!(!fake.stopped.load(Ordering::Acquire));
    runtime.tick_jobs(over + GUEST_END_MS).unwrap();
    assert!(fake.stopped.load(Ordering::Acquire));
}

#[test]
fn jobs_the_broker_disowns_are_stopped_and_forgotten() {
    let (runtime, fake, _) = fixture();
    delivered_job(&runtime, LONG_RUN_S);
    let now = BILLING_ISSUED_S * 1000 + 60_000;
    runtime.host.lock().unwrap().job_started(JOB, now).unwrap();
    let heartbeat = crate::billing::Request {
        path: "/v1/hosts/test/heartbeat".into(),
        body: vec![],
        created_ms: now,
        job: None,
    };
    let reply = json!({"ignored":[JOB, JOB2]});
    {
        let mut host = runtime.host.lock().unwrap();
        host.finish_request_at(&heartbeat, 200, &reply, now)
            .unwrap();
        assert!(host.snapshot.pending_cancels.contains_key(JOB));
    }
    runtime.tick_jobs(now + 1000).unwrap();
    assert!(fake.stopped.load(Ordering::Acquire));
    {
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended);
        assert!(host.snapshot.pending_cancels.is_empty());
    }
    let stops = || {
        let calls = fake.calls.lock().unwrap();
        calls.iter().filter(|c| c.starts_with("stop:")).count()
    };
    assert_eq!(stops(), 1);
    // Entries for a job that has ended, or that nobody knows, only go away.
    {
        let mut host = runtime.host.lock().unwrap();
        let mut next = host.snapshot.clone();
        for job in [JOB, JOB2] {
            next.pending_cancels.insert(job.into(), job.into());
        }
        host.save(next).unwrap();
    }
    runtime.tick_jobs(now + 2000).unwrap();
    assert!(runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .pending_cancels
        .is_empty());
    assert_eq!(stops(), 1);
}

#[tokio::test]
async fn memory_wait_with_a_full_spool_ends_at_prestart_deadline() {
    let (runtime, fake, storage) = fixture();
    claim(&runtime, &claims(JOB2));
    runtime
        .host
        .lock()
        .unwrap()
        .begin_job_boot(JOB2)
        .unwrap()
        .unwrap();
    let mut c = claims(JOB);
    c.iat -= 200;
    let id = claim(&runtime, &c);
    runtime
        .host
        .lock()
        .unwrap()
        .record_host_resources(HostResources {
            at_ms: unix_ms(),
            available_mem_mib: 169,
            job_vm_headroom_mib: u64::MAX,
            vcpu_ceiling: 2,
            permit_budget: 4,
        });
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    let mut request = run(JOB);
    request["queue_wait_limit_s"] = json!(2);
    let chunk = json!({"type":"bundle_chunk","index":0,"offset":0,"data":"YWFh".repeat(175_000)});
    let chunk_len = serde_json::to_vec(&chunk).unwrap().len() as u64 + 4;
    let threshold = SPOOL_LIMIT - FRAME_LIMIT as u64 - 4;
    // Outrun the spool, the test connection's 1 MiB input buffer, and the
    // requests that the host still reads while it writes the final result.
    let chunks = threshold.div_ceil(chunk_len) + 2 + stream::Intake::LIMIT as u64;
    let upload_bytes = chunks * 525_000;
    request["bundles"] = json!([{
        "index": 0, "repository": request["repository_root"],
        "length": upload_bytes, "sha256": "0".repeat(64),
    }]);
    write_frame(&mut client, &request).await.unwrap();
    assert_eq!(
        next_type(&mut client, "accepted").await["queue_position"],
        1
    );
    assert_eq!(
        next_type(&mut client, "heartbeat").await["queue_wait_ms"],
        0
    );
    let (mut client, mut upload) = tokio::io::split(client);
    let uploading = tokio::spawn(async move {
        let mut chunk = chunk;
        for n in 0..chunks {
            chunk["offset"] = json!(n * 525_000);
            write_frame(&mut upload, &chunk).await?;
        }
        Ok::<_, anyhow::Error>(())
    });
    tokio::time::timeout(Duration::from_secs(60), async {
        while !std::fs::metadata(storage.spool(JOB)).is_ok_and(|m| m.len() > threshold) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the accepted upload fills the spool behind the checkout owner");
    assert!(
        !uploading.is_finished(),
        "part of the upload must be blocked"
    );
    assert!(!runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].boot_started);
    assert!(fake.calls.lock().unwrap().is_empty());
    assert!(runtime.job_launches.lock().unwrap()[JOB]
        .boot_ready_at_ms
        .lock()
        .unwrap()
        .is_none());
    let disk_released_at = unix_ms();
    runtime.stop_job(JOB2, false, false).unwrap();
    let ready_at = loop {
        let ready = *runtime.job_launches.lock().unwrap()[JOB]
            .boot_ready_at_ms
            .lock()
            .unwrap();
        if let Some(at) = ready {
            break at;
        }
        tokio::task::yield_now().await;
    };
    assert!(ready_at >= disk_released_at);
    assert!(ready_at <= unix_ms());
    let deadline = ready_at + 2_000 + crate::billing::BACKSTOP_CANCEL_GRACE_MS;

    runtime.tick_jobs(deadline - 1).unwrap();
    assert!(!runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
    assert!(!uploading.is_finished(), "the upload is still incomplete");
    runtime.tick_jobs(deadline).unwrap();
    {
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended);
        let frames = host.host_settled_frames(JOB, 0).unwrap();
        let terminal = frames
            .iter()
            .find(|frame| frame["type"] == "terminal")
            .unwrap();
        assert_eq!(terminal["ran"], "none");
        assert_eq!(terminal["outcome"]["type"], "refused_before_start");
        assert_eq!(terminal["outcome"]["reason"], "queue_wait_exceeded");
        assert!(terminal["refusal_detail"]
            .as_str()
            .unwrap()
            .contains("queue-wait budget expired"));
        let usage = &host.snapshot.zero_usage[JOB];
        assert_eq!(usage.started_at_ms, usage.ended_at_ms);
    }
    assert!(!storage.held.lock().unwrap().contains(JOB));
    assert!(!storage.spool(JOB).exists());
    assert!(!fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call.starts_with("start:")));
    let terminal = loop {
        let frame = raw(&mut client).await.unwrap();
        if frame.value["type"] != "heartbeat" {
            break frame;
        }
    };
    assert_eq!(terminal.value["type"], "terminal");
    assert_eq!(terminal.value["ran"], "none");
    assert_eq!(
        terminal.value["outcome"],
        json!({
            "type":"refused_before_start", "reason":"queue_wait_exceeded"
        })
    );
    let stored = runtime
        .job_stream(JOB)
        .unwrap()
        .with_store(|store| Ok(store.cursor_frame(0, 0)?.unwrap().1))
        .unwrap();
    assert_eq!(terminal.bytes, stored);
    task.await.unwrap().unwrap();
    uploading.await.unwrap().unwrap_err();
}

#[test]
fn boot_failure_before_delivery_still_reports_internal_failure() {
    let (runtime, _, _) = fixture();
    claim(&runtime, &claims(JOB));
    runtime
        .host
        .lock()
        .unwrap()
        .begin_job_boot(JOB)
        .unwrap()
        .unwrap();
    runtime.stop_job(JOB, true, true).unwrap();
    let host = runtime.host.lock().unwrap();
    let frames = host.host_settled_frames(JOB, 0).unwrap();
    let terminal = frames
        .iter()
        .find(|frame| frame["type"] == "terminal")
        .unwrap();
    assert_eq!(terminal["ran"], "none");
    assert_eq!(
        terminal["outcome"],
        json!({"type":"refused_before_start", "reason":"internal_failure"})
    );
    let usage = &host.snapshot.zero_usage[JOB];
    assert_eq!(usage.started_at_ms, usage.ended_at_ms);
}

#[tokio::test]
async fn ended_lease_during_preparation_replays_its_stored_terminal() {
    let (runtime, _, storage) = fixture();
    storage.pause_prepare.store(true, Ordering::Release);
    let c = claims(JOB);
    let id = claim(&runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    queued(&mut client, JOB).await;
    storage.prepare_entered.notified().await;
    next_type(&mut client, "heartbeat").await;
    runtime.stop_job(JOB, true, false).unwrap();
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(host.snapshot.leases[JOB].state, LeaseState::Ended);
        assert!(!host.snapshot.per_job.executions[JOB].ended);
    }
    *storage.prepare_gate.0.lock().unwrap() = true;
    storage.prepare_gate.1.notify_all();
    let terminal = next_type(&mut client, "terminal").await;
    assert_eq!(terminal["ran"], "none");
    assert_eq!(terminal["outcome"]["type"], "refused_before_start");
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn prestart_deadline_uses_validated_run_queue_budget() {
    let (runtime, fake, _) = fixture();
    let mut c = claims(JOB);
    // Otherwise the end of the billing window comes before this limit.
    c.exp += 60 * 60;
    let id = claim(&runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    let mut request = run(JOB);
    request["queue_wait_limit_s"] = json!(2);
    write_frame(&mut client, &request).await.unwrap();
    next_type(&mut client, "accepted").await;
    next_type(&mut client, "output").await;
    let boot = runtime.host.lock().unwrap().snapshot.per_job.executions[JOB]
        .boot_started_at_ms
        .unwrap();
    // The queue-wait limit alone doesn't end a preparation.
    let limit = boot + 2_000 + crate::billing::BACKSTOP_CANCEL_GRACE_MS;
    runtime.tick_jobs(limit).unwrap();
    let deadline = limit + PREPARATION_ALLOWANCE_MS;
    runtime.tick_jobs(deadline - 1).unwrap();
    assert!(!fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
    let logs = crate::test_logs::capture(|| runtime.tick_jobs(deadline).unwrap());
    assert!(
        logs.iter().any(|line| line.contains("job_deadline_stop")
            && line.contains("limit_source=\"run_queue_wait_limit\"")),
        "{logs:?}"
    );
    assert!(fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
    loop {
        let frame = read_frame(&mut client).await.unwrap();
        if frame["type"] == "terminal" {
            assert_eq!(frame["outcome"]["type"], "outcome_unknown");
            break;
        }
        assert!(matches!(
            frame["type"].as_str(),
            Some("output" | "heartbeat")
        ));
    }
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_queue_wait_limit_above_a_day_is_refused_before_anything_starts() {
    for (limit_s, refused) in [(MAX_QUEUE_WAIT_S, false), (MAX_QUEUE_WAIT_S + 1, true)] {
        let (runtime, fake, _) = fixture();
        let c = claims(JOB);
        // Until this job ends, the one under test waits for the checkout.
        claim(&runtime, &claims(JOB2));
        let id = claim(&runtime, &c);
        let (mut client, task) = start(runtime.clone(), c, id).await;
        next_type(&mut client, "lease_ok").await;
        write_frame(&mut client, &hello()).await.unwrap();
        next_type(&mut client, "hello").await;
        let mut request = run(JOB);
        request["queue_wait_limit_s"] = json!(limit_s);
        write_frame(&mut client, &request).await.unwrap();
        if !refused {
            next_type(&mut client, "accepted").await;
            continue;
        }
        let terminal = next_type(&mut client, "terminal").await;
        assert_eq!(
            terminal["outcome"],
            json!({"type":"refused_before_start","reason":"request_rejected"})
        );
        assert_eq!(terminal["ran"], "none");
        assert_eq!(
            terminal["refusal_detail"],
            "the queue-wait limit (queue_wait_limit_s) is longer than 24 hours"
        );
        task.await.unwrap().unwrap();
        assert!(!fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("start")));
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended);
        let usage = &host.snapshot.zero_usage[JOB];
        assert_eq!(usage.started_at_ms, usage.ended_at_ms);
    }
}

#[tokio::test]
async fn an_upload_that_moves_does_not_spend_the_time_to_prepare() {
    let (runtime, fake, storage) = fixture();
    let boot = unix_ms();
    let moved = boot + 30 * 60 * 1000;
    let mut c = claims(JOB);
    // The host also refuses a Run that is past the billing window.
    c.exp += 2 * 60 * 60;
    let id = claim(&runtime, &c);
    let execution = {
        let mut host = runtime.host.lock().unwrap();
        let execution = host.begin_job_boot_at(JOB, boot).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        execution
    };
    let launch = Arc::new(Launch::default());
    launch.started.store(true, Ordering::Release);
    *launch.boot_ready_at_ms.lock().unwrap() = Some(boot);
    *launch.prestart_limit_ms.lock().unwrap() = Some(2_000);
    runtime
        .job_launches
        .lock()
        .unwrap()
        .insert(JOB.into(), launch.clone());

    // Half of the upload has reached the server after half an hour.
    let mut request = run(JOB);
    request["bundles"] = json!([{
        "index": 0, "repository": request["repository_root"],
        "length": 6, "sha256": "0".repeat(64),
    }]);
    let assignment = storage.acquire(&execution).unwrap();
    let mut spool = Spool::create(&assignment.spool).unwrap();
    for value in [
        request,
        json!({"type":"bundle_chunk","index":0,"offset":0,"data":"YWJj"}),
    ] {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &value).await.unwrap();
        spool
            .append(&Raw {
                bytes,
                value,
                chunk: None,
            })
            .await
            .unwrap();
    }
    let prelude = Replay {
        spool,
        reader: Reader::default(),
        have_replies: 0,
        withdraw_replies: 0,
        hello_len: 0,
    };
    let (relay, guest) = UnixStream::pair().unwrap();
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    let runner = async {
        assert_eq!(read_frame(&mut guest).await.unwrap()["type"], "run");
        let chunk = read_frame(&mut guest).await.unwrap();
        assert_eq!(chunk["type"], "bundle_chunk");
        drop(guest);
    };
    let collector = stream::collect_for_test(&runtime, &c, relay, Some((id, prelude)), || moved);
    let (_, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(collector, runner)
    })
    .await
    .unwrap();
    assert_eq!(*launch.upload_moved_at_ms.lock().unwrap(), Some(moved));

    let deadline =
        moved + 2_000 + PREPARATION_ALLOWANCE_MS + crate::billing::BACKSTOP_CANCEL_GRACE_MS;
    runtime.tick_jobs(deadline - 1).unwrap();
    assert!(!fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
    runtime.tick_jobs(deadline).unwrap();
    assert!(fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
}

#[test]
fn local_boot_waiting_for_run_does_not_spend_the_runtime_limit() {
    let (runtime, fake, _) = fixture();
    let mut c = claims(JOB);
    c.max_s = 25;
    claim(&runtime, &c);
    let boot = unix_ms();
    {
        let mut host = runtime.host.lock().unwrap();
        host.begin_job_boot_at(JOB, boot).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
    }
    // A reused checkout can finish booting before the caller sends its Run.
    let launch = Arc::new(Launch::default());
    launch.started.store(true, Ordering::Release);
    *launch.boot_ready_at_ms.lock().unwrap() = Some(boot);
    runtime
        .job_launches
        .lock()
        .unwrap()
        .insert(JOB.into(), launch);

    runtime.tick_jobs(boot + 120_000).unwrap();
    assert!(!fake.stopped.load(Ordering::Acquire));
    assert!(!runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
}

#[test]
fn hello_without_start_is_stopped_at_prestart_bound_and_releases_resources() {
    for delivered in [false, true] {
        let (runtime, fake, storage) = fixture();
        let c = claims(JOB);
        let id = claim(&runtime, &c);
        let boot = unix_ms();
        {
            let mut host = runtime.host.lock().unwrap();
            host.begin_job_boot_at(JOB, boot).unwrap().unwrap();
            host.job_runner_hello(JOB).unwrap();
            if delivered {
                host.delivered(id).unwrap();
            }
        }
        std::fs::write(storage.spool(JOB), b"unfinished upload").unwrap();
        let deadline = boot + c.max_s * 1000 + crate::billing::BACKSTOP_CANCEL_GRACE_MS;
        runtime.tick_jobs(deadline - 1).unwrap();
        assert!(!fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
        runtime.tick_jobs(deadline).unwrap();
        assert!(fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended);
        assert!(host
            .snapshot
            .per_job
            .disks
            .values()
            .all(|d| d.attached_job.is_none()));
        let billing = &host.snapshot.billing[JOB];
        assert!(!billing.started_live);
        let usage = billing.usage.as_ref().unwrap();
        assert_eq!(usage.started_at_ms, usage.ended_at_ms);
        let frames = host.host_settled_frames(JOB, 0).unwrap();
        let terminal = frames.iter().find(|f| f["type"] == "terminal").unwrap();
        assert_eq!(
            terminal["outcome"]["type"],
            if delivered {
                "outcome_unknown"
            } else {
                "refused_before_start"
            }
        );
        drop(host);
        assert!(!storage.spool(JOB).exists());
        assert!(!storage.held.lock().unwrap().contains(JOB));
        assert_eq!(storage.releases.lock().unwrap()[JOB], 1);
    }
}

#[test]
fn started_deadline_uses_observed_start_not_boot_or_queue_budget() {
    let (runtime, fake, _) = fixture();
    let c = claims(JOB);
    let id = claim(&runtime, &c);
    let boot = unix_ms();
    let started = boot + 20_000;
    {
        let mut host = runtime.host.lock().unwrap();
        host.begin_job_boot_at(JOB, boot).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
        host.job_started(JOB, started).unwrap();
    }
    let deadline = started + c.max_s * 1000 + crate::billing::BACKSTOP_CANCEL_GRACE_MS;
    runtime.tick_jobs(deadline - 1).unwrap();
    assert!(!fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
    runtime.tick_jobs(deadline).unwrap();
    assert!(fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
}

#[test]
fn restarted_prestart_without_boot_timestamp_falls_back_to_claim_issue_time() {
    let (runtime, fake, _) = fixture();
    let c = claims(JOB);
    claim(&runtime, &c);
    {
        let mut host = runtime.host.lock().unwrap();
        host.begin_job_boot(JOB).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        host.snapshot
            .per_job
            .executions
            .get_mut(JOB)
            .unwrap()
            .boot_started_at_ms = None;
    }
    let deadline = (c.iat + c.max_s) * 1000 + crate::billing::BACKSTOP_CANCEL_GRACE_MS;
    runtime.tick_jobs(deadline - 1).unwrap();
    assert!(!fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
    let logs = crate::test_logs::capture(|| runtime.tick_jobs(deadline).unwrap());
    assert!(
        logs.iter().any(|line| line.contains("job_deadline_stop")
            && line.contains("limit_source=\"restart_claim_runtime_limit\"")),
        "{logs:?}"
    );
    assert!(fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
}

#[tokio::test]
async fn the_end_of_an_ignored_job_can_be_fetched_and_a_revoked_one_refuses_everything() {
    for revoked in [false, true] {
        let (runtime, _, _) = fixture();
        let c = claims(JOB);
        let id = claim(&runtime, &c);
        let now = unix_ms();
        let reply = if revoked {
            let until_ms = (now + 600_000).to_string();
            json!({"ignored":[],"revoked":[{"job_id":JOB,"until_ms":until_ms}]})
        } else {
            json!({"ignored":[JOB]})
        };
        {
            let mut host = runtime.host.lock().unwrap();
            host.begin_job_boot(JOB).unwrap().unwrap();
            host.job_runner_hello(JOB).unwrap();
            host.delivered(id).unwrap();
            host.job_started(JOB, now).unwrap();
            let heartbeat = crate::billing::Request {
                path: "/v1/hosts/test/heartbeat".into(),
                body: vec![],
                created_ms: now,
                job: None,
            };
            host.finish_request_at(&heartbeat, 200, &reply, now)
                .unwrap();
            host.close(id).unwrap();
        }
        runtime.tick_jobs(now + 1000).unwrap();
        assert!(runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
        let mut attach = c.clone();
        attach.purpose = Purpose::Attach;
        let claimed = runtime.host.lock().unwrap().claim(attach.clone(), now);
        if revoked {
            assert!(claimed.is_err());
            assert!(runtime.host.lock().unwrap().claim(c, now).is_err());
            continue;
        }
        let (mut client, task) = start(runtime.clone(), attach, claimed.unwrap().0).await;
        next_type(&mut client, "lease_ok").await;
        write_frame(&mut client, &hello()).await.unwrap();
        next_type(&mut client, "hello").await;
        let from_start = json!({"type":"attach","job_id":JOB,"from_seq":0});
        write_frame(&mut client, &from_start).await.unwrap();
        let mut frames = Vec::new();
        while frames
            .last()
            .is_none_or(|f: &Value| f["type"] != "terminal")
        {
            frames.push(read_frame(&mut client).await.unwrap());
        }
        assert_eq!(frames.last().unwrap()["outcome"]["type"], "outcome_unknown");
        task.await.unwrap().unwrap();
    }
}
