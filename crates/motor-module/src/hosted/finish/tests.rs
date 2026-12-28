use super::*;
use crate::hosted_salt::tests::storage as test_storage;
use crate::{
    hosted::{placement::Finish, test_http::Http, HostedJobState},
    BrokerTokenSource, Config,
};
use cortexkit_test_support::ScratchDir;
use motor_protocol::{Killed, Outcome};
use std::sync::{
    atomic::{AtomicU16, Ordering},
    Arc,
};

#[test]
fn boat_finish_outcomes_and_runtime_are_clamped() {
    let id = Uuid::now_v7();
    for (outcome, killed, expected) in [
        (Outcome::Exit { code: 23 }, None, "exit"),
        (Outcome::Signal { signal: 9 }, None, "signal"),
        (
            Outcome::Signal { signal: 15 },
            Some(Killed::Deadline),
            "timeout",
        ),
        (Outcome::Exit { code: 0 }, Some(Killed::Cancel), "cancelled"),
        (Outcome::Cancelled, None, "cancelled"),
        (Outcome::OutcomeUnknown, None, "lost"),
        (
            Outcome::RefusedBeforeStart {
                reason: motor_protocol::RefusalReason::RunnerFull,
            },
            None,
            "lost",
        ),
    ] {
        let mut terminal = TerminalRecord::new(id, outcome, 0, u64::MAX, 0);
        terminal.killed = killed;
        terminal.wall_ms = u64::MAX;
        let finish = Finish::from_terminal(&terminal, 30);
        assert_eq!(finish.outcome, expected);
        assert_eq!(finish.run_ms, 30000);
        assert_eq!(Finish::from_terminal(&terminal, 0).run_ms, 0);
    }
}

#[tokio::test]
async fn a_resumed_job_finishes_its_old_machine_once_the_broker_answers() {
    std::env::set_var("MOTOR_FAKE_BROKER_TOKEN", "hosted-test-bearer");
    let finishes = AtomicU16::new(0);
    let http = Http::new(move |path, _| {
        if path.ends_with("/release") {
            return (409, serde_json::json!({"error":"job_admitted"}));
        }
        assert!(path.ends_with("/finish"));
        if finishes.fetch_add(1, Ordering::SeqCst) < 3 {
            return (503, serde_json::json!({}));
        }
        let id = path.split('/').nth(3).unwrap();
        (
            200,
            serde_json::json!({"job_id":id, "settled_vcpu_ms":0, "released_vcpu_ms":0}),
        )
    })
    .await;
    let scratch = ScratchDir::new("resumed-finish");
    let storage = test_storage(&scratch.join("state")).unwrap();
    let config = Config {
        runner_instance: "test".into(),
        broker_token_source: BrokerTokenSource::Fake,
        broker_url: Some(http.url.clone()),
        ..Config::default()
    };
    let id = Uuid::now_v7();
    let mut route = HostedJobState::new(&config);
    route.lease_attempted = true;
    route.lease_request = Some(motor_lease::LeaseRequest {
        job_id: id.to_string(),
        vcpus: 2,
        platform: "linux-x64".into(),
        net: false,
        workspace_key_hash: "A".repeat(43),
        repo_hash: "A".repeat(43),
        placement_hint: None,
        avoid_host: None,
        timeout_s: 60,
        requester_jwk: motor_lease::RequesterJwk::from_key(
            &ed25519_dalek::SigningKey::from_bytes(&[7; 32]).verifying_key(),
        ),
        allow_spill: Some(true),
        mem_mib: None,
        placement: None,
        queue_key: None,
        client: None,
        wait_s: None,
    });
    storage.hosted_route(id, route.clone()).unwrap();
    Client::new(route)
        .rebook_when_answered(id, &storage, None)
        .await
        .unwrap();
    let state = storage.job(id).unwrap().hosted.unwrap();
    assert_ne!(state.lease_request.unwrap().job_id, id.to_string());
    assert_eq!(state.lease_queue_key, Some(id.to_string()));
    let finishes = http.requests.lock().unwrap();
    let finishes = finishes
        .iter()
        .filter(|(path, _)| path.ends_with("/finish"));
    assert_eq!(finishes.count(), 4);
}

