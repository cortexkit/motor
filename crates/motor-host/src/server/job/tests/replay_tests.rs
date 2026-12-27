use super::*;

mod payload_record_tests;

#[tokio::test]
async fn incomplete_spooled_upload_disconnects_and_sixty_second_reattaches_do_not_replay_run() {
    let (runtime, fake, storage) = fixture();
    hold_boot(&fake, "runner");
    let mut guest = peer(&fake);
    let c = claims(JOB);
    let id = claim(&runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    let mut request = run(JOB);
    request["bundles"].as_array_mut().unwrap().truncate(1);
    request["bundles"][0]["length"] = json!(20_000_000);
    write_frame(&mut client, &request).await.unwrap();
    next_type(&mut client, "accepted").await;
    assert!(!runtime.host.lock().unwrap().snapshot.leases[JOB].delivered);
    for index in 0..27 {
        write_frame(&mut client, &json!({"type":"bundle_chunk","index":0,"offset":index * 525_000,"data":"YWFh".repeat(175_000)})).await.unwrap();
    }
    // Spooling 18 MB through a debug build is slow on a small CI machine.
    tokio::time::timeout(Duration::from_secs(60), async {
        while std::fs::metadata(storage.spool(JOB)).unwrap().len() < 18_000_000 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    *fake.gate.0.lock().unwrap() = true;
    fake.gate.1.notify_all();
    handshake(&mut guest).await;
    assert_eq!(guest_frame(&mut guest).await["type"], "run");
    write_frame(&mut guest, &json!({"type":"accepted","job_id":JOB}))
        .await
        .unwrap();
    for index in 0..27 {
        let frame = guest_frame(&mut guest).await;
        assert_eq!(frame["type"], "bundle_chunk");
        assert_eq!(frame["offset"], index * 525_000);
    }
    assert!(!storage.spool(JOB).exists());
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    drop(client);
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().close(id).unwrap();
    // The unfinished upload is half-closed, not replayed on an attachment.
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Ok(frame) = read_frame(&mut guest).await {
            assert_eq!(frame["type"], "heartbeat");
        }
    })
    .await
    .unwrap();
    for _ in 0..3 {
        let (mut client, task, id) = observer(&runtime).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::time::resume();
        // The host can replay the interruption before the guest reports it.
        let terminal = next_type(&mut client, "terminal").await;
        assert_eq!(
            terminal["outcome"],
            json!({"type":"refused_before_start","reason":"transfer_interrupted"})
        );
        assert_eq!(terminal["ran"], "none");
        drop(client);
        task.await.unwrap().unwrap();
        runtime.host.lock().unwrap().close(id).unwrap();
    }
    let mut terminal: Value = serde_json::from_slice(&records()[5][4..]).unwrap();
    terminal["outcome"] = json!({"type":"refused_before_start","reason":"transfer_interrupted"});
    terminal["ran"] = json!("none");
    terminal["wall_ms"] = json!(0);
    terminal["last_seq"] = Value::Null;
    // Consume the boot gate's notification before reusing it for VM stop.
    fake.entered.notified().await;
    *fake.hang.lock().unwrap() = "stop";
    *fake.gate.0.lock().unwrap() = false;
    struct ReleaseStop(Arc<Fake>);
    impl Drop for ReleaseStop {
        fn drop(&mut self) {
            *self.0.gate.0.lock().unwrap() = true;
            self.0.gate.1.notify_all();
        }
    }
    let release_stop = ReleaseStop(fake.clone());
    write_frame(&mut guest, &terminal).await.unwrap();
    // The incomplete upload half-closed the guest's input, so the host cannot
    // send its terminal_stored acknowledgement. Hold the resulting VM stop
    // after replay commits, before teardown marks the execution ended, and
    // attach in that exact interval.
    tokio::time::timeout(Duration::from_secs(5), fake.entered.notified())
        .await
        .expect("terminal did not reach VM stop");
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(host.snapshot.leases[JOB].state, LeaseState::Ended);
        assert!(!host.snapshot.per_job.executions[JOB].ended);
    }
    assert!(runtime
        .job_stream(JOB)
        .unwrap()
        .with_store(|s| Ok(s.ended()))
        .unwrap());
    let (mut client, task, _) = observer(&runtime).await;
    assert_eq!(
        next_type(&mut client, "terminal").await["outcome"]["type"],
        "refused_before_start"
    );
    drop(client);
    task.await.unwrap().unwrap();
    drop(release_stop);
    runtime.stop_job(JOB, false, true).unwrap();
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("start:"))
            .count(),
        1
    );
}

#[tokio::test]
async fn unready_or_ended_leases_allow_replay_only_attach_but_not_run_reconnect() {
    for (runner_hello, delivered, ended) in [
        (false, false, false),
        (true, false, false),
        (true, true, true),
    ] {
        for purpose in [Purpose::Attach, Purpose::Run] {
            let (runtime, fake, _) = fixture();
            let c = claims(JOB);
            let id = claim(&runtime, &c);
            {
                let mut host = runtime.host.lock().unwrap();
                host.begin_job_boot(JOB).unwrap().unwrap();
                if runner_hello {
                    host.job_runner_hello(JOB).unwrap();
                }
                if delivered {
                    host.delivered(id).unwrap();
                }
                if ended {
                    host.job_boot_failed(JOB, unix_ms()).unwrap();
                    assert_eq!(host.snapshot.leases[JOB].state, LeaseState::Ended);
                }
                assert!(!host.snapshot.per_job.executions[JOB].ended);
                assert_eq!(
                    host.snapshot.per_job.executions[JOB].replay_completion,
                    None
                );
                host.close(id).unwrap();
            }
            let mut c = claims(JOB);
            c.purpose = purpose;
            let id = claim(&runtime, &c);
            let (mut client, task) = start(runtime.clone(), c, id).await;
            next_type(&mut client, "lease_ok").await;
            if purpose == Purpose::Attach {
                write_frame(&mut client, &hello()).await.unwrap();
                next_type(&mut client, "hello").await;
                write_frame(
                    &mut client,
                    &json!({"type":"attach","job_id":JOB,"from_seq":0}),
                )
                .await
                .unwrap();
                if ended {
                    assert_eq!(
                        next_type(&mut client, "output").await["truncated_before_seq"],
                        1
                    );
                    let terminal = next_type(&mut client, "terminal").await;
                    assert_eq!(terminal["outcome"]["type"], "outcome_unknown");
                    next_type(&mut client, "hosted_terminal").await;
                }
                drop(client);
                task.await.unwrap().unwrap();
            } else {
                assert_eq!(
                    next_type(&mut client, "lease_refused").await,
                    json!({"type":"lease_refused","reason":"auth"}),
                    "runner_hello={runner_hello}, delivered={delivered}, ended={ended}"
                );
                task.await.unwrap().unwrap();
            }
            runtime.host.lock().unwrap().close(id).unwrap();
            assert!(fake.calls.lock().unwrap().is_empty());
            runtime.stop_job(JOB, true, false).unwrap();
        }
    }
}

