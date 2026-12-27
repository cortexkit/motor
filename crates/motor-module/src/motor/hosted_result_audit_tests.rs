use super::*;
use crate::hosted::tests::harness::{Behavior, Harness, NoSsh};
use crate::hosted_salt::tests::{motor as test_motor, storage as test_storage};
use crate::transport::HandshakeContext;
use motor_protocol::{BytePayload, Outcome, Output, OutputStream, Ran};
use std::sync::atomic::AtomicUsize;

#[test]
fn detached_return_chunks_retain_only_the_bounded_ring() {
    let owner = Owner::new(0);
    let id = Uuid::now_v7();
    let (_, peak) = crate::allocation_tests::peak(|| {
        for seq in 0..2048 {
            owner.publish(Ok(StreamRecord::ReturnChunk(
                motor_protocol::ReturnChunk::new(
                    id,
                    seq,
                    0,
                    seq * 65_536,
                    BytePayload(vec![b'x'; 65_536]),
                ),
            )));
        }
    });
    eprintln!("detached 128 MiB return stream: peak_heap_bytes={peak}");
    let state = owner.state.lock().unwrap();
    assert!(state.subscribers.is_empty());
    assert_eq!(state.cursor, 2048);
    assert!(
        state.floor > 0,
        "old chunks must be replayed from the runner"
    );
    assert!(state.bytes <= RING_BYTES);
    assert!(
        peak < 2 * RING_BYTES,
        "128 MiB stream allocated {peak} live bytes"
    );
}

#[test]
fn a_record_is_measured_exactly_without_encoding_its_data() {
    let id = Uuid::now_v7();
    let mut records = vec![StreamRecord::Accepted(Accepted::new(id, 0))];
    for length in [0, 1, 2, 3, 1000] {
        let data = || BytePayload(vec![0xff; length]);
        let output = Output::new(7, OutputStream::Stderr, data());
        records.push(StreamRecord::Output(output.clone()));
        records.push(StreamRecord::Output(output.with_truncated_before_seq(7)));
        records.push(StreamRecord::ReturnChunk(motor_protocol::ReturnChunk::new(
            id,
            8,
            1,
            length as u64,
            data(),
        )));
    }
    for mut record in records {
        let json = serde_json::to_vec(&record).unwrap();
        assert_eq!(encoded_size(&mut record), json.len());
        assert_eq!(serde_json::to_vec(&record).unwrap(), json);
    }
    let mut large = StreamRecord::Output(Output::new(
        1,
        OutputStream::Stdout,
        BytePayload(vec![b'x'; 512 * 1024]),
    ));
    let (_, peak) = crate::allocation_tests::peak(|| encoded_size(&mut large));
    assert!(peak < 4096, "measuring allocated {peak} bytes");
}

#[test]
fn a_subscriber_continues_where_it_was_after_eviction_and_rewind() {
    let owner = Owner::new(0);
    let publish = |seqs: std::ops::Range<u64>| {
        for seq in seqs {
            let output = Output::new(seq, OutputStream::Stdout, BytePayload(vec![b'x']));
            owner.publish(Ok(StreamRecord::Output(output)));
        }
    };
    let unread = |index: u64| -> Vec<u64> {
        let state = owner.state.lock().unwrap();
        state.unread(index).map(|(at, _, _)| *at).collect()
    };
    assert!(unread(0).is_empty());
    assert!(unread(5).is_empty());
    publish(0..3);
    assert_eq!(unread(0), [0, 1, 2]);
    assert_eq!(unread(2), [2]);
    assert!(unread(3).is_empty());
    let all = RING_RECORDS as u64 + 10;
    publish(3..all);
    // The first ten are gone.
    assert_eq!(unread(0).len(), RING_RECORDS);
    assert_eq!(unread(0)[0], 10);
    assert_eq!(unread(all - 1), [all - 1]);
    // Replayed records get new numbers.
    owner.state.lock().unwrap().rewind = Some(0);
    owner.take_rewind();
    assert!(unread(all - 1).is_empty());
    publish(0..2);
    assert_eq!(unread(all - 1), [all, all + 1]);
    assert_eq!(unread(all + 1), [all + 1]);
}

async fn detached(h: &Harness, root: &std::path::Path) -> (Motor, Uuid) {
    let motor = test_motor(h.config(), root, Arc::new(NoSsh(AtomicUsize::new(0)))).unwrap();
    let id = Uuid::now_v7();
    motor.storage.create(id, 60, None, None, false).unwrap();
    motor.storage.hosted_route(id, h.route.clone()).unwrap();
    let (channel, lease) = crate::hosted::Client::new(h.route.clone())
        .run(id, &Harness::request(root), &motor.storage)
        .await
        .unwrap();
    drop(channel);
    motor
        .storage
        .hosted_update(id, |state| {
            state.lease(&lease);
            state.mark_run_sent();
        })
        .unwrap();
    (motor, id)
}

async fn settled(motor: &Motor, id: Uuid) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while motor.hosted_state(id).unwrap().billing == crate::BillingStatus::Pending {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("settlement must complete");
}

fn fixture() -> (cortexkit_test_support::ScratchDir, Motor, Uuid) {
    let root = cortexkit_test_support::ScratchDir::new("hosted-owner-audit");
    let motor = test_motor(
        crate::Config::default(),
        &root,
        Arc::new(crate::hosted::tests::harness::NoSsh(
            std::sync::atomic::AtomicUsize::new(0),
        )),
    )
    .unwrap();
    let id = Uuid::now_v7();
    motor.storage.create(id, 60, None, None, false).unwrap();
    let mut route = crate::HostedJobState::new(&motor.config);
    route.mark_run_sent();
    route.retry_iat = Some(crate::hosted::now_s());
    route.max_runtime_s = Some(60);
    route.placement = Some(motor_lease::Placement {
        host: "first-party-audit".into(),
        vm: None,
    });
    motor.storage.hosted_route(id, route).unwrap();
    (root, motor, id)
}

fn output(seq: u64, bytes: usize) -> StreamRecord {
    StreamRecord::Output(Output::new(
        seq,
        OutputStream::Stdout,
        BytePayload(vec![b'x'; bytes]),
    ))
}

