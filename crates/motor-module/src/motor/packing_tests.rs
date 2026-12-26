use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
    tests::harness::{Behavior, Harness, NoSsh},
};
use crate::hosted_salt::tests::{direct_motor, motor as test_motor};
use crate::motor::pinned_routing_tests::{until, DirectPeer};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn a_job_waits_for_its_turn_to_pack_and_a_cancel_ends_the_wait() {
    for cancelled in [false, true] {
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        // Two other jobs are packing.
        let mut busy = Some(motor.packing.occupy());
        let stream = motor.run(Harness::request(&repo)).unwrap();
        let id = stream.job_id;
        until("a job that waits for its turn", || {
            motor.packing.waits.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        if cancelled {
            stream.cancel().unwrap();
        } else {
            busy.take();
        }
        let (_, terminal) = tokio::time::timeout(Duration::from_secs(20), records(stream))
            .await
            .expect("the wait for a turn must end");
        if cancelled {
            assert_eq!(terminal.outcome, Outcome::Cancelled, "{terminal:?}");
            assert_eq!(terminal.ran, Some(Ran::None));
        } else {
            assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        }
        assert_eq!(h.runs.load(Ordering::SeqCst), usize::from(!cancelled));
        assert_eq!(terminal.job_id, id);
        drop(busy);
        motor.close().await;
    }
}

/// A job for a directly configured server, which waits for its turn to pack.
async fn waiting_direct_job(scratch: &Path, repo: &Path) -> (Motor, JobStream) {
    // The server says that it has every commit, so only a change needs packing.
    std::fs::write(repo.join("changed.txt"), "new").unwrap();
    let motor = direct_motor(
        Config {
            runner_instance: "test".into(),
            ..Config::default()
        },
        &scratch.join("state"),
        Arc::new(DirectPeer(AtomicUsize::new(0))),
    )
    .unwrap();
    let busy = motor.packing.occupy();
    let stream = motor.run(Harness::request(repo)).unwrap();
    until("a direct job that waits for its turn", || {
        motor.packing.waits.load(Ordering::SeqCst) == 1
    })
    .await;
    // The other jobs go on packing for as long as this one waits.
    busy.forget();
    (motor, stream)
}

#[tokio::test]
async fn a_cancel_ends_a_direct_job_that_waits_to_pack_as_cancelled() {
    let (scratch, repo) = committed_repo();
    let (motor, stream) = waiting_direct_job(&scratch.0, &repo).await;
    let id = stream.job_id;
    stream.cancel().unwrap();
    let (_, terminal) = tokio::time::timeout(Duration::from_secs(20), records(stream))
        .await
        .expect("the cancel must end the wait");
    assert_eq!(terminal.outcome, Outcome::Cancelled, "{terminal:?}");
    assert_eq!(terminal.ran, Some(Ran::None));
    // Nobody is owed the cancel any more, so the record can go after its time.
    assert!(!motor.storage.pending_cancel(id));
    motor.close().await;
}

#[tokio::test]
async fn a_stop_stores_no_result_for_a_direct_job_that_waits_to_pack() {
    let (scratch, repo) = committed_repo();
    let (motor, mut stream) = waiting_direct_job(&scratch.0, &repo).await;
    motor.hosted_cleanup.shutdown.send_replace(true);
    let record = tokio::time::timeout(Duration::from_secs(20), stream.records.recv())
        .await
        .expect("the stop must end the wait")
        .unwrap();
    assert!(record.is_err(), "{record:?}");
    let job = motor.storage.job(stream.job_id).unwrap();
    assert!(job.local_terminal.is_none(), "{:?}", job.local_terminal);
    drop(stream);
    motor.close().await;
}

#[tokio::test]
async fn a_job_that_waited_to_pack_runs_after_a_restart() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let state = scratch.0.join("state");
    let open = || test_motor(h.config(), &state, Arc::new(NoSsh(AtomicUsize::new(0)))).unwrap();
    let motor = open();
    let busy = motor.packing.occupy();
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    until("a job that waits for its turn", || {
        motor.packing.waits.load(Ordering::SeqCst) == 1
    })
    .await;
    drop(stream);
    motor.close().await;
    drop(busy);
    let motor = open();
    motor.resume_finishes().await;
    let (_, terminal) = records(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    motor.close().await;
}
