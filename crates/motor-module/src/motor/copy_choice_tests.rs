//! A build that waits for a server asks for another copy of its checkout once
//! that copy is free.
use super::pinned_routing_tests::{lease_bodies, request, terminal_without_more_time, HeldClock};
use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
    tests::harness::{Behavior, Harness, NoSsh},
};
use crate::hosted_salt::tests::motor as test_motor;
use crate::storage::checkout_copies::{tests::lease_body, workspace_hashes, Hashes};
use std::sync::atomic::AtomicUsize;

async fn hashes(motor: &Motor, checkout: &Path) -> Hashes {
    let salt = motor.storage.hosted_salt.get().await.unwrap();
    let path = crate::local_files::canonicalize(checkout).unwrap();
    workspace_hashes(&salt, &CALLER.wire_path(path.to_str().unwrap()).unwrap())
}

/// Records four builds of the checkout, each running on a copy of its own.
fn run_on_every_copy(motor: &Motor, checkout: &Path, hashes: &Hashes) -> [Uuid; 4] {
    std::array::from_fn(|_| {
        let id = Uuid::now_v7();
        motor.storage.create(id, 30, None, None, false).unwrap();
        motor
            .storage
            .hosted_route(id, crate::HostedJobState::new(&motor.config))
            .unwrap();
        let key = checkout.to_str().unwrap();
        motor
            .storage
            .assign_checkout_copy(id, key, hashes, &mut lease_body(id))
            .unwrap();
        motor
            .storage
            .hosted_update(id, |route| {
                route.lease_attempted = true;
                route.placement = Some(motor_lease::Placement {
                    host: "test-host".into(),
                    vm: None,
                });
            })
            .unwrap();
        id
    })
}

fn end(motor: &Motor, id: Uuid) {
    let ended = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0);
    motor.storage.local_terminal(ended).unwrap();
}

async fn replies(waits: &crate::logging::Captured, count: usize) {
    super::pinned_routing_tests::until("the broker's answer", || {
        waits.text().matches("hosted broker retry wait").count() == count
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_fifth_build_takes_the_copy_that_becomes_free_first() {
    takes_freed_copy(serde_json::json!({"error":"no_capacity", "reason":"workspace_busy"})).await;
}

#[tokio::test(start_paused = true)]
async fn a_capacity_retry_can_change_booking_but_keeps_its_queue_key() {
    takes_freed_copy(serde_json::json!({"error":"no_capacity"})).await;
}

async fn takes_freed_copy(refusal: serde_json::Value) {
    let plain = refusal.get("reason").is_none();
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies
        .lock()
        .unwrap()
        .extend([(503, refusal.clone(), "10"), (503, refusal, "10")]);
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh).unwrap();
    let hashes = hashes(&motor, &repo).await;
    let running = run_on_every_copy(&motor, &repo, &hashes);

    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(records(stream));
    replies(&waits, 1).await;
    tokio::time::advance(Duration::from_secs(10)).await;
    replies(&waits, 2).await;
    end(&motor, running[2]);
    tokio::time::advance(Duration::from_millis(9999)).await;
    assert_eq!(
        lease_bodies(&h).len(),
        2,
        "the new copy still waits for Retry-After"
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );

    let mut bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0]["workspace_key_hash"], hashes[0]);
    // Only the wait on this request may differ while all copies are in use.
    assert!(bodies[0].get("wait_s").is_none() && bodies[2].get("wait_s").is_none());
    assert_eq!(
        bodies[1].as_object_mut().unwrap().remove("wait_s"),
        plain.then_some(80.into())
    );
    assert_eq!(bodies[1], bodies[0]);
    // The other copy has a booking of its own, at the same place in the line.
    assert_eq!(bodies[2]["workspace_key_hash"], hashes[2]);
    assert_ne!(bodies[2]["job_id"], bodies[0]["job_id"]);
    assert_eq!(bodies[2]["queue_key"], id.to_string());
    assert_eq!(bodies[2]["repo_hash"], bodies[0]["repo_hash"]);
    assert_eq!(motor.hosted_state(id).unwrap().workspace_slot, Some(3));
    // The first booking never held a server, so there is nothing to release.
    let requests = h.requests.lock().unwrap().clone();
    assert!(!requests.iter().any(|path| path.ends_with("/release")));
    motor.close().await;
}

/// The broker keeps finding the copy in use, for example because a build whose
/// result was lost still runs there. This computer's records can't show that.
#[tokio::test(start_paused = true)]
async fn a_copy_that_stays_in_use_is_left_after_three_answers() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    for _ in 0..3 {
        h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error":"no_capacity", "reason":"workspace_busy"}),
            "5",
        ));
    }
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh).unwrap();
    let hashes = hashes(&motor, &repo).await;
    let job = tokio::spawn(records(motor.run(request(&repo)).unwrap()));
    for count in 1..=3 {
        replies(&waits, count).await;
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );
    let used: Vec<_> = lease_bodies(&h)
        .iter()
        .map(|body| body["workspace_key_hash"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(used, [0, 0, 0, 1].map(|copy: usize| hashes[copy].clone()));
    motor.close().await;
}

/// The computer stops while the fifth build waits, and one of the four ends
/// before ck-motor runs again.
#[tokio::test(start_paused = true)]
async fn a_build_resumed_after_a_restart_takes_a_free_copy() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back((
        503,
        serde_json::json!({"error":"no_capacity", "reason":"workspace_busy"}),
        "10",
    ));
    let (scratch, repo) = committed_repo();
    let root = scratch.0.join("state");
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let before = test_motor(h.config(), &root, ssh.clone()).unwrap();
    let hashes = hashes(&before, &repo).await;
    let running = run_on_every_copy(&before, &repo, &hashes);
    let stream = before.run(request(&repo)).unwrap();
    let id = stream.job_id;
    replies(&waits, 1).await;
    end(&before, running[1]);
    drop(stream);
    before.close().await;

    let after = test_motor(h.config(), &root, ssh).unwrap();
    after.restart_hosted_placement();
    let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );
    let bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["workspace_key_hash"], hashes[0]);
    assert_eq!(bodies[1]["workspace_key_hash"], hashes[1]);
    assert_eq!(after.hosted_state(id).unwrap().workspace_slot, Some(2));
    after.close().await;
}