fn real_terminal(id: Uuid) -> TerminalRecord {
    TerminalRecord::new(id, Outcome::Exit { code: 41 }, 125, 0, 0).with_ran(Ran::Remote)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_01_settled_first_party_is_absent_from_recovery_inventory() {
    let (_root, motor, id) = fixture();
    motor
        .storage
        .hosted_update(id, |state| {
            state.terminal = Some(real_terminal(id));
            state.billing = crate::BillingStatus::Available;
        })
        .unwrap();
    assert!(!motor.storage.unsettled_hosted().contains(&id));
    motor.resume_finishes().await;
    assert!(!motor.hosted_results.lock().unwrap().contains_key(&id));
    motor.close().await;
}

#[tokio::test]
async fn audit_04_sandbox_loss_preserves_real_terminal() {
    let (_root, motor, id) = fixture();
    motor
        .storage
        .hosted_update(id, |state| state.terminal = Some(real_terminal(id)))
        .unwrap();
    let (tx, mut records) = mpsc::channel(32);
    motor.lost_sandbox(id, &tx).await.unwrap();
    assert_eq!(
        motor.hosted_state(id).unwrap().terminal.unwrap().outcome,
        Outcome::Exit { code: 41 }
    );
    assert!(
        matches!(records.recv().await.unwrap().unwrap(), StreamRecord::Terminal(t) if t.outcome == Outcome::Exit { code: 41 })
    );
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn audit_04_first_durable_boat_terminal_starts_drain_before_transport_progress() {
    let (_root, motor, id) = fixture();
    motor
        .storage
        .hosted_update(id, |state| {
            state.placement.as_mut().unwrap().host = "boat:audit".into()
        })
        .unwrap();
    let owner = motor.reserve_hosted_result(id, u64::MAX);
    owner.state.lock().unwrap().subscribers.insert(7, 9);
    motor
        .persist_hosted_terminal(id, real_terminal(id))
        .unwrap();
    let (deadline, cohort) = owner
        .state
        .lock()
        .unwrap()
        .boat_drain
        .clone()
        .expect("durable probe terminal did not start the end-to-end drain bound");
    assert!(deadline <= tokio::time::Instant::now() + Duration::from_secs(60));
    assert_eq!(cohort, vec![7]);
    tokio::time::advance(Duration::from_secs(30)).await;
    motor
        .persist_hosted_terminal(id, real_terminal(id))
        .unwrap();
    assert_eq!(
        owner.state.lock().unwrap().boat_drain.as_ref().unwrap().0,
        deadline,
        "a replayed terminal extended the original drain bound"
    );
    motor.hosted_results.lock().unwrap().remove(&id);
    motor
        .storage
        .hosted_update(id, |state| {
            state.finish_done = true;
            state.billing = crate::BillingStatus::Unavailable;
        })
        .unwrap();
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn audit_05_max_cursor_drain_honors_pending_subscriber_rewind() {
    for rewind in [None, Some(9)] {
        let owner = Owner::new(u64::MAX);
        {
            let mut state = owner.state.lock().unwrap();
            state.subscribers.insert(0, 9);
            state.rewind = rewind;
        }
        assert!(!owner.wait_boat_subscribers(0, false).await);
        assert_eq!(owner.state.lock().unwrap().rewind, Some(9));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_07_subscribing_to_stopped_owner_never_strands_caller() {
    let (_root, motor, id) = fixture();
    motor
        .storage
        .hosted_update(id, |state| {
            state.terminal = Some(real_terminal(id));
            state.billing = crate::BillingStatus::Available;
        })
        .unwrap();
    let owner = Owner::new(0);
    owner.state.lock().unwrap().finished = true;
    owner.stopped.send_replace(true);
    let (tx, mut records) = mpsc::channel(32);
    motor.subscribe_hosted_result(
        id,
        owner.clone(),
        u64::MAX,
        Audience::Attached { awaits_copy: false },
        tx,
    );
    let record = tokio::time::timeout(Duration::from_secs(1), records.recv())
        .await
        .expect("a stopped owner must not strand a new subscriber")
        .unwrap()
        .unwrap();
    assert!(matches!(record, StreamRecord::Terminal(t) if t.outcome == Outcome::Exit { code: 41 }));
    let (tx, mut records) = mpsc::channel(32);
    motor.subscribe_hosted_result(id, owner, 0, Audience::Attached { awaits_copy: false }, tx);
    let record = tokio::time::timeout(Duration::from_secs(1), records.recv())
        .await
        .expect("a stopped owner must answer a replay even when the host is gone")
        .unwrap();
    // This client has no account to ask the broker with, which says nothing about
    // the output.
    let error = record.unwrap_err().to_string();
    assert!(error.contains("hosted_account_not_found"), "{error}");
    assert!(error.contains("The output may still be there"), "{error}");
    motor.close().await;
}

#[tokio::test]
async fn audit_14d_drain_error_does_not_rearm_rewind() {
    let (_root, motor, id) = fixture();
    let owner = Owner::new(10);
    owner
        .state
        .lock()
        .unwrap()
        .subscriber_errors
        .insert(0, "subscriber cursor 0 exceeded the drain deadline".into());
    let (tx, mut records) = mpsc::channel(32);
    motor.subscribe_hosted_result(
        id,
        owner.clone(),
        0,
        Audience::Attached { awaits_copy: false },
        tx,
    );
    let error = tokio::time::timeout(Duration::from_secs(1), records.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("cursor 0"));
    assert!(owner.state.lock().unwrap().rewind.is_none());
    motor.close().await;
}

#[tokio::test]
async fn an_attach_during_the_copy_receives_only_the_record_that_ends_it() {
    let (_root, motor, id) = fixture();
    let wait = |elapsed| Progress::new(ProgressPhase::PlacementWait, elapsed, None).unwrap();
    for awaits_copy in [true, false] {
        let owner = Owner::new(0);
        let (tx, mut records) = mpsc::channel(32);
        motor.subscribe_hosted_result(id, owner.clone(), 0, Audience::Attached { awaits_copy }, tx);
        for record in [
            wait(1),
            wait(2).with_inputs_captured_at_ms(7),
            wait(3).with_inputs_captured_at_ms(7),
        ] {
            owner.publish(Ok(StreamRecord::Progress(record)));
        }
        owner.publish(Ok(output(0, 8)));
        if awaits_copy {
            let record = records.recv().await.unwrap().unwrap();
            assert!(
                matches!(&record, StreamRecord::Progress(p) if p.phase_elapsed_ms() == 2),
                "{record:?}"
            );
        }
        let record = records.recv().await.unwrap().unwrap();
        assert!(matches!(record, StreamRecord::Output(_)), "{record:?}");
    }
    motor.close().await;
}

#[tokio::test]
async fn audit_14e_oversized_newest_record_is_retained_and_delivered() {
    let (_root, motor, id) = fixture();
    let owner = Owner::new(0);
    let (tx, mut records) = mpsc::channel(32);
    motor.subscribe_hosted_result(
        id,
        owner.clone(),
        0,
        Audience::Attached { awaits_copy: false },
        tx,
    );
    owner.publish(Ok(output(0, 8)));
    assert!(
        matches!(records.recv().await.unwrap().unwrap(), StreamRecord::Output(o) if o.seq == 0)
    );
    let large = output(1, RING_BYTES);
    assert!(serde_json::to_vec(&large).unwrap().len() > RING_BYTES);
    owner.publish(Ok(large));
    assert_eq!(
        owner.state.lock().unwrap().ring.len(),
        1,
        "the newest record must never evict itself"
    );
    let record = tokio::time::timeout(Duration::from_secs(1), records.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(record, StreamRecord::Output(o) if o.seq == 1 && o.bytes.0.len() == RING_BYTES)
    );
    assert_eq!(owner.state.lock().unwrap().ring.len(), 1);
    motor.close().await;
}

#[test]
fn audit_02_ownerless_boat_auth_retirement_releases_registry_before_recovery() {
    // A blocked std mutex must not also block the test's timeout or runtime drop.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (finished, completion) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        let h = Harness::with_host(Behavior::RefuseAttach("auth"), "boat:audit").await;
        let root = cortexkit_test_support::ScratchDir::new("audit-boat-retirement-lock");
        let (motor, id) = detached(&h, &root).await;
        motor
            .storage
            .hosted_update(id, |state| state.retry_iat = Some(0))
            .unwrap();
        let result = motor.open_job_channel_at(id, u64::MAX, "test").await;
        assert!(matches!(result, Err(crate::hosted::Error::AttachAuth)));
        motor.close().await;
        let _ = finished.send(());
    });
    let result = completion.recv_timeout(Duration::from_secs(4));
    runtime.shutdown_timeout(Duration::from_millis(100));
    result.expect("ownerless auth retirement deadlocked on the owner registry");
}

#[tokio::test]
async fn audit_03_queued_old_transport_records_cannot_advance_rewind_cursor() {
    let owner = Owner::new(1_000);
    let (tx, mut records) = mpsc::channel(32);
    emit_follow_record(Some(&owner), &tx, output(1_000, 8))
        .await
        .unwrap();
    owner.state.lock().unwrap().rewind = Some(9);
    assert_eq!(owner.take_rewind(), Some(9));
    owner.publish(records.recv().await.unwrap());
    let (empty, cursor) = {
        let state = owner.state.lock().unwrap();
        (state.ring.is_empty(), state.cursor)
    };
    assert!(
        empty,
        "an old-generation queued record was published into the replay generation"
    );
    assert_eq!(cursor, 9);
    emit_follow_record(Some(&owner), &tx, output(9, 8))
        .await
        .unwrap();
    owner.publish(records.recv().await.unwrap());
    assert_eq!(owner.state.lock().unwrap().cursor, 10);
}

#[tokio::test]
async fn audit_03_ready_replay_batch_cannot_evict_before_subscriber_is_scheduled() {
    let (_root, motor, id) = fixture();
    let owner = motor.reserve_hosted_result(id, 0);
    let (mut caller, caller_tx, _) = motor.stream(id);
    motor.subscribe_hosted_result(
        id,
        owner.clone(),
        0,
        Audience::Attached { awaits_copy: false },
        caller_tx,
    );
    let (source, records) = mpsc::channel(32);
    for seq in 0..32 {
        emit_follow_record(Some(&owner), &source, output(seq, 32 * 1024))
            .await
            .unwrap();
    }
    let producer = tokio::spawn(std::future::pending::<()>());
    motor.collect_hosted_result(id, owner, source, records, producer);
    let record = tokio::time::timeout(Duration::from_secs(1), caller.records.recv())
        .await
        .expect(
            "a ready transport batch evicted the requested record before scheduling its subscriber",
        )
        .unwrap()
        .unwrap();
    assert!(matches!(record, StreamRecord::Output(output) if output.seq == 0));
    drop(caller);
    motor.close().await;
}

#[tokio::test]
async fn a_status_probe_cannot_claim_an_unsent_submission_before_its_owner() {
    let h = Harness::new(Behavior::Normal).await;
    let root = cortexkit_test_support::ScratchDir::new("status-before-run");
    let motor = test_motor(h.config(), &root, Arc::new(NoSsh(AtomicUsize::new(0)))).unwrap();
    let id = Uuid::now_v7();
    let submission = motor.submission(id);
    motor.storage.create(id, 60, None, None, false).unwrap();
    motor.storage.hosted_route(id, h.route.clone()).unwrap();
    assert!(motor.hosted_state(id).unwrap().run_proven_unsent());

    // A health probe picked this job before the submitter reserved its stream.
    // The runner treats an attach before Run as a permanent no-start decision.
    let reply = motor
        .hosted_result_status(id, crate::storage::now_ms())
        .await;
    assert!(
        h.requests.lock().unwrap().is_empty(),
        "probed the broker before Run"
    );
    assert!(!motor.hosted_results.lock().unwrap().contains_key(&id));
    assert!(reply.terminal.is_none());
    assert_eq!(reply.state, "unknown");

    let owner = motor.reserve_hosted_result(id, 0);
    owner.heartbeat(
        id,
        Some(12),
        Some(motor_protocol::QueueStatus {
            state: "queued".into(),
            waiting_on: Some("workspace owner".into()),
            blocker: None,
            jobs_ahead: None,
        }),
    );
    let reply = motor
        .hosted_result_status(id, crate::storage::now_ms())
        .await;
    assert_eq!(reply.state, "queued");
    assert_eq!(reply.queue_wait_ms, Some(12));
    assert!(h.requests.lock().unwrap().is_empty());
    motor.hosted_results.lock().unwrap().remove(&id);
    drop(submission);
    motor.close().await;
}

#[tokio::test]
async fn audit_14b_probe_terminals_clear_retry_and_pending_cancel() {
    let h = Harness::new(Behavior::StatusTerminalRetry).await;
    let root = cortexkit_test_support::ScratchDir::new("audit-probe-normalize");
    let (motor, id) = detached(&h, &root).await;
    motor.storage.cancel(id, true).unwrap();
    // Usage arrived first; the probed execution terminal completes the pair.
    motor
        .storage
        .hosted_update(id, |state| state.billing = crate::BillingStatus::Available)
        .unwrap();
    let owner = motor.reserve_hosted_result(id, u64::MAX);
    let reply = motor
        .probe_hosted_result(id, crate::hosted::now_s() * 1000, &owner)
        .await
        .unwrap();
    assert_eq!(reply.terminal.unwrap().retry_after_ms, None);
    assert!(!motor.pending(id));
    motor.hosted_results.lock().unwrap().remove(&id);
    motor.close().await;
}

#[tokio::test]
async fn audit_14b_probe_refusal_preserves_runner_reason_and_detail() {
    let h = Harness::new(Behavior::StatusTerminalRefused).await;
    let root = cortexkit_test_support::ScratchDir::new("audit-probe-refusal");
    let (motor, id) = detached(&h, &root).await;
    let owner = motor.reserve_hosted_result(id, u64::MAX);
    let reply = motor
        .probe_hosted_result(id, crate::hosted::now_s() * 1000, &owner)
        .await
        .unwrap();
    // A runner's request rejection is not evidence of a lease claims mismatch.
    // Callers need its typed code and original detail to diagnose the failure.
    let terminal = reply.terminal.unwrap();
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: motor_protocol::RefusalReason::RequestRejected,
        }
    );
    assert_eq!(terminal.refusal_detail.as_deref(), Some("foreign lease"));
    assert_eq!(terminal.retry_after_ms, None);
    assert_eq!(
        motor.hosted_state(id).unwrap().hosted_code.as_deref(),
        Some("request_rejected")
    );
    assert!(motor.hosted_state(id).unwrap().hosted_no_fallback);
    motor.hosted_results.lock().unwrap().remove(&id);
    motor.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_08_expired_successful_status_probe_still_collects_hosted_terminal() {
    let h = Harness::new(Behavior::StatusTerminal).await;
    h.run_gate.send_replace(false);
    let root = cortexkit_test_support::ScratchDir::new("audit-status-settlement");
    let (motor, id) = detached(&h, &root).await;
    let reply = motor.hosted_result_status(id, u64::MAX).await;
    assert_eq!(reply.terminal.unwrap().outcome, Outcome::Exit { code: 41 });
    h.run_gate.send_replace(true);
    settled(&motor, id).await;
    assert_eq!(
        motor.hosted_state(id).unwrap().billing,
        crate::BillingStatus::Available
    );
    assert!(h
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, Frame::Attach(_))));
    motor.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_10_restart_collects_missing_return_result_without_a_subscriber() {
    let h = Harness::new(Behavior::ReturnCapFailure).await;
    let root = cortexkit_test_support::ScratchDir::new("audit-return-recovery");
    let (motor, id) = detached(&h, &root).await;
    motor
        .storage
        .return_requested(id, vec!["artifact".into()])
        .unwrap();
    motor.resume_finishes().await;
    settled(&motor, id).await;
    assert!(
        motor.storage.job(id).unwrap().return_result.is_some(),
        "MAX recovery skipped the durable ReturnResult"
    );
    motor.close().await;
}

#[tokio::test]
async fn audit_12_cancel_intent_cannot_be_installed_after_durable_completion() {
    for outcome in [Outcome::Exit { code: 41 }, Outcome::OutcomeUnknown] {
        let (_root, motor, id) = fixture();
        motor.storage.cancel(id, true).unwrap();
        let mut terminal = real_terminal(id);
        terminal.outcome = outcome;
        motor.storage.hosted_terminal(id, terminal).unwrap();
        motor
            .storage
            .hosted_update(id, |state| {
                state.billing = crate::BillingStatus::Available;
                state.finish_done = true;
            })
            .unwrap();
        motor.storage.cancel(id, true).unwrap();
        assert!(!motor.pending(id), "completion must fence a late cancel intent and consume an older one in the same store update");
        motor.close().await;
    }
}

#[tokio::test]
async fn audit_12_unfinished_cancel_intent_survives_export_and_reopen() {
    let (root, motor, id) = fixture();
    let state = motor.hosted_state(id).unwrap();
    assert!(state.terminal.is_none());
    assert_eq!(state.billing, crate::BillingStatus::Pending);
    assert!(state.run_sent());
    assert!(!state.finish_done);
    assert!(state.reattach_deadline_s().unwrap() > crate::hosted::now_s());
    motor.storage.cancel(id, true).unwrap();
    assert!(motor.pending(id));
    motor.close().await;
    let exported: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("state.json")).unwrap()).unwrap();
    assert_eq!(exported["jobs"][id.to_string()]["pending_cancel"], true);
    let reopened = test_storage(&root).unwrap();
    assert!(reopened.job(id).unwrap().pending_cancel);
    assert!(reopened.job(id).unwrap().hosted.unwrap().terminal.is_none());
    reopened.shutdown().unwrap();
}

