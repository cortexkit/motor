use super::*;
use crate::hosted::{
    boat_tests::committed_repo,
    tests::harness::{Behavior, Harness, NoSsh},
};
use crate::hosted_salt::tests::motor as test_motor;
use crate::motor::pinned_routing_tests::{lease_bodies, until, HeldClock};
use crate::storage::inputs_captured::InputsCaptured;
use std::sync::atomic::AtomicUsize;

async fn next(stream: &mut JobStream) -> StreamRecord {
    tokio::time::timeout(Duration::from_secs(30), stream.records.recv())
        .await
        .expect("timed out waiting for a job record")
        .expect("the stream ended without a terminal")
        .unwrap()
}

/// Every record from here to the terminal.
async fn rest(mut stream: JobStream) -> Vec<StreamRecord> {
    let mut records = Vec::new();
    loop {
        records.push(next(&mut stream).await);
        if matches!(records.last(), Some(StreamRecord::Terminal(_))) {
            return records;
        }
    }
}

async fn copied_at(stream: &mut JobStream) -> u64 {
    loop {
        if let StreamRecord::Progress(progress) = next(stream).await {
            if let Some(at_ms) = progress.inputs_captured_at_ms() {
                return at_ms;
            }
        }
    }
}

/// The copy time of each progress record, in order.
fn times(records: &[StreamRecord]) -> Vec<Option<u64>> {
    records
        .iter()
        .filter_map(|record| match record {
            StreamRecord::Progress(progress) => Some(progress.inputs_captured_at_ms()),
            _ => None,
        })
        .collect()
}

fn open(h: &Harness, root: &Path) -> Motor {
    test_motor(h.config(), root, Arc::new(NoSsh(AtomicUsize::new(0)))).unwrap()
}

#[tokio::test(start_paused = true)]
async fn the_copy_is_announced_before_timed_progress_and_repeated_on_every_later_record() {
    let _clock = HeldClock::new();
    let id = Uuid::now_v7();
    let reporter = progress::Reporter::new(true, 4).with_job_id(id);
    let (events, receive) = mpsc::channel(8);
    let (tx, mut rx) = mpsc::channel(8);
    let (finish, done) = tokio::sync::oneshot::channel::<()>();
    let forwarding = reporter.clone();
    let task = tokio::spawn(async move {
        forwarding
            .forward(async { done.await.map_err(io::Error::other) }, receive, &tx)
            .await
            .unwrap();
    });
    let mut progress = async || match rx.recv().await.unwrap().unwrap() {
        StreamRecord::Progress(progress) => progress,
        other => panic!("expected progress, got {other:?}"),
    };
    tokio::task::yield_now().await;
    let started = tokio::time::Instant::now();
    reporter.phase(ProgressPhase::PlacementWait);
    reporter.inputs_captured(7);
    let announced = progress().await;
    assert_eq!(announced.inputs_captured_at_ms(), Some(7));
    assert_eq!(announced.job_id(), Some(id));
    assert_eq!(
        started.elapsed(),
        Duration::ZERO,
        "the record must not wait for the first timed one"
    );
    // It is extra, so the timed records keep their own schedule.
    for elapsed in [2, 12, 22] {
        tokio::time::advance(started + Duration::from_secs(elapsed) - tokio::time::Instant::now())
            .await;
        let timed = progress().await;
        assert_eq!(timed.phase_elapsed_ms(), elapsed * 1000);
        assert_eq!(timed.inputs_captured_at_ms(), Some(7));
    }
    // A record made from the runner's own queue report carries it as well,
    // although the runner never heard of the time.
    events
        .send(Ok(StreamRecord::Accepted(Accepted::new(id, 0))))
        .await
        .unwrap();
    reporter.queue_status(&QueueStatus {
        state: "queued".into(),
        waiting_on: Some("memory".into()),
        blocker: None,
        jobs_ahead: Some(2),
    });
    assert!(matches!(
        rx.recv().await.unwrap().unwrap(),
        StreamRecord::Accepted(_)
    ));
    let StreamRecord::Progress(queued) = rx.recv().await.unwrap().unwrap() else {
        panic!("expected queue progress");
    };
    assert_eq!(queued.phase(), &ProgressPhase::QueueWait);
    assert_eq!(queued.jobs_ahead(), Some(2));
    assert_eq!(queued.inputs_captured_at_ms(), Some(7));
    finish.send(()).unwrap();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_copy_finished_with_the_submission_still_goes_out_before_its_result() {
    let _clock = HeldClock::new();
    let id = Uuid::now_v7();
    let reporter = progress::Reporter::new(true, 4).with_job_id(id);
    let (events, receive) = mpsc::channel(8);
    let (tx, mut rx) = mpsc::channel(8);
    reporter
        .forward(
            async {
                reporter.inputs_captured(7);
                events
                    .send(Ok(StreamRecord::Accepted(Accepted::new(id, 0))))
                    .await
                    .map_err(io::Error::other)
            },
            receive,
            &tx,
        )
        .await
        .unwrap();
    assert!(
        matches!(rx.recv().await, Some(Ok(StreamRecord::Progress(p))) if p.inputs_captured_at_ms() == Some(7))
    );
    assert!(matches!(
        rx.recv().await,
        Some(Ok(StreamRecord::Accepted(_)))
    ));
}

#[tokio::test]
async fn an_attach_after_a_restart_starts_with_the_stored_time() {
    for (opted_in, stored) in [(true, true), (false, true), (true, false)] {
        let h = Harness::new(Behavior::CompleteRun).await;
        h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error":"no_capacity"}),
            "30",
        ));
        let (scratch, repo) = committed_repo();
        let root = scratch.0.join("state");
        let before = open(&h, &root);
        let mut stream = before
            .run(Harness::request(&repo).with_progress(opted_in))
            .unwrap();
        let id = stream.job_id;
        if opted_in {
            let announced = copied_at(&mut stream).await;
            assert_eq!(before.storage.inputs_captured(id).unwrap().at_ms, announced);
        }
        until("the first lease request", || lease_bodies(&h).len() == 1).await;
        let at_ms = before.storage.inputs_captured(id).unwrap().at_ms;
        if !stored {
            // A record written before ck-motor kept the time.
            before.storage.clear_inputs_captured(id).unwrap();
        }
        drop(stream);
        before.close().await;

        let after = open(&h, &root);
        after.resume_finishes().await;
        let records = rest(after.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert!(
            matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::Exit { code: 23 }),
            "{records:?}"
        );
        let times = times(&records);
        match (opted_in, stored) {
            (true, true) => {
                assert!(
                    matches!(&records[0], StreamRecord::Progress(p) if p.job_id() == Some(id)),
                    "{records:?}"
                );
                assert!(!times.is_empty() && times.iter().all(|time| *time == Some(at_ms)));
            }
            (true, false) => assert!(times.iter().all(Option::is_none), "{records:?}"),
            (false, _) => assert!(times.is_empty(), "{records:?}"),
        }
        after.close().await;
    }
}

