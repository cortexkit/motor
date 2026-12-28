use super::pinned_routing_tests::{request, until, HeldClock};
use super::*;
use crate::hosted::{
    boat_tests::committed_repo,
    tests::harness::{Behavior, Harness, NoSsh},
};
use std::sync::atomic::{AtomicUsize, Ordering};

async fn terminal(mut stream: JobStream) -> TerminalRecord {
    while let Some(record) = stream.records.recv().await {
        match record.unwrap() {
            StreamRecord::Terminal(terminal) => return terminal,
            StreamRecord::Accepted(_) => panic!("a placement-cancelled job must not be accepted"),
            _ => {}
        }
    }
    panic!("missing terminal");
}

fn motor(h: &Harness, root: &Path) -> Motor {
    Motor::with_connector(h.config(), root, Arc::new(NoSsh(AtomicUsize::new(0))))
        .unwrap()
        .with_module_secrets(crate::hosted_salt::tests::FakeVault::new(Some(vec![7; 32])))
}

async fn assert_cancelled(motor: &Motor, h: &Harness, id: Uuid, stream: JobStream) {
    assert_settled_cancel(motor, h, id, stream, 1).await;
}

async fn assert_settled_cancel(
    motor: &Motor,
    h: &Harness,
    id: Uuid,
    stream: JobStream,
    releases: usize,
) {
    let task = tokio::spawn(terminal(stream));
    until(
        "placement cancellation terminal without advancing the clock",
        || task.is_finished(),
    )
    .await;
    let terminal = task.await.unwrap();
    assert_eq!(terminal.outcome, Outcome::Cancelled);
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert!(!motor.hosted_state(id).unwrap().run_sent());
    until("release acknowledged", || {
        motor.hosted_state(id).unwrap().finish_done
    })
    .await;
    assert_eq!(
        h.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with("/release"))
            .count(),
        releases
    );
}

async fn cancel_held(status: Option<u16>, releases: usize) {
    let _clock = HeldClock::new();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back((
        503,
        serde_json::json!({"error":"no_capacity"}),
        "1",
    ));
    match status {
        None => h.unanswered_lease.store(2, Ordering::SeqCst),
        Some(201) => {
            // The first release arrived before the request that booked a machine.
            h.release_replies.lock().unwrap().push_back((
                404,
                serde_json::json!({"error":"job_unknown"}),
                "",
            ));
        }
        Some(202) => h.lease_replies.lock().unwrap().push_back((
            202,
            serde_json::json!({"status":"provisioning", "retry_after_ms":1000}),
            "",
        )),
        Some(503) => h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error":"no_capacity"}),
            "1",
        )),
        _ => unreachable!(),
    }
    let (scratch, repo) = committed_repo();
    let motor = motor(&h, &scratch.0.join("state"));
    let mut run = request(&repo);
    run.queue_wait_limit_s = Some(300);
    let stream = motor.run(run).unwrap();
    let id = stream.job_id;
    until("retry scheduled", || {
        logs.text().contains("hosted broker retry wait")
    })
    .await;
    h.lease_reply_gate.send_replace(false);
    tokio::time::advance(Duration::from_secs(1)).await;
    until("held request", || h.lease_bodies.lock().unwrap().len() == 2).await;
    let mut sent = super::pinned_routing_tests::lease_bodies(&h);
    assert_eq!(
        sent[1].as_object_mut().unwrap().remove("wait_s"),
        Some(80.into())
    );
    assert_eq!(sent[0], sent[1]);
    let stored = serde_json::to_value(motor.hosted_state(id).unwrap()).unwrap();
    assert!(stored["lease_request"].is_object());
    assert!(stored["lease_request"].get("wait_s").is_none());
    tokio::time::advance(Duration::from_secs(79)).await;
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    until("release while the lease reply is still held", || {
        h.requests
            .lock()
            .unwrap()
            .iter()
            .any(|path| path == &format!("/v1/leases/{id}/release"))
    })
    .await;
    if status.is_none() {
        tokio::time::advance(Duration::from_secs(10)).await;
    } else {
        h.lease_reply_gate.send_replace(true);
    }
    assert_settled_cancel(&motor, &h, id, stream, releases).await;
    assert_eq!(
        motor.hosted_state(id).unwrap().placement.is_some(),
        status == Some(201)
    );
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 2);
    assert!(!logs.text().contains("hosted broker outage wait"));
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_releases_a_held_request_before_the_broker_replies() {
    cancel_held(Some(503), 1).await;
}