#[tokio::test]
async fn audit_12_hosted_terminal_before_runner_terminal_keeps_cancel_pending() {
    let (_root, motor, id) = fixture();
    motor.storage.cancel(id, true).unwrap();
    motor
        .storage
        .hosted_update(id, |state| state.billing = crate::BillingStatus::Available)
        .unwrap();
    motor.reserve_hosted_result(id, 0);
    let (tx, _records) = mpsc::channel(32);
    let (_wake, wake) = watch::channel(false);
    let _ = tokio::time::timeout(
        Duration::from_millis(50),
        motor.follow_inner(id, 0, None, &tx, wake),
    )
    .await;
    assert!(
        motor.pending(id),
        "HostedTerminal metadata consumed cancel before a real runner terminal was stored"
    );
    motor.hosted_results.lock().unwrap().remove(&id);
    motor.close().await;
}

#[tokio::test]
async fn audit_12_unknown_metadata_completion_does_not_end_unconfirmed_cancel_recovery() {
    let (_root, motor, id) = fixture();
    motor.storage.cancel(id, true).unwrap();
    motor
        .storage
        .hosted_update(id, |state| {
            state.terminal = Some(
                TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                    .with_refusal_detail("hosted_cancel_unconfirmed: no real terminal received"),
            );
            state.finish_done = true;
            state.billing = crate::BillingStatus::Available;
        })
        .unwrap();
    let owner = motor.reserve_hosted_result(id, u64::MAX);
    let (tx, _records) = mpsc::channel(32);
    let _ = tokio::time::timeout(
        Duration::from_millis(50),
        motor.recover_recorded_unknown(id, &owner, &tx),
    )
    .await;
    assert!(
        motor.pending(id),
        "metadata ended recovery without confirming cancel or storing a real terminal"
    );
    motor.hosted_results.lock().unwrap().remove(&id);
    motor.close().await;
}