#[tokio::test]
async fn a_failed_copy_never_gets_a_time_and_drops_an_earlier_one() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let config = Config {
        inject_snapshot_failure: true,
        ..h.config()
    };
    let motor = test_motor(
        config,
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let request = Harness::request(&repo).with_progress(true);
    let stream = motor.run(request.clone()).unwrap();
    let id = stream.job_id;
    let records = rest(stream).await;
    assert!(
        matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::RefusedBeforeStart { reason: RefusalReason::SnapshotFailed }),
        "{records:?}"
    );
    assert!(
        times(&records).iter().all(Option::is_none),
        "a failed copy must not free the folder: {records:?}"
    );
    assert_eq!(motor.storage.inputs_captured(id), None);

    let id = Uuid::now_v7();
    motor.storage.create(id, 60, None, None, false).unwrap();
    motor
        .storage
        .save_snapshot(
            id,
            serde_json::Value::Null,
            Some(InputsCaptured {
                at_ms: 7,
                progress: true,
            }),
        )
        .unwrap();
    let (tx, _records) = mpsc::channel(8);
    let reporter = progress::Reporter::new(true, 2);
    let copied = motor
        .capture_for_run(id, &request, &tx, &reporter)
        .await
        .unwrap();
    assert!(copied.is_none());
    assert_eq!(motor.storage.inputs_captured(id), None);
    motor.close().await;
}

#[tokio::test]
async fn a_keyed_resubmission_learns_of_the_copy_right_after_its_acceptance() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_reply_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let motor = open(&h, &scratch.0.join("state"));
    let request = Harness::request(&repo)
        .with_submission_key("caller:copied-0001")
        .with_progress(true);
    let submit = |request: RunRequest| motor.submit_agent(request, None, "reserved:aft");
    let mut original = submit(request.clone()).await.unwrap();
    let id = original.job_id;
    let at_ms = copied_at(&mut original).await;
    // Both join while the job still waits for a server.
    let (mut opted_in, mut opted_out) = (
        Box::pin(submit(request.clone())),
        Box::pin(submit(request.with_progress(false))),
    );
    for resubmission in [&mut opted_in, &mut opted_out] {
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(resubmission.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    h.lease_reply_gate.send_replace(true);
    let (opted_in, opted_out) = tokio::join!(opted_in, opted_out);
    let records = rest(opted_in.unwrap()).await;
    assert!(
        matches!(&records[..2], [StreamRecord::Accepted(a), StreamRecord::Progress(p)]
            if a.attached && a.job_id == id
                && p.job_id() == Some(id) && p.inputs_captured_at_ms() == Some(at_ms)),
        "{records:?}"
    );
    assert_eq!(times(&records), [Some(at_ms)]);
    let records = rest(opted_out.unwrap()).await;
    assert!(times(&records).is_empty(), "{records:?}");
    rest(original).await;
    motor.close().await;
}