#[tokio::test]
async fn early_attach_cancel_fences_run_delivery() {
    let (runtime, fake, _) = fixture();
    let mut c = claims(JOB);
    let run_id = claim(&runtime, &c);
    runtime
        .host
        .lock()
        .unwrap()
        .begin_job_boot(JOB)
        .unwrap()
        .unwrap();
    c.purpose = Purpose::Attach;
    let attach_id = claim(&runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, attach_id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    write_frame(&mut client, &json!({"type":"cancel","job_id":JOB}))
        .await
        .unwrap();
    assert_eq!(
        next_type(&mut client, "cancel_reply").await["state"],
        "cancelled"
    );
    let terminal = next_type(&mut client, "terminal").await;
    assert_eq!(terminal["outcome"], json!({"type":"cancelled"}));
    assert_eq!(terminal["ran"], "none");
    task.await.unwrap().unwrap();
    assert!(runtime.host.lock().unwrap().delivered(run_id).is_err());
    assert!(fake.inputs.lock().unwrap().is_empty());
}

fn bytes(text: &[u8]) -> Vec<u8> {
    [(text.len() as u32).to_be_bytes().as_slice(), text].concat()
}
fn records() -> Vec<Vec<u8>> {
    vec![
        bytes(format!(r#"{{ "type":"started", "seq":0,"job_id":"{JOB}" }}"#).as_bytes()),
        bytes(br#"{ "type":"output", "seq":1, "stream":"stdout", "bytes":"aGVsbG8=" }"#),
        bytes(br#"{ "type":"return_result", "seq":2, "files":[], "extension":"raw" }"#),
        bytes(br#"{ "type":"return_chunk", "seq":3, "bytes":"YWJj", "extension":"raw" }"#),
        bytes(br#"{ "type":"return_manifest", "seq":4, "files":[] }"#),
        bytes(format!(r#"{{ "type":"terminal","job_id":"{JOB}","outcome":{{"type":"exit","code":0}},"wall_ms":100,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null,"last_seq":4 }}"#).as_bytes()),
    ]
}
async fn next_record(client: &mut tokio::io::DuplexStream) -> Raw {
    loop {
        let frame = raw(client).await.unwrap();
        if frame.value["type"] != "heartbeat" {
            return frame;
        }
    }
}
/// The next frame the host sends the guest, skipping the host's keep-alive
/// heartbeats as the guest runner does.
async fn guest_frame(guest: &mut tokio::net::UnixStream) -> Value {
    loop {
        let frame = read_frame(guest).await.unwrap();
        if frame["type"] != "heartbeat" {
            return frame;
        }
    }
}
fn peer(fake: &Fake) -> tokio::net::UnixStream {
    let (host, guest) = UnixStream::pair().unwrap();
    fake.scripted.lock().unwrap().push_back(host);
    guest.set_nonblocking(true).unwrap();
    tokio::net::UnixStream::from_std(guest).unwrap()
}
async fn handshake(guest: &mut tokio::net::UnixStream) {
    assert_eq!(read_frame(guest).await.unwrap()["type"], "verified_lease");
    assert_eq!(read_frame(guest).await.unwrap()["type"], "hello");
    write_frame(guest, &hello()).await.unwrap();
}
async fn launched(
    runtime: &Arc<Runtime>,
    fake: &Fake,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<Result<()>>,
    tokio::net::UnixStream,
) {
    launched_with_returns(runtime, fake, true).await
}
async fn launched_with_returns(
    runtime: &Arc<Runtime>,
    fake: &Fake,
    returns: bool,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<Result<()>>,
    tokio::net::UnixStream,
) {
    // The guest's hello comes from this test, not a timed boot. On a busy
    // machine it can arrive after the fixture's 1 s boot deadline, which would
    // stop the job and close the guest channel under the test.
    if let crate::config::HostSettings::PerJob(settings) =
        &mut runtime.host.lock().unwrap().settings
    {
        settings.boot_deadline_ms = 60_000;
    }
    let mut guest = peer(fake);
    let c = claims(JOB);
    let id = claim(runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    let mut request = run(JOB);
    request["bundles"] = json!([]);
    if returns {
        request["return_paths"] = json!(["/out"]);
        request["return_chunked"] = json!(true);
    }
    write_frame(&mut client, &request).await.unwrap();
    next_type(&mut client, "accepted").await;
    handshake(&mut guest).await;
    assert_eq!(guest_frame(&mut guest).await["type"], "run");
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].replay_reservation_bytes,
        Some(crate::state::jobs::storage::REPLAY_RESERVATION_BYTES)
    );
    write_frame(&mut guest, &json!({"type":"accepted","job_id":JOB}))
        .await
        .unwrap();
    (client, task, guest)
}

async fn observer(
    runtime: &Arc<Runtime>,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<Result<()>>,
    u64,
) {
    let mut c = claims(JOB);
    c.purpose = Purpose::Attach;
    let id = claim(runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    write_frame(
        &mut client,
        &json!({"type":"attach","job_id":JOB,"from_seq":0}),
    )
    .await
    .unwrap();
    (client, task, id)
}

async fn runner_heartbeat(client: &mut tokio::io::DuplexStream, wait: u64) -> Raw {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let frame = raw(client).await.unwrap();
            assert_eq!(frame.value["type"], "heartbeat");
            if frame.value["queue_wait_ms"] == wait {
                return frame;
            }
        }
    })
    .await
    .expect("runner queue heartbeat did not reach the caller before any sequenced record")
}

#[tokio::test]
async fn runner_queue_heartbeat_reaches_caller_before_records_without_entering_replay() {
    let (runtime, fake, _) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    let beat = bytes(br#"{ "type":"heartbeat", "queue_wait_ms":12345, "extension":"raw" }"#);
    guest.write_all(&beat).await.unwrap();
    assert_eq!(runner_heartbeat(&mut client, 12345).await.bytes, beat);
    let beat = bytes(
        br#"{ "type":"heartbeat", "queue_wait_ms":12346, "setup":{"step":"copying files","elapsed_ms":7} }"#,
    );
    guest.write_all(&beat).await.unwrap();
    assert_eq!(runner_heartbeat(&mut client, 12346).await.bytes, beat);
    let stream = runtime.job_stream(JOB).unwrap();
    assert_eq!(stream.with_store(|s| Ok(s.len())).unwrap(), 0);
    assert_eq!(stream.with_store(|s| Ok(s.last_seq())).unwrap(), None);

    for frame in records() {
        guest.write_all(&frame).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        for frame in records() {
            assert_eq!(next_record(&mut client).await.bytes, frame);
        }
    })
    .await
    .expect("sequenced replay records did not follow the live heartbeat");
    ack(&runtime, &mut guest).await;
    assert_eq!(stream.with_store(|s| Ok(s.len())).unwrap(), records().len());
    task.await.unwrap().unwrap();
    power_off(&runtime, &fake);
    assert_eq!(replayed(&runtime).await, records());
}

#[tokio::test]
async fn reattach_waits_for_a_new_runner_heartbeat_instead_of_replaying_the_old_one() {
    let (runtime, fake, _) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    write_frame(
        &mut guest,
        &json!({"type":"heartbeat","queue_wait_ms":12345}),
    )
    .await
    .unwrap();
    runner_heartbeat(&mut client, 12345).await;
    drop(client);
    task.await.unwrap().unwrap();
    let (mut client, task, id) = observer(&runtime).await;
    let beat = tokio::time::timeout(
        super::super::stream::CLIENT_HEARTBEAT + Duration::from_secs(3),
        read_frame(&mut client),
    )
    .await
    .expect("quiet attachment did not receive a keepalive")
    .unwrap();
    assert_eq!(
        beat,
        json!({"type":"heartbeat","queue_wait_ms":0,
        "queue_status":{"state":"queued","waiting_on":"workspace setup"}})
    );
    write_frame(
        &mut guest,
        &json!({"type":"heartbeat","queue_wait_ms":54321}),
    )
    .await
    .unwrap();
    runner_heartbeat(&mut client, 54321).await;
    drop(client);
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().close(id).unwrap();
    runtime.stop_job(JOB, true, false).unwrap();
}

#[tokio::test]
async fn quiet_prestart_attachment_repeats_only_its_live_runner_queue_sample() {
    let (runtime, fake, _) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    let beat = bytes(br#"{ "type":"heartbeat", "queue_wait_ms":12345 }"#);
    guest.write_all(&beat).await.unwrap();
    runner_heartbeat(&mut client, 12345).await;
    let repeated = tokio::time::timeout(
        super::super::stream::CLIENT_HEARTBEAT + Duration::from_secs(3),
        raw(&mut client),
    )
    .await
    .expect("quiet preparation did not receive a keepalive")
    .unwrap();
    assert_eq!(repeated.bytes, beat);
    drop(client);
    task.await.unwrap().unwrap();
    runtime.stop_job(JOB, true, false).unwrap();
}

#[tokio::test]
async fn quiet_keepalive_does_not_repeat_a_queue_change_notification() {
    let (runtime, fake, _) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    let status = json!({"state":"queued","waiting_on":"workspace owner",
        "blocker":{"job_id":JOB2}});
    write_frame(
        &mut guest,
        &json!({"type":"heartbeat","queue_wait_ms":0,"queue_status":status}),
    )
    .await
    .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let frame = next_type(&mut client, "heartbeat").await;
            if frame["queue_status"]["blocker"]["job_id"] == JOB2 {
                break frame;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(first["queue_status"], status);
    let repeated = tokio::time::timeout(
        super::super::stream::CLIENT_HEARTBEAT + Duration::from_secs(3),
        read_frame(&mut client),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(repeated, json!({"type":"heartbeat","queue_wait_ms":0}));
    drop(client);
    task.await.unwrap().unwrap();
    runtime.stop_job(JOB, true, false).unwrap();
}

#[tokio::test]
async fn busy_disk_observer_keepalive_pauses_instead_of_clearing_the_queue_budget() {
    let (runtime, _, _) = fixture();
    claim(&runtime, &claims(JOB));
    {
        let mut host = runtime.host.lock().unwrap();
        let disk = host.snapshot.per_job.executions[JOB].disk_id.clone();
        host.snapshot
            .per_job
            .disks
            .get_mut(&disk)
            .unwrap()
            .attached_job = Some("holder".into());
    }
    let (mut client, task, id) = observer(&runtime).await;
    let beat = tokio::time::timeout(
        super::super::stream::CLIENT_HEARTBEAT + Duration::from_secs(3),
        read_frame(&mut client),
    )
    .await
    .expect("busy-disk observer did not receive a keepalive")
    .unwrap();
    assert_eq!(
        beat,
        json!({"type":"heartbeat","queue_wait_ms":0,
        "queue_status":{"state":"queued","waiting_on":"checkout disk"}})
    );
    assert!(!runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].boot_started);
    write_frame(&mut client, &json!({"type":"job_status","job_id":JOB}))
        .await
        .unwrap();
    let status = next_type(&mut client, "job_status_reply").await;
    assert_eq!(status["state"], "queued");
    assert_eq!(status["waiting_on"], "checkout disk");
    assert_eq!(status["queue_wait_ms"], 0);
    drop(client);
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().close(id).unwrap();
    runtime.stop_job(JOB, true, false).unwrap();
}
async fn ack(runtime: &Arc<Runtime>, guest: &mut tokio::net::UnixStream) {
    ack_at(runtime, guest, 4).await;
}
async fn ack_at(runtime: &Arc<Runtime>, guest: &mut tokio::net::UnixStream, highest_seq: u64) {
    assert_eq!(
        read_frame(guest).await.unwrap(),
        json!({"type":"terminal_stored","jti":JOB})
    );
    let store = runtime.job_stream(JOB).unwrap();
    assert!(store.with_store(|s| Ok(s.ended())).unwrap());
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].replay_completion,
        Some(crate::state::jobs::storage::ReplayCompletion::Terminal)
    );
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.leases[JOB].highest_seq,
        highest_seq
    );
}
fn power_off(runtime: &Arc<Runtime>, fake: &Fake) {
    // The fake virtual machine monitor may exit only after the test observed
    // terminal_stored, which confirms that the terminal frame is durable.
    fake.gone.lock().unwrap().insert(JOB.into());
    fake.exits
        .lock()
        .unwrap()
        .push(motor_vm_helper::job::ExitReport {
            job_id: JOB.into(),
            oom_kill: 0,
            egress_bytes: Some(0),
        });
    runtime.collect_job_exits(unix_ms()).unwrap();
    runtime
        .host
        .lock()
        .unwrap()
        .billing_tick(unix_ms() + 600_000)
        .unwrap();
}
fn reopen(runtime: &Arc<Runtime>, fake: Arc<Fake>, storage: Arc<Storage>) -> Arc<Runtime> {
    let (journal, snapshot) = crate::journal::FileJournal::open(storage.root.path()).unwrap();
    let host = Host::new(
        runtime.host.lock().unwrap().settings.clone(),
        snapshot,
        Box::new(journal),
    );
    Runtime::with_job_resources("host".into(), host, fake, storage)
}
async fn replayed(runtime: &Arc<Runtime>) -> Vec<Vec<u8>> {
    replayed_at(runtime, unix_ms()).await
}
async fn replayed_at(runtime: &Arc<Runtime>, now_ms: u64) -> Vec<Vec<u8>> {
    let mut c = claims(JOB);
    c.purpose = Purpose::Attach;
    c.exp = now_ms / 1000 + 300;
    let id = runtime
        .host
        .lock()
        .unwrap()
        .claim(c.clone(), now_ms)
        .unwrap()
        .0;
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    write_frame(
        &mut client,
        &json!({"type":"attach","job_id":JOB,"from_seq":0}),
    )
    .await
    .unwrap();
    let mut result = Vec::new();
    loop {
        let frame = raw(&mut client).await.unwrap();
        let terminal = frame.value["type"] == "terminal";
        result.push(frame.bytes);
        if terminal {
            break;
        }
    }
    drop(client);
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().close(id).unwrap();
    result
}
fn usage(runtime: &Arc<Runtime>) -> Vec<u8> {
    serde_json::to_vec(
        runtime.host.lock().unwrap().snapshot.billing[JOB]
            .usage
            .as_ref()
            .unwrap(),
    )
    .unwrap()
}

#[test]
fn restart_releases_final_record_hold_when_terminal_already_committed() {
    use crate::state::jobs::storage::{ReplayCompletion, REPLAY_RECORD_BYTES};
    let (runtime, fake, storage) = fixture();
    let c = claims(JOB);
    claim(&runtime, &c);
    runtime
        .host
        .lock()
        .unwrap()
        .job_stopped(JOB, false)
        .unwrap();
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.per_job.executions[JOB]
            .final_replay_reservation_bytes,
        Some(REPLAY_RECORD_BYTES)
    );
    // Reproduce a crash after the file commit but before the host state save.
    let mut store = crate::replay::Store::open(storage.root.path(), JOB).unwrap();
    store.append(records().last().unwrap()).unwrap();
    drop(store);
    let restarted = reopen(&runtime, fake, storage.clone());
    restarted.recover().unwrap();
    let execution = &restarted.host.lock().unwrap().snapshot.per_job.executions[JOB];
    assert_eq!(execution.final_replay_reservation_bytes, None);
    assert_eq!(
        execution.replay_completion,
        Some(ReplayCompletion::Terminal)
    );
    let (_, saved) = crate::journal::FileJournal::open(storage.root.path()).unwrap();
    assert_eq!(
        saved.per_job.executions[JOB].final_replay_reservation_bytes,
        None
    );
}

#[test]
fn replay_quarantine_log_keeps_error_class_not_index_contents() {
    let (runtime, _, storage) = fixture();
    claim(&runtime, &claims(JOB));
    crate::replay::Store::open(storage.root.path(), JOB).unwrap();
    let index = storage
        .root
        .path()
        .join("replay")
        .join(JOB)
        .join("index.json");
    std::fs::write(&index, br#"{"version":"/work/private-source.rs"}"#).unwrap();

    let logs = crate::test_logs::capture(|| {
        assert!(runtime
            .job_stream(JOB)
            .unwrap()
            .with_store(|_| Ok(()))
            .is_err());
    });
    assert!(
        !logs.iter().any(|line| line.contains("private-source.rs")),
        "{logs:?}"
    );
    assert!(logs
        .iter()
        .any(|line| line.contains("message=job_replay_quarantined")
            && line.contains(JOB)
            && line.contains("invalid frame (Data)")));
}

#[test]
fn replay_quarantine_releases_final_hold_and_survives_restart() {
    use crate::state::jobs::storage::{ReplayCompletion, REPLAY_RECORD_BYTES};
    let (runtime, fake, storage) = fixture();
    claim(&runtime, &claims(JOB));
    runtime
        .host
        .lock()
        .unwrap()
        .job_stopped(JOB, false)
        .unwrap();
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.per_job.executions[JOB]
            .final_replay_reservation_bytes,
        Some(REPLAY_RECORD_BYTES)
    );
    let mut store = crate::replay::Store::open(storage.root.path(), JOB).unwrap();
    store.append(&records()[1]).unwrap();
    drop(store);
    let index = storage
        .root
        .path()
        .join("replay")
        .join(JOB)
        .join("index.json");
    std::fs::write(&index, b"damaged index").unwrap();
    let restarted = reopen(&runtime, fake.clone(), storage.clone());
    restarted.recover().unwrap();
    assert_eq!(
        restarted.host.lock().unwrap().snapshot.per_job.executions[JOB]
            .final_replay_reservation_bytes,
        None
    );
    assert_eq!(
        restarted.host.lock().unwrap().snapshot.per_job.executions[JOB].replay_completion,
        Some(ReplayCompletion::Quarantined)
    );
    // Replacing the damaged file cannot resurrect a quarantined writer.
    std::fs::write(
        index,
        br#"{"version":1,"entries":[],"last_seq":null,"terminal":false}"#,
    )
    .unwrap();
    let again = reopen(&restarted, fake, storage);
    assert!(again
        .job_stream(JOB)
        .unwrap()
        .with_store(|_| Ok(()))
        .is_err());
    assert_eq!(
        again.host.lock().unwrap().snapshot.per_job.executions[JOB].final_replay_reservation_bytes,
        None
    );
    // Chunk expiry past retention skips a quarantined replay instead of
    // failing every host tick.
    again
        .host
        .lock()
        .unwrap()
        .snapshot
        .leases
        .get_mut(JOB)
        .unwrap()
        .ended_at_ms = Some(0);
    again
        .job_stream(JOB)
        .unwrap()
        .expire_chunks(u64::MAX)
        .unwrap();
}

#[tokio::test]
async fn terminal_ack_keeps_relay_open_for_an_in_flight_guest_heartbeat() {
    let (runtime, _, _) = fixture();
    let c = claims(JOB);
    let id = claim(&runtime, &c);
    let now = unix_ms();
    {
        let mut host = runtime.host.lock().unwrap();
        boot_at(&mut host, JOB, now);
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
    }
    let (relay, guest) = UnixStream::pair().unwrap();
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    let records = records();
    let mut terminal = crate::replay::decode(&records[5]).unwrap();
    terminal["last_seq"] = json!(0);
    guest.write_all(&records[0]).await.unwrap();
    write_frame(&mut guest, &terminal).await.unwrap();

    tokio::time::timeout(Duration::from_secs(10), async {
        let collector = stream::collect_for_test(&runtime, &c, relay, None, unix_ms);
        tokio::pin!(collector);
        // Poll the collector first, on the same thread, so if it returns and
        // closes the relay when it writes the ack, that happens before the
        // simulated Firecracker peer reads the ack or forwards a heartbeat.
        let (ack, collector_finished) = tokio::select! {
            biased;
            result = &mut collector => {
                result.unwrap();
                (guest_frame(&mut guest).await, true)
            }
            ack = guest_frame(&mut guest) => (ack, false),
        };
        assert_eq!(ack, json!({"type":"terminal_stored","jti":JOB}));
        // Hold the ack at the proxy while forwarding an already queued guest
        // write. Firecracker would reset the vsock if this write got EPIPE.
        write_frame(&mut guest, &json!({"type":"heartbeat"}))
            .await
            .expect("the relay must still accept guest writes before the runner consumes the ack");
        assert!(!collector_finished);
        drop(guest);
        collector.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn returned_chunks_are_stored_four_at_a_time_and_the_terminal_after_all_of_them() {
    const CHUNKS: u64 = 16;
    let (runtime, _, _) = fixture();
    let c = claims(JOB);
    let id = claim(&runtime, &c);
    {
        let mut host = runtime.host.lock().unwrap();
        boot_at(&mut host, JOB, unix_ms());
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
    }
    let (relay, guest) = UnixStream::pair().unwrap();
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    // All frames are waiting before the host reads the first.
    guest.write_all(&records()[0]).await.unwrap();
    for seq in 1..=CHUNKS {
        write_frame(
            &mut guest,
            &json!({"type":"return_chunk","seq":seq,"job_id":JOB,"path_index":0,"data":"YWJj"}),
        )
        .await
        .unwrap();
    }
    let mut terminal = crate::replay::decode(&records()[5]).unwrap();
    terminal["last_seq"] = json!(CHUNKS);
    write_frame(&mut guest, &terminal).await.unwrap();
    let stream = runtime.job_stream(JOB).unwrap();
    let syncs = || stream.with_store(|store| Ok(store.syncs())).unwrap();
    let before = syncs();
    tokio::time::timeout(Duration::from_secs(20), async {
        let collector = stream::collect_for_test(&runtime, &c, relay, None, unix_ms);
        let runner = async {
            let ack = guest_frame(&mut guest).await;
            assert_eq!(ack["type"], "terminal_stored");
            drop(guest);
        };
        let (collected, ()) = tokio::join!(collector, runner);
        collected.unwrap();
    })
    .await
    .unwrap();
    // Three waits each for `started` and the terminal, and three for every four
    // chunks. A pause of this process can only split a group once more.
    let commits = (syncs() - before) / 3;
    assert!(commits < 2 + CHUNKS as usize / 2, "{commits} commits");
    stream
        .with_store(|store| {
            assert_eq!(store.len() as u64, CHUNKS + 2);
            assert!(store.ended());
            assert_eq!(store.last_seq(), Some(CHUNKS));
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn detached_caller_retains_raw_output_returns_terminal_and_one_usage_across_poweroff_and_restart(
) {
    let (runtime, fake, storage) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    let frames = records();
    for frame in &frames[..5] {
        guest.write_all(frame).await.unwrap();
    }
    for frame in &frames[..5] {
        assert_eq!(next_record(&mut client).await.bytes, *frame);
    }
    drop(client);
    task.await.unwrap().unwrap();
    for frame in &frames[5..] {
        guest.write_all(frame).await.unwrap();
    }
    ack(&runtime, &mut guest).await;
    power_off(&runtime, &fake);
    let body = usage(&runtime);
    let outbox = runtime.host.lock().unwrap().snapshot.outbox.clone();
    assert_eq!(outbox.len(), 1);
    assert_eq!(replayed(&runtime).await, frames);
    assert_eq!(usage(&runtime), body);
    assert_eq!(runtime.host.lock().unwrap().snapshot.outbox, outbox);
    let restarted = reopen(&runtime, fake.clone(), storage.clone());
    restarted.recover().unwrap();
    assert_eq!(replayed(&restarted).await, frames);
    assert_eq!(usage(&restarted), body);
    assert_eq!(restarted.host.lock().unwrap().snapshot.outbox, outbox);
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("start:"))
            .count(),
        1
    );
    assert!(fake.scripted.lock().unwrap().is_empty());
    let index_path = storage
        .root
        .path()
        .join("replay")
        .join(JOB)
        .join("index.json");
    let mut index: Value = serde_json::from_slice(&std::fs::read(&index_path).unwrap()).unwrap();
    index["version"] = json!(999);
    std::fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    let quarantined = reopen(&restarted, fake.clone(), storage);
    quarantined.recover().unwrap();
    let frames = replayed(&quarantined).await;
    assert_eq!(frames.len(), 1);
    assert_eq!(
        crate::replay::decode(&frames[0]).unwrap()["outcome"]["type"],
        "outcome_unknown"
    );
    assert_eq!(usage(&quarantined), body);
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("start:"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_restart_ends_a_booted_job_whose_run_was_never_sent_and_spares_a_delivered_one() {
    let reports = |runtime: &Arc<Runtime>| {
        let host = runtime.host.lock().unwrap();
        let outbox = host.snapshot.outbox.iter();
        outbox.filter(|r| r.job.as_deref() == Some(JOB)).count()
    };
    for state in ["queued", "booting", "ready", "vm gone", "delivered"] {
        let (runtime, fake, storage) = fixture();
        let id = claim(&runtime, &claims(JOB));
        let delivered = state == "delivered";
        let disk = if state == "queued" {
            let host = runtime.host.lock().unwrap();
            host.snapshot.per_job.executions[JOB].disk_id.clone()
        } else {
            let mut host = runtime.host.lock().unwrap();
            let execution = host.begin_job_boot_at(JOB, unix_ms()).unwrap().unwrap();
            if state != "booting" {
                host.job_runner_hello(JOB).unwrap();
            }
            if delivered {
                host.delivered(id).unwrap();
            }
            execution.disk_id
        };
        if state == "vm gone" {
            fake.gone.lock().unwrap().insert(JOB.into());
        }
        let restarted = reopen(&runtime, fake.clone(), storage.clone());
        drop(runtime);
        restarted.recover().unwrap();
        let calls = fake.calls.lock().unwrap().clone();
        assert!(!calls.iter().any(|call| call.starts_with("start:")));
        if delivered {
            assert!(!calls.contains(&format!("stop:{JOB}")), "{calls:?}");
            assert!(!restarted.host.lock().unwrap().snapshot.per_job.executions[JOB].ended);
            restarted.stop_job(JOB, true, true).unwrap();
            continue;
        }
        let stops = calls.contains(&format!("stop:{JOB}"));
        assert_eq!(stops, matches!(state, "booting" | "ready"), "{calls:?}");
        if state != "vm gone" {
            let host = restarted.host.lock().unwrap();
            assert!(host.snapshot.per_job.executions[JOB].ended);
            let disk = &host.snapshot.per_job.disks[&disk];
            assert_eq!(disk.attached_job, None);
            assert!(!disk.quarantined, "no command wrote to this disk");
            assert_eq!(storage.releases.lock().unwrap()[JOB], 1);
        }
        // The caller attaches again and learns that it may ask elsewhere.
        let frames = replayed(&restarted).await;
        let terminal = crate::replay::decode(frames.last().unwrap()).unwrap();
        assert_eq!(terminal["type"], "terminal");
        assert_eq!(
            terminal["outcome"],
            json!({"type":"refused_before_start","reason":"transfer_interrupted"}),
            "{state}"
        );
        assert_eq!(terminal["ran"], "none");
        assert_eq!(
            terminal["refusal_detail"],
            "the server's agent restarted before the command was sent"
        );
        // Past the time that the host waits for a lost VM's exit report. The
        // disk of a lost VM then needs a recovery, which this fixture lacks.
        let settle = |runtime: &Arc<Runtime>| {
            let ticked = runtime.tick_jobs(unix_ms() + 2_000);
            assert!(ticked.is_ok() || state == "vm gone", "{ticked:?}");
        };
        settle(&restarted);
        assert_eq!(reports(&restarted), 1, "{state}");
        let again = reopen(&restarted, fake.clone(), storage.clone());
        drop(restarted);
        again.recover().unwrap();
        settle(&again);
        assert_eq!(reports(&again), 1, "{state}");
        let billed: Value = serde_json::from_slice(&usage(&again)).unwrap();
        assert_eq!(billed["started_at_ms"], billed["ended_at_ms"]);
        if state == "vm gone" {
            continue;
        }
        // Another job in the same workspace gets the same disk and boots.
        let mut host = again.host.lock().unwrap();
        host.record_host_resources(HostResources {
            at_ms: unix_ms(),
            job_vm_headroom_mib: u64::MAX,
            available_mem_mib: 1000,
            vcpu_ceiling: 2,
            permit_budget: 4,
        });
        host.claim(claims(JOB2), unix_ms()).unwrap();
        let next = host.begin_job_boot_at(JOB2, unix_ms()).unwrap().unwrap();
        assert_eq!(next.disk_id, disk);
    }
}

#[tokio::test]
async fn host_down_while_command_finishes_resumes_last_sequence_and_drops_duplicate_output() {
    let (runtime, fake, storage) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    let frames = records();
    for frame in &frames[..2] {
        guest.write_all(frame).await.unwrap();
        next_record(&mut client).await;
    }
    drop(client);
    task.await.unwrap().unwrap();
    let stream = runtime.job_stream(JOB).unwrap();
    stream.crash_for_test();
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream.running_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.starts_with("stop:")));
    drop(guest);
    // The guest has finished, but holds its terminal and VM until the resumed
    // connection acknowledges storage. The old host worker is no longer alive.
    let mut resumed = peer(&fake);
    let restarted = reopen(&runtime, fake.clone(), storage);
    restarted.recover().unwrap();
    handshake(&mut resumed).await;
    assert_eq!(
        read_frame(&mut resumed).await.unwrap(),
        json!({"type":"attach","job_id":JOB,"from_seq":1})
    );
    for frame in &frames[1..] {
        resumed.write_all(frame).await.unwrap();
    }
    ack(&restarted, &mut resumed).await;
    power_off(&restarted, &fake);
    assert_eq!(replayed(&restarted).await, frames);
    let body = usage(&restarted);
    assert_eq!(replayed(&restarted).await, frames);
    assert_eq!(usage(&restarted), body);
    assert_eq!(restarted.host.lock().unwrap().snapshot.outbox.len(), 1);
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("start:"))
            .count(),
        1
    );
}

#[tokio::test]
async fn live_controls_use_the_single_runner_connection_and_ended_controls_use_the_store() {
    let (runtime, fake, _) = fixture();
    let (client, task, mut guest) = launched(&runtime, &fake).await;
    drop(client);
    task.await.unwrap().unwrap();
    let mut c = claims(JOB);
    c.purpose = Purpose::Attach;
    let id = runtime
        .host
        .lock()
        .unwrap()
        .claim(c.clone(), unix_ms())
        .unwrap()
        .0;
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    for (kind, response) in [
        (
            "job_status",
            json!({"type":"job_status_reply","job_id":JOB,"state":"running"}),
        ),
        ("cancel", json!({"type":"cancel_reply","job_id":JOB})),
        (
            "withdraw",
            json!({"type":"withdraw_reply","outcome":"started"}),
        ),
    ] {
        let request = json!({"type":kind,"job_id":JOB});
        write_frame(&mut client, &request).await.unwrap();
        assert_eq!(guest_frame(&mut guest).await, request);
        write_frame(&mut guest, &response).await.unwrap();
        assert_eq!(read_frame(&mut client).await.unwrap(), response);
    }
    for frame in records() {
        guest.write_all(&frame).await.unwrap();
    }
    ack(&runtime, &mut guest).await;
    for (kind, response) in [
        ("cancel", "cancel_reply"),
        ("withdraw", "withdraw_reply"),
        ("job_status", "job_status_reply"),
    ] {
        write_frame(&mut client, &json!({"type":kind,"job_id":JOB}))
            .await
            .unwrap();
        let reply = read_frame(&mut client).await.unwrap();
        assert_eq!(reply["type"], response);
        if kind == "job_status" {
            assert_eq!(reply["state"], "ended");
        }
        if kind == "withdraw" {
            assert_eq!(reply["outcome"], "started");
        }
    }
    drop(client);
    task.await.unwrap().unwrap();
    power_off(&runtime, &fake);
}

#[tokio::test]
async fn failed_guest_channel_stops_after_teardown_timeout_and_replays_lost_settlement() {
    let (runtime, fake, _) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    for frame in &records()[..2] {
        guest.write_all(frame).await.unwrap();
        next_record(&mut client).await;
    }
    let began = std::time::Instant::now();
    drop(guest);
    let frames = tokio::time::timeout(Duration::from_secs(5), async {
        let mut frames = Vec::new();
        loop {
            let frame = read_frame(&mut client).await.unwrap();
            let ended = frame["type"] == "terminal";
            frames.push(frame);
            if ended {
                break;
            }
        }
        frames
    })
    .await
    .unwrap();
    assert!(began.elapsed() >= Duration::from_millis(1000));
    assert_eq!(frames.last().unwrap()["outcome"]["type"], "outcome_unknown");
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.billing[JOB]
            .usage
            .as_ref()
            .unwrap()
            .outcome,
        motor_lease::UsageOutcome::Lost
    );
    assert!(fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c == &format!("stop:{JOB}")));
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn delayed_exit_after_delivered_channel_failure_commits_terminal_for_live_and_attach() {
    let (runtime, fake, _) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    // No Started frame is observed, but the delivered Run may still have run.
    guest.write_all(&records()[1]).await.unwrap();
    assert_eq!(next_record(&mut client).await.value["seq"], 1);
    fake.fail_poll.store(true, Ordering::SeqCst);
    drop(guest);
    let stream = runtime.job_stream(JOB).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream.running_for_test() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!stream.with_store(|s| Ok(s.ended())).unwrap());
    fake.fail_poll.store(false, Ordering::SeqCst);
    runtime.collect_job_exits(unix_ms()).unwrap();
    assert!(stream.with_store(|s| Ok(s.ended())).unwrap());
    let terminal = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = read_frame(&mut client).await.unwrap();
            if frame["type"] == "terminal" {
                break frame;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(terminal["outcome"]["type"], "outcome_unknown");
    assert_eq!(terminal["ran"], "remote");
    assert_eq!(terminal["last_seq"], 2);
    // The VM's exit proves that nothing of the job is still running.
    assert_eq!(terminal["execution_ended"], true);
    task.await.unwrap().unwrap();
    let attached = replayed(&runtime).await;
    assert_eq!(
        crate::replay::decode(attached.last().unwrap()).unwrap(),
        terminal
    );
}

#[tokio::test]
async fn execution_exit_preserves_an_already_stored_runner_terminal() {
    let (runtime, fake, _) = fixture();
    let id = claim(&runtime, &claims(JOB));
    runtime.host.lock().unwrap().delivered(id).unwrap();
    let stored = runtime.job_stream(JOB).unwrap();
    stored
        .with_store(|s| {
            for frame in records() {
                s.append(&frame)?;
            }
            Ok(())
        })
        .unwrap();
    {
        let terminal = crate::replay::decode(records().last().unwrap()).unwrap();
        runtime.observe_job_frame(JOB, &terminal).unwrap();
    }
    power_off(&runtime, &fake);
    assert_eq!(
        stored.with_store(|s| s.frame(s.len() - 1)).unwrap(),
        Some(records().last().unwrap().clone())
    );
    assert_eq!(replayed(&runtime).await.last(), records().last());
}

#[tokio::test]
async fn evidence_gap_publishes_live_terminal_before_failed_stop_releases_disk() {
    let (runtime, fake, storage) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    guest.write_all(&records()[0]).await.unwrap();
    assert_eq!(next_record(&mut client).await.value["type"], "started");
    let disk = runtime.host.lock().unwrap().snapshot.per_job.executions[JOB]
        .disk_id
        .clone();
    fake.disk_holders
        .lock()
        .unwrap()
        .insert(disk.clone(), JOB.into());
    storage.recovery_available.store(true, Ordering::Release);
    fake.gone.lock().unwrap().insert(JOB.into());
    fake.fail_stop.store(true, Ordering::Release);
    let now = unix_ms();
    runtime.tick_jobs(now).unwrap();
    assert!(runtime.tick_jobs(now + 1000).is_err());

    let terminal = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let frame = next_record(&mut client).await;
            if frame.value["type"] == "terminal" {
                break frame.value;
            }
        }
    })
    .await
    .expect("the gap tick must deliver the terminal without waiting for helper stop");
    assert_eq!(terminal["outcome"]["type"], "outcome_unknown");
    task.await.unwrap().unwrap();
    let stream = runtime.job_stream(JOB).unwrap();
    let published = stream
        .with_store(|s| {
            assert!(s.ended());
            (0..s.len())
                .map(|position| s.frame(position))
                .collect::<Result<Vec<_>>>()
        })
        .unwrap();
    assert_eq!(
        published
            .iter()
            .filter(
                |frame| crate::replay::decode(frame.as_ref().unwrap()).unwrap()["type"]
                    == "terminal"
            )
            .count(),
        1
    );
    {
        let host = runtime.host.lock().unwrap();
        let execution = &host.snapshot.per_job.executions[JOB];
        assert!(!execution.ended);
        assert_eq!(
            execution.replay_completion,
            Some(crate::state::jobs::storage::ReplayCompletion::Terminal)
        );
        assert_eq!(
            host.snapshot.per_job.disks[&disk].attached_job.as_deref(),
            Some(JOB)
        );
        assert!(host.snapshot.per_job.disks[&disk].recovery.is_none());
    }
    assert!(fake.recovery_starts.lock().unwrap().is_empty());
    assert_eq!(
        fake.disk_holders
            .lock()
            .unwrap()
            .get(&disk)
            .map(String::as_str),
        Some(JOB)
    );

    // Publication, not helper cleanup, makes the selected outcome immutable.
    let late = crate::replay::decode(records().last().unwrap()).unwrap();
    let winner = runtime.observe_job_frame(JOB, &late).unwrap().unwrap();
    assert_eq!(winner["outcome"]["type"], "outcome_unknown");
    assert!(runtime.tick_jobs(now + 6000).is_err());
    assert!(fake.recovery_starts.lock().unwrap().is_empty());
    // Keep this test focused on release, not the later recovery VM lifecycle.
    storage.recovery_available.store(false, Ordering::Release);
    fake.fail_stop.store(false, Ordering::Release);
    runtime.tick_jobs(now + 11000).unwrap();
    {
        let host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions[JOB].ended);
        assert!(host.snapshot.per_job.disks[&disk].attached_job.is_none());
    }
    assert!(!fake.disk_holders.lock().unwrap().contains_key(&disk));
    assert!(!storage.held.lock().unwrap().contains(JOB));
    let after_release = stream
        .with_store(|s| {
            (0..s.len())
                .map(|position| s.frame(position))
                .collect::<Result<Vec<_>>>()
        })
        .unwrap();
    assert_eq!(
        after_release, published,
        "cleanup must not publish a second terminal"
    );
    drop((client, guest));
}

#[tokio::test]
async fn restart_recovers_a_missing_terminal_after_receipt_or_evidence_expiry() {
    use crate::state::jobs::storage::ReplayCompletion;
    for receipt in [false, true] {
        let (runtime, fake, storage) = fixture();
        let id = claim(&runtime, &claims(JOB));
        {
            let mut host = runtime.host.lock().unwrap();
            host.delivered(id).unwrap();
            if receipt {
                host.job_exit_received(
                    &motor_vm_helper::job::ExitReport {
                        job_id: JOB.into(),
                        oom_kill: 0,
                        egress_bytes: None,
                    },
                    unix_ms(),
                )
                .unwrap();
            }
            host.job_stopped(JOB, true).unwrap();
            // Older snapshots can have exit evidence without a replayable billing terminal.
            let mut next = host.snapshot.clone();
            next.billing.entry(JOB.into()).or_default().terminal = None;
            host.save(next).unwrap();
        }
        let mut store = crate::replay::Store::open(storage.root.path(), JOB).unwrap();
        store.append(&records()[1]).unwrap();
        drop(store);
        let restarted = reopen(&runtime, fake, storage);
        restarted.recover().unwrap();
        let stream = restarted.job_stream(JOB).unwrap();
        assert!(stream.with_store(|s| Ok(s.ended())).unwrap());
        assert_eq!(
            restarted.host.lock().unwrap().snapshot.per_job.executions[JOB].replay_completion,
            Some(ReplayCompletion::Terminal)
        );
        let attached = replayed(&restarted).await;
        let terminal = crate::replay::decode(attached.last().unwrap()).unwrap();
        assert_eq!(terminal["outcome"]["type"], "outcome_unknown");
        assert_eq!(terminal["ran"], "remote");
        assert_eq!(terminal["last_seq"], 1);
    }
}

#[test]
fn missing_terminal_without_durable_execution_end_is_not_repaired() {
    for ended_without_evidence in [false, true] {
        let (runtime, fake, storage) = fixture();
        claim(&runtime, &claims(JOB));
        if ended_without_evidence {
            let mut host = runtime.host.lock().unwrap();
            let mut next = host.snapshot.clone();
            next.per_job.executions.get_mut(JOB).unwrap().ended = true;
            host.save(next).unwrap();
        }
        let restarted = reopen(&runtime, fake, storage);
        let stream = restarted.job_stream(JOB).unwrap();
        let ended = stream.with_store(|s| Ok(s.ended()));
        if ended_without_evidence {
            assert!(ended.is_err());
        } else {
            assert!(!ended.unwrap());
        }
    }
}

#[tokio::test]
async fn authoritative_terminals_are_byte_identical_live_and_on_replay_after_restart() {
    for host_stop in [false, true] {
        let (runtime, fake, storage) = fixture();
        let (mut client, task, mut guest) = launched(&runtime, &fake).await;
        let frames = records();
        for frame in &frames[..5] {
            guest.write_all(frame).await.unwrap();
        }
        for frame in &frames[..5] {
            assert_eq!(next_record(&mut client).await.bytes, *frame);
        }
        if host_stop {
            runtime
                .host
                .lock()
                .unwrap()
                .job_host_stop(
                    JOB,
                    crate::state::settlement::StopCause::HostPressure,
                    unix_ms(),
                )
                .unwrap();
            let tail =
                bytes(br#"{ "type":"output", "seq":5, "stream":"stdout", "bytes":"dGFpbA==" }"#);
            guest.write_all(&tail).await.unwrap();
            assert_eq!(next_record(&mut client).await.bytes, tail);
        }
        let mut forged = crate::replay::decode(frames.last().unwrap()).unwrap();
        forged["oom_kill"] = json!({"cause":"host_pressure"});
        forged["mem_peak_mib"] = json!(140);
        forged["mem_working_peak_mib"] = json!(120);
        forged["mem_over_mib_ms"] = json!(222);
        if host_stop {
            forged["last_seq"] = json!(123);
        }
        let raw_terminal = bytes(&serde_json::to_vec(&forged).unwrap());
        guest.write_all(&raw_terminal).await.unwrap();
        let delivered = next_record(&mut client).await;
        assert_eq!(delivered.value["type"], "terminal");
        assert_eq!(delivered.value["last_seq"], if host_stop { 5 } else { 4 });
        if host_stop {
            assert_eq!(delivered.value["oom_kill"]["cause"], "host_pressure");
            assert_eq!(delivered.value["outcome"]["type"], "signal");
        } else {
            assert!(delivered.value.get("oom_kill").is_none());
            assert_eq!(delivered.value["outcome"]["type"], "exit");
            assert_eq!(
                delivered.value,
                crate::replay::decode(frames.last().unwrap()).unwrap(),
                "guest accounting must not change the caller's terminal"
            );
        }
        for name in ["mem_peak_mib", "mem_working_peak_mib", "mem_over_mib_ms"] {
            assert!(delivered.value.get(name).is_none());
        }
        ack_at(&runtime, &mut guest, if host_stop { 5 } else { 4 }).await;
        let stored = runtime.job_stream(JOB).unwrap();
        assert_eq!(
            stored.with_store(|s| s.raw_frame(s.len() - 1)).unwrap(),
            Some(raw_terminal)
        );
        drop(client);
        task.await.unwrap().unwrap();
        power_off(&runtime, &fake);
        let body = usage(&runtime);
        assert_eq!(replayed(&runtime).await.last().unwrap(), &delivered.bytes);
        let restarted = reopen(&runtime, fake.clone(), storage);
        restarted.recover().unwrap();
        assert_eq!(replayed(&restarted).await.last().unwrap(), &delivered.bytes);
        assert_eq!(usage(&restarted), body);
    }
}

#[tokio::test]
async fn concurrent_controls_receive_only_their_own_runner_reply() {
    let (runtime, fake, _) = fixture();
    let (client, task, mut guest) = launched(&runtime, &fake).await;
    let mut clients = vec![client];
    let mut tasks = vec![task];
    {
        let mut c = claims(JOB);
        c.purpose = Purpose::Attach;
        let id = runtime
            .host
            .lock()
            .unwrap()
            .claim(c.clone(), unix_ms())
            .unwrap()
            .0;
        let (mut client, task) = start(runtime.clone(), c, id).await;
        next_type(&mut client, "lease_ok").await;
        write_frame(&mut client, &hello()).await.unwrap();
        next_type(&mut client, "hello").await;
        clients.push(client);
        tasks.push(task);
    }
    for client in &mut clients {
        write_frame(client, &json!({"type":"job_status","job_id":JOB}))
            .await
            .unwrap();
        assert_eq!(guest_frame(&mut guest).await["type"], "job_status");
    }
    for ordinal in [1, 2] {
        write_frame(
            &mut guest,
            &json!({"type":"job_status_reply","job_id":JOB,"state":"running","ordinal":ordinal}),
        )
        .await
        .unwrap();
    }
    for (index, mut client) in clients.into_iter().enumerate() {
        assert_eq!(next_record(&mut client).await.value["ordinal"], index + 1);
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    runtime.stop_job(JOB, true, false).unwrap();
}

#[tokio::test]
async fn undelivered_upload_eof_keeps_the_no_start_terminal_and_hosted_receipt_live() {
    let (runtime, fake, _) = fixture();
    let c = claims(JOB);
    let id = claim(&runtime, &c);
    {
        let mut host = runtime.host.lock().unwrap();
        let disk = host.snapshot.per_job.executions[JOB].disk_id.clone();
        host.snapshot
            .per_job
            .disks
            .get_mut(&disk)
            .unwrap()
            .attached_job = Some("holder".into());
    }
    let (mut client, task) = start(runtime.clone(), c, id).await;
    queued(&mut client, JOB).await;
    write_frame(
        &mut client,
        &json!({"type":"bundle_chunk","index":0,"offset":0,"data":"YWJj"}),
    )
    .await
    .unwrap();
    client.shutdown().await.unwrap();
    let terminal = next_type(&mut client, "terminal").await;
    assert_eq!(terminal["outcome"]["type"], "refused_before_start");
    assert_eq!(terminal["outcome"]["reason"], "transfer_interrupted");
    assert_eq!(terminal["ran"], "none");
    next_type(&mut client, "hosted_terminal").await;
    task.await.unwrap().unwrap();
    let stream = runtime.job_stream(JOB).unwrap();
    assert_eq!(
        stream
            .with_store(|store| store.frame(0))
            .unwrap()
            .map(|frame| crate::replay::decode(&frame).unwrap()),
        Some(terminal)
    );
    let host = runtime.host.lock().unwrap();
    assert!(!host.snapshot.leases[JOB].delivered);
    assert_eq!(
        host.snapshot.zero_usage[JOB].started_at_ms,
        host.snapshot.zero_usage[JOB].ended_at_ms
    );
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn relayed_run_alone_sets_return_reservation_and_runner_hints_cannot_change_it() {
    use crate::state::jobs::storage::{REPLAY_RESERVATION_BYTES, RETURN_BYTES};
    for returns in [false, true] {
        let (runtime, fake, _storage) = fixture();
        let (mut client, task, mut guest) = launched_with_returns(&runtime, &fake, returns).await;
        write_frame(
            &mut guest,
            &json!({"type":"output","seq":0,"stream":"stdout","bytes":"eA=="}),
        )
        .await
        .unwrap();
        next_type(&mut client, "output").await;
        let expected = REPLAY_RESERVATION_BYTES - if returns { 0 } else { RETURN_BYTES };
        assert_eq!(
            runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].replay_reservation_bytes,
            Some(expected)
        );
        assert_eq!(
            runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].relayed_return_paths,
            Some(returns)
        );
        for frame in [
            json!({"type":"hello","return_paths":!returns,"return_reservation_bytes":if returns {0} else {RETURN_BYTES}}),
            json!({"type":"heartbeat","return_reservation_bytes":if returns {0} else {RETURN_BYTES}}),
            json!({"type":"accepted","return_paths":!returns}),
        ] {
            write_frame(&mut guest, &frame).await.unwrap();
        }
        write_frame(
            &mut guest,
            &json!({"type":"output","seq":1,"stream":"stdout","bytes":"eA=="}),
        )
        .await
        .unwrap();
        next_type(&mut client, "output").await;
        assert_eq!(
            runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].replay_reservation_bytes,
            Some(expected)
        );
        guest.write_all(records().last().unwrap()).await.unwrap();
        next_type(&mut client, "terminal").await;
        assert_eq!(guest_frame(&mut guest).await["type"], "terminal_stored");
        drop(client);
        task.await.unwrap().unwrap();
        power_off(&runtime, &fake);
    }
}

#[tokio::test]
async fn lifecycle_terminal_before_stream_started_keeps_real_result_replayable() {
    let (runtime, fake, _storage) = fixture();
    let (host_events, guest_events) = UnixStream::pair().unwrap();
    *fake.lifecycle.lock().unwrap() = Some(host_events);
    guest_events.set_nonblocking(true).unwrap();
    let mut events = tokio::net::UnixStream::from_std(guest_events).unwrap();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;

    // The lifecycle channel can deliver the entire job before the job relay
    // reads its first replay frame. Wait for each state change to be durable.
    write_frame(&mut events, &json!({"type":"event_replay","through_seq":0}))
        .await
        .unwrap();
    for (seq, event) in [(1, "admitted"), (2, "started"), (3, "terminal")] {
        write_frame(
            &mut events,
            &json!({"type":"event","event_seq":seq,"event":event,"jti":JOB,
                "mem_working_peak_mib":1,"mem_peak_mib":18}),
        )
        .await
        .unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut events))
            .await
            .expect("lifecycle event not acknowledged")
            .unwrap();
        assert_eq!(ack, json!({"type":"ack","event_seq":seq}));
    }
    let ended_at_ms = {
        let host = runtime.host.lock().unwrap();
        let lease = &host.snapshot.leases[JOB];
        assert_eq!(lease.state, LeaseState::Ended);
        assert!(lease.started_at_ms.is_some());
        assert!(host.snapshot.billing[JOB].terminal.is_none());
        lease.ended_at_ms.unwrap()
    };

    let records = records();
    guest.write_all(&records[0]).await.unwrap();
    let stream = runtime.job_stream(JOB).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream
            .with_store(|store| Ok(store.last_seq()))
            .expect("the delayed Started must not quarantine replay")
            != Some(0)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the delayed Started must be committed");
    {
        let host = runtime.host.lock().unwrap();
        let lease = &host.snapshot.leases[JOB];
        assert_eq!(lease.state, LeaseState::Ended);
        assert_eq!(lease.ended_at_ms, Some(ended_at_ms));
    }
    for record in &records[1..] {
        guest.write_all(record).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        for record in &records {
            assert_eq!(&next_record(&mut client).await.bytes, record);
        }
    })
    .await
    .expect("the caller must receive the full job stream and real terminal");
    ack(&runtime, &mut guest).await;
    drop(client);
    task.await.unwrap().unwrap();
    power_off(&runtime, &fake);
    assert_eq!(replayed(&runtime).await, records);
}