#[tokio::test]
async fn audit_12_real_terminal_keeps_cancel_pending_until_settlement_is_recorded() {
    let (_root, motor, id) = fixture();
    motor.storage.cancel(id, true).unwrap();
    motor
        .persist_hosted_terminal(id, real_terminal(id))
        .unwrap();
    assert!(
        motor.pending(id),
        "a real terminal consumed cancel before billing or finish was settled"
    );
    motor
        .storage
        .hosted_update(id, |state| state.billing = crate::BillingStatus::Available)
        .unwrap();
    motor.storage.cancel(id, true).unwrap();
    assert!(!motor.pending(id));
    motor.close().await;
}

#[tokio::test]
async fn audit_12_shutdown_fallback_cannot_turn_missing_terminal_into_cancel_completion() {
    let (_root, motor, id) = fixture();
    motor.storage.cancel(id, true).unwrap();
    motor
        .storage
        .hosted_update(id, |state| state.billing = crate::BillingStatus::Available)
        .unwrap();
    motor.hosted_cleanup.shutdown.send_replace(true);
    let (tx, _records) = mpsc::channel(32);
    motor.finish_hosted(id, false, &tx).await.unwrap();
    assert!(motor.pending(id), "shutdown synthesized a detail-free unknown and consumed unconfirmed intent as if it came from the runner");
    assert!(!motor.hosted_state(id).unwrap().has_real_terminal());
    motor.close().await;
}