#[tokio::test]
async fn unknown_release_settles_unused_booking_before_returning() {
    std::env::set_var("MOTOR_FAKE_BROKER_TOKEN", "hosted-test-bearer");
    let http = Http::new(|path, _| {
        assert!(path.ends_with("/release"));
        (404, serde_json::json!({"error":"job_unknown"}))
    })
    .await;
    let scratch = ScratchDir::new("unknown-release");
    let storage = test_storage(&scratch.join("state")).unwrap();
    let config = Config {
        runner_instance: "test".into(),
        broker_token_source: BrokerTokenSource::Fake,
        broker_url: Some(http.url.clone()),
        ..Config::default()
    };
    for run_sent in [false, true] {
        let id = Uuid::now_v7();
        let mut route = HostedJobState::new(&config);
        if run_sent {
            route.mark_run_sent();
        }
        route.billing = crate::hosted::BillingStatus::Pending;
        storage.hosted_route(id, route.clone()).unwrap();
        assert_eq!(
            Client::new(route).release_unused(id, &storage).await,
            Err(Error::NotGranted)
        );
        let job = storage.job(id).unwrap();
        let hosted = job.hosted.unwrap();
        assert_eq!(hosted.finish_done, !run_sent);
        if run_sent {
            assert_eq!(hosted.billing, crate::hosted::BillingStatus::Pending);
            assert!(hosted.terminal.is_none());
            assert!(job.local_terminal.is_none());
        } else {
            assert_eq!(hosted.billing, crate::hosted::BillingStatus::Unavailable);
            let terminal = hosted.terminal.unwrap();
            assert_eq!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: motor_protocol::RefusalReason::LostToRestart,
                }
            );
            assert_eq!(terminal.ran, Some(motor_protocol::Ran::None));
            assert_eq!(job.local_terminal.as_ref(), Some(&terminal));
        }
    }
    assert_eq!(http.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn boat_finish_nonretry_statuses_and_restart_resume() {
    std::env::set_var("MOTOR_FAKE_BROKER_TOKEN", "hosted-test-bearer");
    let status = Arc::new(AtomicU16::new(503));
    let response_status = status.clone();
    let http = Http::new(move |path, body| {
        assert!(path.ends_with("/finish"));
        assert_eq!(body, &serde_json::json!({"outcome":"exit","run_ms":30000}));
        (response_status.load(Ordering::SeqCst), serde_json::json!({"job_id":path.split('/').nth(3).unwrap(),"settled_vcpu_ms":123,"released_vcpu_ms":59877}))
    }).await;
    let scratch = ScratchDir::new("boat-finish");
    let root = scratch.join("state");
    let storage = test_storage(&root).unwrap();
    let config = Config {
        runner_instance: "test".into(),
        broker_token_source: BrokerTokenSource::Fake,
        broker_url: Some(http.url.clone()),
        ..Config::default()
    };
    let mut route = HostedJobState::new(&config);
    route.placement = Some(motor_lease::Placement {
        host: "boat:test".into(),
        vm: Some("test".into()),
    });
    route.max_runtime_s = Some(30);
    for code in [400, 404, 409] {
        status.store(code, Ordering::SeqCst);
        let id = Uuid::now_v7();
        storage.hosted_route(id, route.clone()).unwrap();
        let before = http.requests.lock().unwrap().len();
        let mut terminal = TerminalRecord::new(id, Outcome::Exit { code: 1 }, 0, 0, 0);
        terminal.wall_ms = 90000;
        Client::new(route.clone())
            .finish(id, Some(&terminal), &storage)
            .await
            .unwrap();
        assert_eq!(http.requests.lock().unwrap().len(), before + 1);
        assert!(storage.job(id).unwrap().hosted.unwrap().finish_done);
    }
    status.store(503, Ordering::SeqCst);
    let id = Uuid::now_v7();
    storage.hosted_route(id, route.clone()).unwrap();
    let mut terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0);
    terminal.wall_ms = 90000;
    Client::new(route.clone())
        .finish(id, Some(&terminal), &storage)
        .await
        .unwrap();
    assert!(storage
        .job(id)
        .unwrap()
        .hosted
        .unwrap()
        .pending_finish
        .is_some());
    drop(storage);
    status.store(200, Ordering::SeqCst);
    // Reopen the real Motor and run the restart recovery the module runs at
    // startup once its connector is set, even with hosted routing off.
    let vault = crate::hosted::account::tests::FakeVault::new(vec![]);
    let motor = crate::Motor::open(config, &root)
        .unwrap()
        .with_account_tokens(vault.client());
    motor.resume_finishes().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if motor.hosted_state(id).unwrap().finish_done {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(motor.hosted_state(id).unwrap().billed_vcpu_ms, Some(123));
    assert!(motor.hosted_state(id).unwrap().pending_finish.is_none());
    assert_eq!(
        motor.hosted_state(id).unwrap().terminal.unwrap().outcome,
        Outcome::Exit { code: 0 }
    );
}