/// Replayed lifecycle terminals use the observation time for VMs booted by
/// this host process and the previous last-alive time for adopted VMs. Neither
/// end time may expire a return stream that is still sending its chunks.
async fn backlog_terminal_mid_transfer(restart: bool) {
    use crate::billing::RECORD_RETENTION_MS;
    use motor_protocol::{ReturnManifestEntry, ReturnManifestOutcome};
    let (runtime, fake, storage) = fixture();
    let (client, task, mut guest) = launched(&runtime, &fake).await;
    let chunk = |seq: u64, data: &str| json!({"type":"return_chunk","seq":seq,"job_id":JOB,"path_index":0,"offset":0,"data":data});
    for value in [
        json!({"type":"started","seq":0,"job_id":JOB}),
        json!({"type":"output","seq":1,"stream":"stdout","bytes":"eA=="}),
        chunk(2, "YWJj"),
        chunk(3, "ZGVm"),
    ] {
        write_frame(&mut guest, &value).await.unwrap();
    }
    let stream = runtime.job_stream(JOB).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while stream.with_store(|s| Ok(s.last_seq())).unwrap() != Some(3) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first chunks must be stored");
    // The caller detaches; the host keeps storing the runner's stream.
    drop(client);
    task.await.unwrap().unwrap();
    let stale = unix_ms() - 2 * RECORD_RETENTION_MS;
    let (runtime, stream) = if restart {
        stream.crash_for_test();
        tokio::time::timeout(Duration::from_secs(5), async {
            while stream.running_for_test() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(guest);
        guest = peer(&fake);
        let restarted = reopen(&runtime, fake.clone(), storage);
        {
            // The previous host process was last alive long before this start.
            let mut host = restarted.host.lock().unwrap();
            host.snapshot.last_alive = stale;
        }
        restarted.recover().unwrap();
        handshake(&mut guest).await;
        assert_eq!(
            read_frame(&mut guest).await.unwrap(),
            json!({"type":"attach","job_id":JOB,"from_seq":3})
        );
        // The resumed guest replays from the last stored sequence.
        write_frame(&mut guest, &chunk(3, "ZGVm")).await.unwrap();
        let stream = restarted.job_stream(JOB).unwrap();
        (restarted, stream)
    } else {
        // A long-running host keeps its predecessor's last-alive time.
        runtime.host.lock().unwrap().prior_alive_ms = stale;
        (runtime, stream)
    };
    let now = unix_ms();
    {
        let mut host = runtime.host.lock().unwrap();
        let terminal: motor_protocol::TenantEvent = serde_json::from_value(
            json!({"type":"event","event_seq":1,"event":"terminal","jti":JOB}),
        )
        .unwrap();
        host.event_observed(JOB, &terminal, now, false).unwrap();
        assert_eq!(
            host.snapshot.leases[JOB].ended_at_ms,
            Some(if restart { stale } else { now })
        );
    }
    // The host tick and every attach run this check.
    stream.expire_chunks(now).unwrap();
    let mut manifest = json!({"type":"return_manifest","seq":5,"job_id":JOB,"cap_bytes":134217728,"total_bytes":9});
    manifest["files"] = serde_json::to_value(vec![ReturnManifestEntry::returned(
        "/out",
        9,
        "0".repeat(64),
    )
    .with_chunks(3)])
    .unwrap();
    write_frame(&mut guest, &chunk(4, "Z2hp")).await.unwrap();
    write_frame(&mut guest, &manifest).await.unwrap();
    write_frame(
        &mut guest,
        &json!({"type":"terminal","job_id":JOB,"outcome":{"type":"exit","code":0},"wall_ms":100,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null,"last_seq":5}),
    )
    .await
    .unwrap();
    assert_eq!(guest_frame(&mut guest).await["type"], "terminal_stored");
    let frames: Vec<Value> = replayed(&runtime)
        .await
        .iter()
        .map(|f| crate::replay::decode(f).unwrap())
        .collect();
    let seqs: Vec<_> = frames.iter().filter_map(|f| f["seq"].as_u64()).collect();
    assert_eq!(seqs, [0, 1, 2, 3, 4, 5], "replay must stay contiguous");
    let manifest: motor_protocol::ReturnManifest = frames
        .iter()
        .find(|f| f["type"] == "return_manifest")
        .map(|f| serde_json::from_value(f.clone()).unwrap())
        .unwrap();
    assert!(matches!(
        manifest.files[0].outcome,
        ReturnManifestOutcome::Returned { size: 9, .. }
    ));
    let stored_chunks = || {
        stream
            .with_store(|s| {
                Ok((0..s.len())
                    .filter(|&i| {
                        crate::replay::decode(&s.raw_frame(i).unwrap().unwrap()).unwrap()["type"]
                            == "return_chunk"
                    })
                    .count())
            })
            .unwrap()
    };
    // Retention runs from when the host saw the job end, not from the
    // backlog lower bound, even if the lease end had stayed that old.
    let (observed, started) = {
        let mut host = runtime.host.lock().unwrap();
        let lease = host.snapshot.leases.get_mut(JOB).unwrap();
        lease.ended_at_ms = Some(stale);
        let started = lease.started_at_ms.unwrap();
        (
            host.snapshot.billing[JOB].ended_observed_ms.unwrap(),
            started,
        )
    };
    stream
        .expire_chunks(observed + RECORD_RETENTION_MS - 1)
        .unwrap();
    assert_eq!(stored_chunks(), 3);
    // Without any observation of the end, the period still cannot start
    // before the job itself started.
    {
        let mut host = runtime.host.lock().unwrap();
        let billing = host.snapshot.billing.get_mut(JOB).unwrap();
        billing.ended_observed_ms = None;
        billing.terminal_received_ms = None;
    }
    stream
        .expire_chunks(started + RECORD_RETENTION_MS - 1)
        .unwrap();
    assert_eq!(stored_chunks(), 3);
    stream
        .expire_chunks(observed + RECORD_RETENTION_MS)
        .unwrap();
    assert_eq!(stored_chunks(), 0);
    power_off(&runtime, &fake);
}

#[tokio::test]
async fn backlog_terminal_on_lifecycle_reconnect_keeps_streaming_chunks_contiguous() {
    backlog_terminal_mid_transfer(false).await;
}

#[tokio::test]
async fn backlog_terminal_after_host_restart_keeps_streaming_chunks_contiguous() {
    backlog_terminal_mid_transfer(true).await;
}

#[tokio::test]
async fn returned_files_that_expire_while_they_are_read_arrive_whole_or_not_at_all() {
    use crate::billing::RECORD_RETENTION_MS;
    use motor_protocol::{ReturnManifestEntry, ReturnManifestOutcome, ReturnPathsFailureCause};
    let (runtime, fake, _storage) = fixture();
    let (client, task, mut guest) = launched(&runtime, &fake).await;
    drop(client);
    task.await.unwrap().unwrap();
    // The pipe to the caller holds two of these chunks, so the host cannot
    // have read the last ones before the caller asks for them.
    const CHUNKS: u64 = 6;
    const CHUNK_BYTES: u64 = 390_000;
    let data = "YWJj".repeat(CHUNK_BYTES as usize / 3);
    write_frame(&mut guest, &json!({"type":"started","seq":0,"job_id":JOB}))
        .await
        .unwrap();
    for index in 0..CHUNKS {
        write_frame(
            &mut guest,
            &json!({"type":"return_chunk","seq":1 + index,"job_id":JOB,"path_index":0,
                "offset":index * CHUNK_BYTES,"data":data}),
        )
        .await
        .unwrap();
    }
    let total = CHUNKS * CHUNK_BYTES;
    let mut manifest = json!({"type":"return_manifest","seq":1 + CHUNKS,"job_id":JOB,
        "cap_bytes":134217728,"total_bytes":total});
    manifest["files"] = serde_json::to_value(vec![ReturnManifestEntry::returned(
        "/out",
        total,
        "0".repeat(64),
    )
    .with_chunks(CHUNKS as u32)])
    .unwrap();
    write_frame(&mut guest, &manifest).await.unwrap();
    guest.write_all(records().last().unwrap()).await.unwrap();
    assert_eq!(guest_frame(&mut guest).await["type"], "terminal_stored");
    power_off(&runtime, &fake);
    let end = runtime.host.lock().unwrap().snapshot.leases[JOB]
        .ended_at_ms
        .unwrap();
    let stream = runtime.job_stream(JOB).unwrap();

    // The hour ends after the caller has its first chunk.
    let (mut client, task, id) = observer(&runtime).await;
    assert_eq!(next_record(&mut client).await.value["type"], "started");
    assert_eq!(next_record(&mut client).await.value["type"], "return_chunk");
    assert!(!stream.expire_chunks(end + RECORD_RETENTION_MS).unwrap());
    let mut chunks = 1;
    let manifest = loop {
        let frame = next_record(&mut client).await.value;
        if frame["type"] == "return_manifest" {
            break serde_json::from_value::<motor_protocol::ReturnManifest>(frame).unwrap();
        }
        assert_eq!(frame["type"], "return_chunk");
        chunks += 1;
    };
    assert_eq!(chunks, CHUNKS);
    assert!(matches!(
        manifest.files[0].outcome,
        ReturnManifestOutcome::Returned { .. }
    ));
    assert_eq!(next_record(&mut client).await.value["type"], "terminal");
    drop(client);
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().close(id).unwrap();

    // A caller that takes another hour loses its connection instead of
    // getting a manifest that does not match the chunks it has.
    let (mut client, task, id) = observer(&runtime).await;
    assert_eq!(next_record(&mut client).await.value["type"], "started");
    assert_eq!(next_record(&mut client).await.value["type"], "return_chunk");
    assert!(stream.expire_chunks(end + 2 * RECORD_RETENTION_MS).unwrap());
    while let Ok(frame) = raw(&mut client).await {
        assert!(
            matches!(
                frame.value["type"].as_str(),
                Some("return_chunk" | "heartbeat")
            ),
            "{}",
            frame.value["type"]
        );
    }
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().close(id).unwrap();

    // Nobody reads any more: a new caller gets the expired result.
    let frames: Vec<Value> = replayed(&runtime)
        .await
        .iter()
        .map(|frame| crate::replay::decode(frame).unwrap())
        .collect();
    let kinds: Vec<_> = frames.iter().map(|f| f["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["started", "return_manifest", "terminal"]);
    let manifest: motor_protocol::ReturnManifest =
        serde_json::from_value(frames[1].clone()).unwrap();
    assert!(matches!(
        manifest.files[0].outcome,
        ReturnManifestOutcome::Failed {
            cause: ReturnPathsFailureCause::Expired,
            ..
        }
    ));
}

#[tokio::test]
async fn fake_clock_chunk_expiry_and_delayed_usage_acceptance_survive_restart_without_rebilling_attach(
) {
    use crate::billing::{RECORD_RETENTION_MS, REPLAY_RETENTION_MS};
    use motor_protocol::{ReturnManifestEntry, ReturnManifestOutcome, ReturnPathsFailureCause};
    let (runtime, fake, storage) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    let mut manifest = json!({"type":"return_manifest","seq":3,"job_id":JOB,"cap_bytes":134217728,"total_bytes":3});
    manifest["files"] = serde_json::to_value(vec![ReturnManifestEntry::returned(
        "/out",
        3,
        "0".repeat(64),
    )
    .with_chunks(1)])
    .unwrap();
    for value in [
        json!({"type":"started","seq":0,"job_id":JOB}),
        json!({"type":"output","seq":1,"stream":"stdout","bytes":"eA=="}),
        json!({"type":"return_chunk","seq":2,"job_id":JOB,"path_index":0,"offset":0,"data":"YWJj"}),
        manifest,
    ] {
        write_frame(&mut guest, &value).await.unwrap();
    }
    guest.write_all(records().last().unwrap()).await.unwrap();
    while next_record(&mut client).await.value["type"] != "terminal" {}
    assert_eq!(guest_frame(&mut guest).await["type"], "terminal_stored");
    drop(client);
    task.await.unwrap().unwrap();
    power_off(&runtime, &fake);
    let end = runtime.host.lock().unwrap().snapshot.leases[JOB]
        .ended_at_ms
        .unwrap();
    let queued = runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .outbox
        .iter()
        .find(|r| r.job.as_deref() == Some(JOB))
        .unwrap()
        .clone();
    let body = queued.body.clone();
    runtime
        .job_stream(JOB)
        .unwrap()
        .expire_chunks(end + RECORD_RETENTION_MS - 1)
        .unwrap();
    let before = replayed_at(&runtime, end + RECORD_RETENTION_MS - 1).await;
    assert!(before
        .iter()
        .any(|f| crate::replay::decode(f).unwrap()["type"] == "return_chunk"));
    runtime
        .job_stream(JOB)
        .unwrap()
        .expire_chunks(end + RECORD_RETENTION_MS)
        .unwrap();
    let after = replayed_at(&runtime, end + RECORD_RETENTION_MS).await;
    assert!(!after
        .iter()
        .any(|f| crate::replay::decode(f).unwrap()["type"] == "return_chunk"));
    let manifest: motor_protocol::ReturnManifest = after
        .iter()
        .map(|f| crate::replay::decode(f).unwrap())
        .find(|f| f["type"] == "return_manifest")
        .map(|f| serde_json::from_value(f).unwrap())
        .unwrap();
    assert!(matches!(
        manifest.files[0].outcome,
        ReturnManifestOutcome::Failed {
            cause: ReturnPathsFailureCause::Expired,
            size: Some(3)
        }
    ));
    assert_eq!(manifest.total_bytes, 0);
    let paths = vec!["/out".to_owned()];
    motor_protocol::ReturnAssembler::new(&paths, 134217728)
        .finish_expired_replay(&manifest, 1)
        .unwrap();
    let accepted = end + 2 * 24 * 60 * 60 * 1000;
    assert_eq!(
        runtime
            .host
            .lock()
            .unwrap()
            .prune_retention(accepted)
            .unwrap(),
        0
    );
    assert!(!replayed_at(&runtime, accepted).await.is_empty());
    assert_eq!(
        runtime
            .host
            .lock()
            .unwrap()
            .snapshot
            .outbox
            .iter()
            .filter(|r| r.job.as_deref() == Some(JOB))
            .map(|r| &r.body)
            .collect::<Vec<_>>(),
        vec![&body]
    );
    let reply = json!({"job_id":JOB,"settled_vcpu_ms":100,"released_vcpu_ms":0});
    assert!(runtime
        .host
        .lock()
        .unwrap()
        .finish_request_at(&queued, 200, &reply, accepted)
        .unwrap());
    assert!(runtime
        .host
        .lock()
        .unwrap()
        .finish_request_at(&queued, 200, &reply, accepted + 1000)
        .unwrap());
    assert_eq!(queued.body, body);
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].usage_accepted_at_ms,
        Some(accepted)
    );
    let restarted = reopen(&runtime, fake, storage.clone());
    let boundary = accepted + REPLAY_RETENTION_MS;
    assert_eq!(
        restarted
            .host
            .lock()
            .unwrap()
            .prune_retention(boundary)
            .unwrap(),
        0
    );
    let frames = replayed_at(&restarted, boundary).await;
    assert_eq!(
        frames
            .iter()
            .filter(|f| crate::replay::decode(f).unwrap()["type"] == "terminal")
            .count(),
        1
    );
    assert!(restarted
        .host
        .lock()
        .unwrap()
        .snapshot
        .outbox
        .iter()
        .all(|r| r.job.as_deref() != Some(JOB)));
    assert_eq!(
        restarted
            .host
            .lock()
            .unwrap()
            .prune_retention(boundary + 1)
            .unwrap(),
        1
    );
    let mut attach = claims(JOB);
    attach.purpose = Purpose::Attach;
    attach.exp = (boundary + 1) / 1000 + 300;
    assert!(restarted
        .host
        .lock()
        .unwrap()
        .claim(attach, boundary + 1)
        .is_err());
    assert_eq!(
        crate::replay::Store::open(storage.root.path(), JOB)
            .unwrap()
            .len(),
        0
    );
}

/// A job that ran, whose VM has stopped and whose usage report is queued.
fn finished_with_queued_usage(runtime: &Arc<Runtime>) -> (u64, crate::billing::Request) {
    let id = claim(runtime, &claims(JOB));
    let end = unix_ms();
    {
        let mut host = runtime.host.lock().unwrap();
        host.begin_job_boot_at(JOB, end).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
        host.job_started(JOB, end).unwrap();
        let terminal = crate::replay::decode(records().last().unwrap()).unwrap();
        host.receive_terminal(JOB, terminal, end).unwrap();
    }
    runtime.stop_job(JOB, false, false).unwrap();
    let mut host = runtime.host.lock().unwrap();
    host.terminal_delivered(JOB, end).unwrap();
    let queued = |r: &&crate::billing::Request| r.job.as_deref() == Some(JOB);
    let request = host.snapshot.outbox.iter().find(queued).unwrap().clone();
    assert!(host.snapshot.per_job.executions[JOB].ended);
    (end, request)
}

#[test]
fn a_finally_refused_usage_report_starts_the_retention_of_its_job() {
    use crate::billing::REPLAY_RETENTION_MS;
    for (status, reply, ends) in [
        (409, json!({"error":"job_settled"}), true),
        (409, json!({"error":"job_conflict"}), true),
        (404, json!({"error":"job_unknown"}), true),
        (503, json!({"error":"unavailable"}), false),
        (200, Value::Null, false),
    ] {
        let (runtime, fake, storage) = fixture();
        let (end, request) = finished_with_queued_usage(&runtime);
        // The answer comes long after the job, as it does after an outage.
        let answered = end + 2 * 24 * 60 * 60 * 1000;
        let finished = runtime
            .host
            .lock()
            .unwrap()
            .finish_request_at(&request, status, &reply, answered)
            .unwrap();
        assert_eq!(finished, ends, "{status} {reply}");
        let restarted = reopen(&runtime, fake, storage);
        let mut host = restarted.host.lock().unwrap();
        assert_eq!(host.snapshot.outbox.contains(&request), !ends);
        let execution = &host.snapshot.per_job.executions[JOB];
        assert_eq!(execution.usage_accepted_at_ms, None);
        assert_eq!(
            execution
                .usage_refused
                .as_ref()
                .map(|r| (json!(r.code), r.at_ms)),
            ends.then(|| (reply["error"].clone(), answered)),
        );
        let boundary = answered + REPLAY_RETENTION_MS;
        assert_eq!(host.prune_retention(boundary).unwrap(), 0);
        assert_eq!(
            host.prune_retention(boundary + 1).unwrap(),
            usize::from(ends),
            "{status} {reply}"
        );
        // The host keeps the last execution of every disk that still exists.
        // With the disk gone, only the usage report can hold this one back.
        for disk in host.snapshot.per_job.disks.values_mut() {
            disk.deleted = true;
        }
        let released = [JOB.to_owned()].into();
        let forgettable = host.forgettable_executions(None, 10, &released);
        assert_eq!(forgettable.len(), usize::from(ends), "{status} {reply}");
    }
}

#[test]
fn a_usage_report_the_broker_calls_malformed_or_that_expired_in_the_queue_has_ended() {
    use crate::billing::OUTBOX_MAX_AGE_MS;
    for code in ["rejected", "expired"] {
        let (runtime, fake, storage) = fixture();
        let (_, request) = finished_with_queued_usage(&runtime);
        {
            let mut host = runtime.host.lock().unwrap();
            assert_eq!(
                host.snapshot.per_job.executions[JOB].usage_ended_at_ms(),
                None
            );
            if code == "rejected" {
                host.reject_request(&request).unwrap();
            } else {
                host.expire_outbox(request.created_ms + OUTBOX_MAX_AGE_MS)
                    .unwrap();
            }
        }
        let restarted = reopen(&runtime, fake, storage);
        let host = restarted.host.lock().unwrap();
        let execution = &host.snapshot.per_job.executions[JOB];
        assert_eq!(execution.usage_refused.as_ref().unwrap().code, code);
        assert_eq!(execution.usage_accepted_at_ms, None);
        assert!(execution.usage_ended_at_ms().is_some());
    }
}

#[test]
fn a_usage_report_dropped_by_an_earlier_version_ends_at_the_first_start() {
    use crate::billing::REPLAY_RETENTION_MS;
    for dropped in [true, false] {
        let (runtime, fake, storage) = fixture();
        finished_with_queued_usage(&runtime);
        {
            // An earlier version removed the report and noted nothing.
            let mut host = runtime.host.lock().unwrap();
            let mut next = host.snapshot.clone();
            if dropped {
                next.outbox.clear();
            }
            host.save(next).unwrap();
        }
        let ended = |runtime: &Arc<Runtime>| {
            runtime.host.lock().unwrap().snapshot.per_job.executions[JOB].usage_ended_at_ms()
        };
        assert_eq!(ended(&runtime), None);
        let restarted = reopen(&runtime, fake.clone(), storage.clone());
        restarted.recover().unwrap();
        let at = ended(&restarted);
        assert_eq!(at.is_some(), dropped);
        let again = reopen(&restarted, fake, storage);
        again
            .host
            .lock()
            .unwrap()
            .start_billing(unix_ms() + 60_000)
            .unwrap();
        assert_eq!(ended(&again), at, "a later start must not extend it");
        if let Some(at) = at {
            let mut host = again.host.lock().unwrap();
            let boundary = at + REPLAY_RETENTION_MS;
            assert_eq!(host.prune_retention(boundary).unwrap(), 0);
            assert_eq!(host.prune_retention(boundary + 1).unwrap(), 1);
        }
    }
}

/// A delivered job with a stored start and one line of output that this host
/// process has not opened yet.
fn stored_replay(runtime: &Arc<Runtime>, storage: &Storage, job: &str, workspace: u8) {
    let mut claims = claims(job);
    claims.workspace_key_hash = Some(motor_lease::base64url(&[workspace; 32]));
    let id = claim(runtime, &claims);
    {
        let mut host = runtime.host.lock().unwrap();
        host.begin_job_boot_at(job, unix_ms()).unwrap().unwrap();
        host.job_runner_hello(job).unwrap();
        host.delivered(id).unwrap();
    }
    let mut store = crate::replay::Store::open(storage.root.path(), job).unwrap();
    let started = json!({"type":"started","seq":0,"job_id":job});
    store
        .append(&bytes(&serde_json::to_vec(&started).unwrap()))
        .unwrap();
    store.append(&records()[1]).unwrap();
}

#[test]
fn opening_one_replay_holds_up_no_other_job_and_its_deletion_waits_for_it() {
    use std::sync::mpsc::channel;
    let (runtime, _, storage) = fixture();
    const JOB3: &str = "00000000-0000-7000-8000-000000000003";
    for (job, workspace) in [(JOB, 5), (JOB2, 6), (JOB3, 7)] {
        stored_replay(&runtime, &storage, job, workspace);
    }
    runtime.job_stream(JOB3).unwrap();
    let (entered, arrived) = channel();
    let (go_on, release) = channel::<()>();
    let (entered, release) = (Mutex::new(entered), Mutex::new(release));
    *runtime.on_replay_open.lock().unwrap() = Some(Arc::new(move |job: &str| {
        if job == JOB {
            entered.lock().unwrap().send(()).unwrap();
            let _ = release.lock().unwrap().recv();
        }
    }));
    let open = |job: &'static str| {
        let runtime = runtime.clone();
        let (sent, opened) = channel();
        std::thread::spawn(move || {
            let highest = runtime.job_stream(job).map(|_| {
                let host = runtime.host.lock().unwrap();
                host.snapshot.leases[job].highest_seq
            });
            let _ = sent.send(highest);
        });
        opened
    };
    let first = open(JOB);
    arrived.recv_timeout(STUCK).unwrap();
    for (job, what) in [(JOB3, "a lookup"), (JOB2, "an open")] {
        let highest = open(job)
            .recv_timeout(STUCK)
            .unwrap_or_else(|_| panic!("{what} of another job waits for this open"));
        assert_eq!(highest.unwrap(), 1);
    }
    // Both readers get what the one open read, and the deletion waits for it.
    let second = open(JOB);
    let r = runtime.clone();
    let deletion = std::thread::spawn(move || r.erase_closed_job_replay(JOB));
    assert!(first.try_recv().is_err());
    assert!(!deletion.is_finished());
    drop(go_on);
    for reader in [first, second] {
        assert_eq!(reader.recv_timeout(STUCK).unwrap().unwrap(), 1);
    }
    deletion.join().unwrap().unwrap();
    assert!(arrived.try_recv().is_err(), "the replay was opened twice");
    // The deleted replay stays deleted.
    let late = runtime.job_stream(JOB).unwrap();
    assert!(late.with_store(|_| Ok(())).is_err());
    runtime.job_streams.lock().unwrap().remove(JOB);
    let late = runtime.job_stream(JOB).unwrap();
    assert!(late.with_store(|_| Ok(())).is_err());
    assert!(!storage.root.path().join("replay").join(JOB).exists());
    assert!(arrived.try_recv().is_err());
}

/// The jobs this process keeps an open replay, launch state or stop lock for.
fn loaded_jobs(runtime: &Runtime) -> BTreeSet<String> {
    let mut jobs: BTreeSet<_> = runtime
        .job_streams
        .lock()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    jobs.extend(runtime.job_launches.lock().unwrap().keys().cloned());
    jobs.extend(runtime.job_stops.lock().unwrap().keys().cloned());
    jobs
}

#[tokio::test]
async fn a_finished_job_leaves_memory_at_once_and_disk_after_its_retention() {
    use crate::billing::{RECORD_RETENTION_MS, REPLAY_RETENTION_MS};
    let (runtime, fake, storage) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    for record in records() {
        guest.write_all(&record).await.unwrap();
    }
    while next_record(&mut client).await.value["type"] != "terminal" {}
    assert_eq!(guest_frame(&mut guest).await["type"], "terminal_stored");
    let now = unix_ms();
    // The VM is still shutting down.
    runtime.tick_jobs(now).unwrap();
    assert!(loaded_jobs(&runtime).contains(JOB));
    drop(client);
    task.await.unwrap().unwrap();
    power_off(&runtime, &fake);
    drop(guest);

    // An attached caller keeps the replay open.
    let attached = runtime.job_stream(JOB).unwrap();
    // The relay thread ends on its own time.
    let mut now = now;
    let began = std::time::Instant::now();
    while Arc::strong_count(&attached) > 2 {
        assert!(began.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    now += FINISHED_PASS_MS;
    runtime.tick_jobs(now).unwrap();
    assert_eq!(runtime.job_streams.lock().unwrap().len(), 1);
    drop(attached);
    now += FINISHED_PASS_MS;
    runtime.tick_jobs(now).unwrap();
    assert_eq!(loaded_jobs(&runtime), BTreeSet::new());

    // A reattach opens the stored replay again.
    let kinds = |frames: Vec<Vec<u8>>| -> Vec<String> {
        frames
            .iter()
            .map(|f| {
                crate::replay::decode(f).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    };
    let stored = [
        "started",
        "output",
        "return_result",
        "return_chunk",
        "return_manifest",
        "terminal",
    ];
    assert_eq!(kinds(replayed(&runtime).await), stored);
    now += FINISHED_PASS_MS;
    runtime.tick_jobs(now).unwrap();
    assert_eq!(loaded_jobs(&runtime), BTreeSet::new());

    // The returned file expires after an hour although no replay is open.
    now += RECORD_RETENTION_MS;
    runtime.tick_jobs(now).unwrap();
    assert_eq!(loaded_jobs(&runtime), BTreeSet::new());
    let left = kinds(replayed(&runtime).await);
    assert!(!left.contains(&"return_chunk".to_owned()), "{left:?}");

    let request = {
        let host = runtime.host.lock().unwrap();
        let outbox = &host.snapshot.outbox;
        outbox
            .iter()
            .find(|r| r.job.as_deref() == Some(JOB))
            .unwrap()
            .clone()
    };
    let reply = json!({"job_id":JOB,"settled_vcpu_ms":100,"released_vcpu_ms":0});
    runtime
        .host
        .lock()
        .unwrap()
        .finish_request_at(&request, 200, &reply, now)
        .unwrap();
    let directory = storage.root.path().join("replay").join(JOB);
    let disk_id = {
        let host = runtime.host.lock().unwrap();
        host.snapshot.per_job.executions[JOB].disk_id.clone()
    };
    now += REPLAY_RETENTION_MS;
    runtime.tick_jobs(now).unwrap();
    assert!(runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .leases
        .contains_key(JOB));
    now += crate::billing::RETENTION_INTERVAL_MS;
    runtime.tick_jobs(now).unwrap();
    {
        // The checkout disk is still warm, and this is the only job that used it.
        let host = runtime.host.lock().unwrap();
        assert!(!host.snapshot.leases.contains_key(JOB));
        assert!(!host.snapshot.billing.contains_key(JOB));
        assert!(host.snapshot.per_job.executions.contains_key(JOB));
    }
    {
        let mut host = runtime.host.lock().unwrap();
        let mut next = host.snapshot.clone();
        next.per_job.disks.get_mut(&disk_id).unwrap().deleted = true;
        host.save(next).unwrap();
    }
    // The host still counts the callers above as connected: this test serves
    // them without the listener, which closes a connection when it ends.
    now += FINISHED_PASS_MS;
    runtime.tick_jobs(now).unwrap();
    assert!(directory.exists());
    for id in 1..=3 {
        runtime.host.lock().unwrap().close(id).unwrap();
    }
    now += FINISHED_PASS_MS;
    runtime.tick_jobs(now).unwrap();
    assert!(!directory.exists());
    assert_eq!(loaded_jobs(&runtime), BTreeSet::new());
    let mut attach = claims(JOB);
    attach.purpose = Purpose::Attach;
    attach.exp = now / 1000 + 300;
    assert!(runtime.host.lock().unwrap().claim(attach, now).is_err());
    let restarted = reopen(&runtime, fake, storage);
    let host = restarted.host.lock().unwrap();
    assert!(!host.snapshot.per_job.executions.contains_key(JOB));
    assert!(!host.snapshot.per_job.disks.contains_key(&disk_id));
}

#[test]
fn old_execution_snapshot_has_conservative_replay_defaults() {
    let (runtime, _, _) = fixture();
    claim(&runtime, &claims(JOB));
    let mut snapshot = serde_json::to_value(&runtime.host.lock().unwrap().snapshot).unwrap();
    let execution = snapshot["per_job"]["executions"][JOB]
        .as_object_mut()
        .unwrap();
    execution.remove("relayed_return_paths");
    execution.remove("usage_accepted_at_ms");
    let snapshot: crate::state::Snapshot = serde_json::from_value(snapshot).unwrap();
    assert_eq!(snapshot.per_job.executions[JOB].relayed_return_paths, None);
    assert_eq!(snapshot.per_job.executions[JOB].usage_accepted_at_ms, None);
    assert_eq!(
        snapshot.per_job.executions[JOB].replay_reservation_bytes,
        Some(crate::state::jobs::storage::REPLAY_RESERVATION_BYTES)
    );
}

#[tokio::test]
async fn slow_live_caller_and_restarted_attach_receive_truncation_then_all_retained_frames() {
    let (runtime, fake, storage) = fixture();
    let (mut client, task, mut guest) = launched(&runtime, &fake).await;
    write_frame(&mut guest, &json!({"type":"started","seq":0,"job_id":JOB}))
        .await
        .unwrap();
    for seq in 1..=110 {
        write_frame(
            &mut guest,
            &json!({"type":"output","seq":seq,"stream":"stdout","bytes":"e".repeat(700_000)}),
        )
        .await
        .unwrap();
    }
    guest.write_all(records().last().unwrap()).await.unwrap();
    assert_eq!(guest_frame(&mut guest).await["type"], "terminal_stored");
    let mut seen = Vec::new();
    let mut terminal_count = 0;
    loop {
        let value = next_record(&mut client).await.value;
        if value["type"] == "output" {
            seen.push(value);
        } else if value["type"] == "terminal" {
            terminal_count += 1;
            break;
        }
    }
    assert_eq!(terminal_count, 1);
    let beginning = seen
        .iter()
        .position(|v| v["truncated_before_seq"].is_u64())
        .expect("slow caller must cross an evicted segment");
    let earliest = seen[beginning]["seq"].as_u64().unwrap();
    assert_eq!(seen[beginning]["truncated_before_seq"], earliest);
    assert_eq!(
        seen[beginning..]
            .iter()
            .map(|f| f["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        (earliest..=110).collect::<Vec<_>>()
    );
    drop(client);
    task.await.unwrap().unwrap();
    power_off(&runtime, &fake);
    let restarted = reopen(&runtime, fake, storage);
    let replay = replayed(&restarted).await;
    let output: Vec<_> = replay
        .iter()
        .map(|f| crate::replay::decode(f).unwrap())
        .filter(|f| f["type"] == "output")
        .collect();
    assert_eq!(output[0]["truncated_before_seq"], earliest);
    assert_eq!(
        output
            .iter()
            .map(|f| f["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        (earliest..=110).collect::<Vec<_>>()
    );
    assert_eq!(
        replay
            .iter()
            .filter(|f| crate::replay::decode(f).unwrap()["type"] == "terminal")
            .count(),
        1
    );
}