#[tokio::test]
async fn audit_12_actual_unknown_terminal_is_proof_independent_of_diagnostic_text() {
    let (_root, motor, id) = fixture();
    motor.storage.cancel(id, true).unwrap();
    motor
        .storage
        .hosted_update(id, |state| state.billing = crate::BillingStatus::Available)
        .unwrap();
    motor
        .storage
        .hosted_terminal(
            id,
            TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                .with_refusal_detail("runner supplied diagnostic"),
        )
        .unwrap();
    assert!(motor
        .storage
        .job(id)
        .unwrap()
        .terminal_observed_at_ms
        .is_some());
    assert!(!motor.pending(id), "an actually observed terminal with settled usage must not be rejected because it has diagnostic text");
    motor.close().await;
}

#[tokio::test]
async fn audit_13_expired_unknown_cancel_recovery_reaches_a_terminal_state() {
    let (_root, motor, id) = fixture();
    motor
        .storage
        .hosted_update(id, |state| {
            state.retry_iat = Some(0);
            state.broker_url = "http://127.0.0.1:1".into();
            state.terminal = Some(
                TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                    .with_refusal_detail("hosted_cancel_unconfirmed: connection lost"),
            );
        })
        .unwrap();
    motor.storage.cancel(id, true).unwrap();
    let owner = motor.reserve_hosted_result(id, u64::MAX);
    let (tx, _records) = mpsc::channel(32);
    assert!(tokio::time::timeout(
        Duration::from_secs(1),
        motor.recover_recorded_unknown(id, &owner, &tx)
    )
    .await
    .expect("expired unknown cancellation retried forever")
    .unwrap());
    assert!(motor.storage.job(id).unwrap().hosted_complete());
    motor.hosted_results.lock().unwrap().remove(&id);
    motor.close().await;
}

#[tokio::test]
async fn audit_13_legacy_max_or_missing_deadline_unknown_retires_at_mint_horizon() {
    for explicit_max in [true, false] {
        let (root, motor, template) = fixture();
        let config = motor.config.clone();
        let minted = crate::hosted::now_s().saturating_sub(49 * 60 * 60);
        let id = Uuid::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, minted, 0));
        motor.storage.create(id, 60, None, None, false).unwrap();
        let mut state = motor.hosted_state(template).unwrap();
        state.retry_iat = None;
        state.max_runtime_s = None;
        state.broker_url = "http://127.0.0.1:1".into();
        state.terminal = Some(TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0));
        motor.storage.hosted_route(id, state).unwrap();
        if explicit_max {
            motor.storage.health_deadline(id, None).unwrap();
        }
        motor.storage.cancel(id, true).unwrap();
        motor.close().await;
        let motor = test_motor(
            config,
            &root,
            Arc::new(crate::hosted::tests::harness::NoSsh(
                std::sync::atomic::AtomicUsize::new(0),
            )),
        )
        .unwrap();
        assert!(motor.pending(id));
        let owner = motor.reserve_hosted_result(id, u64::MAX);
        let (tx, _records) = mpsc::channel(32);
        assert!(tokio::time::timeout(
            Duration::from_secs(1),
            motor.recover_recorded_unknown(id, &owner, &tx)
        )
        .await
        .expect("legacy cancellation recovery ignored its finite mint horizon")
        .unwrap());
        assert!(!motor.pending(id));
        assert!(motor.storage.job(id).unwrap().hosted_complete());
        assert!(!motor.storage.unsettled_hosted().contains(&id));
        motor.hosted_results.lock().unwrap().remove(&id);
        motor.close().await;
    }
}