#[tokio::test(start_paused = true)]
async fn cancel_releases_again_after_a_late_grant_or_provisioning() {
    cancel_held(Some(201), 2).await;
    cancel_held(Some(202), 2).await;
}

#[tokio::test(start_paused = true)]
async fn cancel_releases_again_if_the_held_reply_never_arrives() {
    cancel_held(None, 2).await;
}

#[tokio::test(start_paused = true)]
async fn cancel_during_capacity_retry_stops_without_waiting_for_retry() {
    let _clock = HeldClock::new();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back((
        503,
        serde_json::json!({"error":"no_capacity"}),
        "30",
    ));
    let (scratch, repo) = committed_repo();
    let motor = motor(&h, &scratch.0.join("state"));
    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    until("capacity retry sleep", || {
        logs.text().contains("hosted broker retry wait")
    })
    .await;
    let status = motor.job_status(id).await.unwrap();
    assert_eq!(status.state, "queued");
    assert_eq!(status.queue_wait_ms, None);
    assert_eq!(
        status.waiting_on.as_deref(),
        Some("a free Linux server (the broker has no free capacity)")
    );
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    assert_cancelled(&motor, &h, id, stream).await;
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 1);
    motor.close().await;
}

async fn cancel_in_flight(grant: bool) {
    let _clock = HeldClock::new();
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_reply_gate.send_replace(false);
    if !grant {
        h.lease_replies.lock().unwrap().push_back((
            202,
            serde_json::json!({"status":"provisioning", "retry_after_ms":30000}),
            "",
        ));
    }
    let (scratch, repo) = committed_repo();
    let motor = motor(&h, &scratch.0.join("state"));
    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    until("broker decision before its reply", || {
        h.timeline.snapshot().contains("lease reply ready")
    })
    .await;
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    tokio::task::yield_now().await;
    assert!(
        motor.hosted_state(id).unwrap().terminal.is_none(),
        "the reply must be drained before settlement"
    );
    h.lease_reply_gate.send_replace(true);
    assert_cancelled(&motor, &h, id, stream).await;
    assert_eq!(motor.hosted_state(id).unwrap().placement.is_some(), grant);
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 1);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_with_lease_request_in_flight_drains_and_releases_grant() {
    cancel_in_flight(true).await;
}

#[tokio::test(start_paused = true)]
async fn cancel_with_provisioning_request_in_flight_does_not_retry() {
    cancel_in_flight(false).await;
}

async fn cancel_after_grant(fresh_request_retry: bool) {
    let _clock = HeldClock::new();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.host_refusals.lock().unwrap().push_back("host_full");
    let (scratch, repo) = committed_repo();
    let motor = motor(&h, &scratch.0.join("state"));
    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    until("durable fresh booking", || {
        motor.hosted_state(id).unwrap().runner_id(id) != id
    })
    .await;
    let fresh = motor.hosted_state(id).unwrap().runner_id(id);
    assert!(motor.hosted_state(id).unwrap().placement.is_none());
    if fresh_request_retry {
        h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error":"no_capacity"}),
            "30",
        ));
        tokio::time::advance(Duration::from_secs(2)).await;
        until("fresh booking capacity wait", || {
            logs.text().contains("hosted broker retry wait")
        })
        .await;
    }
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    let task = tokio::spawn(terminal(stream));
    until("re-book cancellation terminal", || task.is_finished()).await;
    let terminal = task.await.unwrap();
    assert_eq!(terminal.outcome, Outcome::Cancelled);
    assert_eq!(terminal.ran, Some(Ran::None));
    until("old release acknowledged", || {
        motor.hosted_state(id).unwrap().pending_releases.is_empty()
    })
    .await;
    until("fresh booking settlement", || {
        motor.hosted_state(id).unwrap().finish_done
    })
    .await;
    let requests = h.requests.lock().unwrap().clone();
    assert_eq!(
        requests
            .iter()
            .filter(|p| **p == format!("/v1/leases/{id}/release"))
            .count(),
        1
    );
    assert_eq!(
        requests
            .iter()
            .filter(|p| **p == format!("/v1/leases/{fresh}/release"))
            .count(),
        usize::from(fresh_request_retry)
    );
    assert!(!requests.iter().any(|p| p.ends_with("/replace")));
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn cancel_after_grant_before_run_releases_the_booked_lease() {
    cancel_after_grant(false).await;
}

#[tokio::test(start_paused = true)]
async fn cancel_during_fresh_booking_retry_releases_both_attempted_bookings() {
    cancel_after_grant(true).await;
}
