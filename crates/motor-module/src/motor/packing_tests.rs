use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
    tests::harness::{Behavior, Harness, NoSsh},
};
use crate::hosted_salt::tests::motor as test_motor;
use crate::motor::pinned_routing_tests::until;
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