#[tokio::test]
async fn audit_13_undated_legacy_unknown_gets_one_durable_recovery_horizon() {
    let (root, motor, template) = fixture();
    let config = motor.config.clone();
    let id = Uuid::from_u128(1);
    assert!(id.get_timestamp().is_none());
    motor.storage.create(id, 60, None, None, false).unwrap();
    let mut state = motor.hosted_state(template).unwrap();
    state.retry_iat = None;
    state.max_runtime_s = None;
    state.terminal = Some(TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0));
    motor.storage.hosted_route(id, state).unwrap();
    motor.storage.health_deadline(id, None).unwrap();
    motor.storage.cancel(id, true).unwrap();
    let first = motor.hosted_result_deadline(id).unwrap();
    assert_ne!(
        first,
        u64::MAX,
        "a legacy ID without mint time left cancellation recovery unbounded"
    );
    let anchor = motor
        .storage
        .job(id)
        .unwrap()
        .terminal_observed_at_ms
        .unwrap();
    assert_eq!(first, anchor + 48 * 60 * 60 * 1000);
    motor.close().await;
    let motor = test_motor(
        config,
        &root,
        Arc::new(crate::hosted::tests::harness::NoSsh(
            std::sync::atomic::AtomicUsize::new(0),
        )),
    )
    .unwrap();
    assert!(motor.pending(id));
    assert!(!motor.hosted_state(id).unwrap().has_real_terminal());
    assert_eq!(
        motor.hosted_result_deadline(id).unwrap(),
        first,
        "restart renewed the legacy recovery horizon"
    );
    motor.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_14a_pending_settlement_attach_preserves_requested_output_cursor() {
    let h = Harness::new(Behavior::OwnerReplay).await;
    h.run_gate.send_replace(false);
    let root = cortexkit_test_support::ScratchDir::new("audit-pending-attach-cursor");
    h.timeline.mark("detached starting");
    let (motor, id) = detached(&h, &root).await;
    h.timeline.mark("detached ready");
    motor
        .storage
        .hosted_update(id, |state| state.terminal = Some(real_terminal(id)))
        .unwrap();
    h.timeline.mark("attach starting");
    let mut caller = motor
        .attach(motor_protocol::AttachRequest::new(id, 9))
        .unwrap();
    h.timeline.mark(format!(
        "attach subscribed {}",
        motor.hosted_result_snapshot_for_test(id)
    ));
    let record = tokio::time::timeout(Duration::from_secs(2), caller.records.recv())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "pending-settlement attach discarded its replay cursor; {}; timeline={}",
                motor.hosted_result_snapshot_for_test(id),
                h.timeline.snapshot()
            )
        })
        .unwrap()
        .unwrap();
    h.timeline.mark(format!(
        "caller output received {}",
        motor.hosted_result_snapshot_for_test(id)
    ));
    eprintln!("pending attach timeline={}", h.timeline.snapshot());
    assert!(matches!(record, StreamRecord::Output(o) if o.seq == 9));
    drop(caller);
    h.run_gate.send_replace(true);
    settled(&motor, id).await;
    motor.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_14c_status_during_shutdown_cannot_wait_for_an_unelected_owner() {
    let (_root, motor, id) = fixture();
    motor.hosted_cleanup.shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), motor.job_status(id))
        .await
        .expect("status hung after shutdown")
        .unwrap();
    motor.close().await;
}

#[tokio::test]
async fn audit_04_broker_refusal_preserves_a_real_terminal_without_cancelling() {
    let h = Harness::new(Behavior::BrokerRefuseAttach).await;
    let root = cortexkit_test_support::ScratchDir::new("audit-broker-refused-terminal");
    let (motor, id) = detached(&h, &root).await;
    motor
        .storage
        .hosted_update(id, |state| state.terminal = Some(real_terminal(id)))
        .unwrap();
    let owner = motor.reserve_hosted_result(id, u64::MAX);
    let (tx, mut records) = mpsc::channel(32);
    motor
        .follow(id, u64::MAX, None, &tx, owner.wake.subscribe())
        .await
        .unwrap();
    assert!(
        matches!(records.recv().await.unwrap().unwrap(), StreamRecord::Terminal(t) if t.outcome == Outcome::Exit { code: 41 })
    );
    assert_eq!(
        motor.hosted_state(id).unwrap().terminal.unwrap().outcome,
        Outcome::Exit { code: 41 }
    );
    assert!(!h
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, Frame::Cancel(_))));
    motor.hosted_results.lock().unwrap().remove(&id);
    motor.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_11_shared_cancel_watch_cannot_block_result_collection_forever() {
    let h = Harness::new(Behavior::Normal).await;
    let root = cortexkit_test_support::ScratchDir::new("audit-held-cancel-watch");
    let (motor, id) = detached(&h, &root).await;
    let (_held, delivery) = watch::channel(None);
    motor.hosted_cancels.lock().unwrap().insert(id, delivery);
    let owner = motor.ensure_hosted_result(id, None);
    let mut stopped = owner.stopped.subscribe();
    tokio::time::timeout(Duration::from_secs(7), stopped.wait_for(|done| *done))
        .await
        .expect("a held cancel watch prevented collection")
        .unwrap();
    assert_eq!(
        motor.hosted_state(id).unwrap().terminal.unwrap().outcome,
        Outcome::Exit { code: 23 }
    );
    motor.close().await;
}

struct SilentStatus;

struct TerminalBeforeUsage(tokio::sync::watch::Receiver<bool>);
impl crate::Connector for TerminalBeforeUsage {
    fn connect(
        &self,
        id: Uuid,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = io::Result<Box<dyn crate::transport::Duplex>>>
                + Send
                + '_,
        >,
    > {
        let mut release = self.0.clone();
        Box::pin(async move {
            let (client, mut server) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                let _ = motor_protocol::read_frame_async(&mut server).await;
                motor_protocol::write_frame_async(
                    &mut server,
                    &Frame::Hello {
                        protocol_version: motor_protocol::PROTOCOL_VERSION,
                        started: true,
                        gate_jobs: true,
                        platforms: vec!["linux".into()],
                        default_branch_tip: false,
                        return_paths: false,
                        return_chunked_max_bytes: None,
                        job_vm_memory_mib: None,
                        return_chunked: false,
                        queue_move: false,
                        sibling_paths: false,
                        dependency_deltas: false,
                        payload_records: false,
                    },
                )
                .await
                .unwrap();
                motor_protocol::write_frame_async(&mut server, &Frame::Terminal(real_terminal(id)))
                    .await
                    .unwrap();
                // A subsequent frame makes the terminal handler's completion
                // observable while the usage record remains withheld.
                motor_protocol::write_frame_async(
                    &mut server,
                    &Frame::Output(motor_protocol::Output::new(
                        1,
                        motor_protocol::OutputStream::Stdout,
                        motor_protocol::BytePayload(b"barrier".to_vec()),
                    )),
                )
                .await
                .unwrap();
                release.wait_for(|ready| *ready).await.unwrap();
                let _ = motor_protocol::write_frame_async(
                    &mut server,
                    &Frame::HostedTerminal(motor_protocol::HostedTerminal {
                        job_id: id,
                        placement: "first_party/first-party-audit".into(),
                        billed_vcpu_ms: 1,
                        max_runtime_s: 60,
                    }),
                )
                .await;
            });
            Ok(Box::new(client) as Box<dyn crate::transport::Duplex>)
        })
    }
}

#[tokio::test]
async fn audit_12_streamed_terminal_waits_for_usage_before_consuming_cancel() {
    let (_root, motor, id) = fixture();
    motor.storage.cancel(id, true).unwrap();
    let (release, ready) = tokio::sync::watch::channel(false);
    let channel = Channel::open(&TerminalBeforeUsage(ready), id, HandshakeContext::TEST)
        .await
        .unwrap();
    let (tx, mut records) = mpsc::channel(32);
    let follower = {
        let motor = motor.clone();
        tokio::spawn(async move {
            motor
                .follow(id, 0, Some(channel), &tx, watch::channel(false).1)
                .await
        })
    };
    let record = tokio::time::timeout(Duration::from_secs(3), records.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(record, StreamRecord::Output(_)));
    assert!(
        motor.pending(id),
        "the streamed terminal consumed cancel before the withheld usage record arrived"
    );
    release.send_replace(true);
    follower.await.unwrap().unwrap();
    assert!(!motor.pending(id));
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn first_party_result_is_published_while_same_owner_collects_late_usage() {
    let (_root, motor, id) = fixture();
    let (release, ready) = tokio::sync::watch::channel(false);
    let channel = Channel::open(&TerminalBeforeUsage(ready), id, HandshakeContext::TEST)
        .await
        .unwrap();
    let owner = motor.reserve_hosted_result(id, 0);
    let (mut caller, caller_tx, _) = motor.stream(id);
    motor.subscribe_hosted_result(
        id,
        owner.clone(),
        0,
        Audience::Attached { awaits_copy: false },
        caller_tx,
    );
    let (tx, records) = mpsc::channel(32);
    let producer = {
        let motor = motor.clone();
        let owner = owner.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            motor
                .follow(id, 0, Some(channel), &tx, owner.wake.subscribe())
                .await
                .unwrap();
        })
    };
    motor.collect_hosted_result(id, owner.clone(), tx, records, producer);
    let terminal = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if let StreamRecord::Terminal(terminal) = caller.records.recv().await.unwrap().unwrap()
            {
                break terminal;
            }
        }
    })
    .await
    .expect("real terminal publication must not wait for billing");
    assert_eq!(terminal, real_terminal(id));
    assert_eq!(
        motor.hosted_state(id).unwrap().billing,
        crate::BillingStatus::Pending
    );
    assert!(!*owner.stopped.borrow());
    assert!(
        owner.state.lock().unwrap().live,
        "publication must retain the live usage connection"
    );
    drop(caller);
    release.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), owner.wait_stopped())
        .await
        .unwrap();
    assert_eq!(
        motor.hosted_state(id).unwrap().billing,
        crate::BillingStatus::Available
    );
    assert_eq!(motor.hosted_state(id).unwrap().billed_vcpu_ms, Some(1));
    motor.close().await;
}

#[tokio::test]
async fn late_cancel_ack_cannot_replace_an_already_observed_exit_finish() {
    let (_root, motor, id) = fixture();
    motor
        .storage
        .hosted_update(id, |state| {
            state.placement.as_mut().unwrap().host = "boat:test".into();
        })
        .unwrap();
    motor
        .persist_hosted_terminal(id, real_terminal(id))
        .unwrap();
    motor
        .storage
        .cancel_acknowledged_with_owner(id, true)
        .unwrap();
    let state = motor.hosted_state(id).unwrap();
    assert_eq!(state.terminal.unwrap(), real_terminal(id));
    assert!(
        state.pending_finish.is_none(),
        "a late acknowledgment must not install a cancelled finish over the real exit"
    );
    motor.close().await;
}

#[tokio::test]
async fn cancel_timeout_finish_cannot_overwrite_a_concurrent_runner_terminal() {
    assert_cancel_timeout_finish_preserves_observed_terminal(false).await;
}

#[tokio::test]
async fn cancel_timeout_finish_cannot_overwrite_an_observed_unknown_terminal() {
    assert_cancel_timeout_finish_preserves_observed_terminal(true).await;
}

#[tokio::test]
async fn late_runner_terminal_cannot_replace_a_different_observed_unknown() {
    let (_root, motor, id) = fixture();
    let unknown = TerminalRecord::new(id, Outcome::OutcomeUnknown, 125, 0, 0)
        .with_ran(Ran::Remote)
        .with_refusal_detail("runner could not recover the execution outcome");
    motor.persist_hosted_terminal(id, unknown.clone()).unwrap();
    motor
        .persist_hosted_terminal(id, real_terminal(id))
        .unwrap();
    assert_eq!(motor.hosted_state(id).unwrap().terminal, Some(unknown));
    assert!(motor.hosted_state(id).unwrap().observed_unknown_terminal);
    motor
        .storage
        .hosted_update(id, |state| state.billing = crate::BillingStatus::Available)
        .unwrap();
    motor.close().await;
}

async fn assert_cancel_timeout_finish_preserves_observed_terminal(unknown: bool) {
    let (_root, motor, id) = fixture();
    motor
        .storage
        .cancel_acknowledged_with_owner(id, true)
        .unwrap();
    motor.storage.cancel_terminal_wait_expired(id).unwrap();
    motor
        .storage
        .hosted_update(id, |state| {
            state.finish_done = true;
            state.billing = crate::BillingStatus::Available;
            state.billed_vcpu_ms = Some(250);
        })
        .unwrap();
    let mut terminal = real_terminal(id);
    terminal.outcome = Outcome::Exit { code: 143 };
    terminal.killed = Some(motor_protocol::Killed::Cancel);
    terminal.wall_ms = 389_320;
    if unknown {
        terminal.outcome = Outcome::OutcomeUnknown;
        terminal.refusal_detail = Some("runner could not recover the execution outcome".into());
        terminal.killed = None;
    }
    let (tx, mut records) = mpsc::channel(32);
    {
        let finish_lock = motor.storage.lock_finish(id).await;
        let finish = motor.finish_hosted(id, false, &tx);
        tokio::pin!(finish);
        // Hold settlement after the timeout captured its unknown summary, so a
        // runner terminal can be persisted before that older finish resumes.
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(finish.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        motor.persist_hosted_terminal(id, terminal.clone()).unwrap();
        assert_eq!(
            motor.hosted_state(id).unwrap().terminal,
            Some(terminal.clone())
        );
        drop(finish_lock);
        finish.await.unwrap();
    }
    assert_eq!(
        motor.hosted_state(id).unwrap().terminal,
        Some(terminal.clone())
    );
    assert_eq!(
        records.recv().await.unwrap().unwrap(),
        StreamRecord::Terminal(terminal)
    );
    let state = motor.hosted_state(id).unwrap();
    assert!(state.finish_done);
    assert_eq!(state.billed_vcpu_ms, Some(250));
    assert_eq!(state.observed_unknown_terminal, unknown);
    motor.close().await;
}

async fn assert_status_and_attach_terminal(motor: &Motor, id: Uuid, terminal: &TerminalRecord) {
    assert_eq!(
        motor.job_status(id).await.unwrap().terminal.as_ref(),
        Some(terminal)
    );
    for from_seq in [0, 7, u64::MAX] {
        let mut stream = motor.attach(AttachRequest::new(id, from_seq)).unwrap();
        assert_eq!(
            stream.records.recv().await.unwrap().unwrap(),
            StreamRecord::Terminal(terminal.clone())
        );
        assert!(stream.records.recv().await.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn late_cancel_terminal_survives_timeout_status_attach_and_journal_reopen() {
    let (root, motor, id) = fixture();
    let channel = Channel::open(&SilentStatus, id, HandshakeContext::TEST)
        .await
        .unwrap();
    channel.send(Frame::JobStatus { job_id: id }).await.unwrap();
    motor
        .storage
        .cancel_acknowledged_with_owner(id, true)
        .unwrap();
    let (tx, mut records) = mpsc::channel(32);
    {
        let follow = motor.follow(id, 0, Some(channel), &tx, watch::channel(false).1);
        tokio::pin!(follow);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(follow.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        tokio::time::advance(Duration::from_secs(29)).await;
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(follow.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(
            records.try_recv().is_err(),
            "the wait must not end before 30 seconds"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        follow.await.unwrap();
    }
    let StreamRecord::Terminal(placeholder) = records.recv().await.unwrap().unwrap() else {
        panic!("cancel timeout must emit a terminal");
    };
    assert_eq!(placeholder.outcome, Outcome::OutcomeUnknown);
    assert_eq!(
        placeholder.refusal_detail.as_deref(),
        Some(crate::hosted::CANCEL_ACKNOWLEDGED)
    );
    motor
        .storage
        .hosted_update(id, |state| state.billing = crate::BillingStatus::Available)
        .unwrap();
    assert_status_and_attach_terminal(&motor, id, &placeholder).await;
    assert!(crate::storage::history::tests::records(&root).is_empty());

    let mut terminal = real_terminal(id);
    terminal.outcome = Outcome::Exit { code: 143 };
    terminal.killed = Some(motor_protocol::Killed::Cancel);
    terminal.wall_ms = 389_320;
    // The first stream has ended. A later runner/status observation uses this
    // same persistence entry point, without emitting another terminal there.
    motor
        .persist_hosted_terminal_with_sequence(id, terminal.clone(), Some(0))
        .unwrap();
    assert!(records.try_recv().is_err());
    assert_status_and_attach_terminal(&motor, id, &terminal).await;
    let rows = crate::storage::history::tests::records(&root);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["outcome"],
        serde_json::json!({"type":"exit","code":143})
    );

    let crash = cortexkit_test_support::ScratchDir::new("late-cancel-terminal-crash");
    for entry in std::fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "state.json" || name.to_string_lossy().starts_with("journal-") {
            std::fs::copy(entry.path(), crash.join(name)).unwrap();
        }
    }
    assert!(
        !std::fs::read_to_string(crash.join("state.json"))
            .unwrap()
            .contains(&id.to_string()),
        "recovery must replay the journal rather than a shutdown checkpoint"
    );
    let recovered = test_motor(
        motor.config.clone(),
        &crash,
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    assert_status_and_attach_terminal(&recovered, id, &terminal).await;
    recovered.close().await;
    motor.close().await;
}

impl crate::Connector for SilentStatus {
    fn connect(
        &self,
        _: Uuid,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = io::Result<Box<dyn crate::transport::Duplex>>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async {
            let (client, mut server) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                let _ = motor_protocol::read_frame_async(&mut server).await;
                motor_protocol::write_frame_async(
                    &mut server,
                    &Frame::Hello {
                        protocol_version: motor_protocol::PROTOCOL_VERSION,
                        started: true,
                        gate_jobs: true,
                        platforms: vec!["linux".into()],
                        default_branch_tip: false,
                        return_paths: false,
                        return_chunked_max_bytes: None,
                        job_vm_memory_mib: None,
                        return_chunked: false,
                        queue_move: false,
                        sibling_paths: false,
                        dependency_deltas: false,
                        payload_records: false,
                    },
                )
                .await
                .unwrap();
                assert!(matches!(
                    motor_protocol::read_frame_async(&mut server).await.unwrap(),
                    Some(Frame::JobStatus { .. })
                ));
                let _keep_open = server;
                std::future::pending::<()>().await;
            });
            Ok(Box::new(client) as Box<dyn crate::transport::Duplex>)
        })
    }
}

#[tokio::test]
async fn audit_14c_explicit_status_times_out_a_silent_runner() {
    let root = cortexkit_test_support::ScratchDir::new("audit-silent-status");
    let motor = test_motor(
        crate::Config {
            runner_instance: "test".into(),
            ..crate::Config::default()
        },
        &root,
        Arc::new(SilentStatus),
    )
    .unwrap();
    let id = Uuid::now_v7();
    motor
        .storage
        .create(id, 60, None, Some("test".into()), false)
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(7), motor.job_status(id))
        .await
        .expect("explicit status waited forever for the runner");
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    motor.close().await;
}
