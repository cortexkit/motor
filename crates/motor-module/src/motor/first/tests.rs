use super::*;
use crate::{
    hosted::tests::harness::{Behavior, Harness, NoSsh, Scratch},
    motor::wait_cause::LeaseWait,
    HostedJobState,
};
use motor_protocol::{Outcome, Platform, TerminalRecord};
use serde_json::{json, Value};
use std::sync::{atomic::AtomicUsize, Arc};

pub(in crate::motor) const ID: &str = "01a29e4b-4fa9-7000-8000-000000000001";
/// Submitted in the same millisecond as [`ID`].
pub(in crate::motor) const TWIN: &str = "01a29e4b-4fa9-7000-8000-000000000002";
pub(in crate::motor) const PREFIX: &str = "01a29e4b-4fa9";
const QUEUE_KEY: &str = "queue-key-of-the-lease";

pub(in crate::motor) struct Rig {
    h: Harness,
    pub(in crate::motor) motor: Motor,
    _scratch: Scratch,
}

impl Rig {
    pub(in crate::motor) async fn new() -> Self {
        let h = Harness::new(Behavior::Normal).await;
        let scratch = Scratch::new();
        let motor = crate::hosted_salt::tests::motor(
            h.config(),
            &scratch.0,
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        Self {
            h,
            motor,
            _scratch: scratch,
        }
    }

    /// A job whose lease request the broker has refused so far.
    pub(in crate::motor) fn waiting(&self, id: &str) -> Uuid {
        let id = id.parse().unwrap();
        let route = HostedJobState {
            lease_queue_key: Some(QUEUE_KEY.into()),
            lease_attempted: true,
            ..self.h.route.clone()
        };
        self.motor.storage.hosted_route(id, route).unwrap();
        id
    }

    pub(in crate::motor) fn update(&self, id: Uuid, change: impl FnOnce(&mut HostedJobState)) {
        self.motor.storage.hosted_update(id, change).unwrap();
    }

    fn answer(&self, status: u16, body: Value) {
        self.h
            .first_replies
            .lock()
            .unwrap()
            .push_back((status, body, ""));
    }

    async fn refused(&self) -> String {
        self.motor.put_first(PREFIX).await.unwrap_err().message
    }

    fn asked(&self) -> usize {
        self.h.first_bodies.lock().unwrap().len()
    }
}

#[tokio::test]
async fn the_broker_gets_the_queue_key_and_its_count_comes_back() {
    let rig = Rig::new().await;
    let id = rig.waiting(ID);
    for (wanted, ahead_of) in [(ID, 3), (PREFIX, 0)] {
        rig.answer(200, json!({"result":"first", "ahead_of":ahead_of}));
        assert_eq!(
            rig.motor.put_first(wanted).await,
            Ok(Reply {
                job_id: id,
                ahead_of
            })
        );
    }
    assert_eq!(
        *rig.h.first_bodies.lock().unwrap(),
        vec![json!({"job_id":QUEUE_KEY}); 2]
    );
    assert!(rig.motor.storage.job(id).unwrap().went_first);
}

#[test]
fn missing_permission_does_not_ask_for_another_login() {
    let id = ID.parse().unwrap();
    let refused = broker_refusal(
        id,
        FirstError::SignIn(crate::hosted::Error::AccountNotFound),
    );
    assert_eq!(refused.code, "motor_first_sign_in");
    assert_eq!(refused.message, crate::causes::ACCOUNT_PERMISSION_MESSAGE);
    assert!(!refused.message.contains("ck account login"));
}

#[tokio::test]
async fn every_broker_refusal_is_one_plain_sentence() {
    let rig = Rig::new().await;
    let id = rig.waiting(ID);
    for (status, body, expected) in [
        (
            404,
            json!({"error":"not_waiting"}),
            format!("{ID} isn't in the line right now: a server may just be starting for it; if it still waits in a few minutes, try again"),
        ),
        (
            403,
            json!({"error":"queue_first_not_allowed"}),
            "this account may not put one of its builds first".into(),
        ),
        (
            404,
            json!({"error":"not_found"}),
            "the build broker is too old to put a build first".into(),
        ),
        (
            404,
            json!("no such page"),
            "the build broker is too old to put a build first".into(),
        ),
        (
            503,
            json!({}),
            "the build broker gave an unexpected answer (HTTP 503)".into(),
        ),
        (
            200,
            json!({"result":"first"}),
            "the build broker gave an unexpected answer (HTTP 200)".into(),
        ),
    ] {
        rig.answer(status, body);
        assert_eq!(rig.refused().await, expected);
    }
    // Nothing listens on the discard port of this machine.
    rig.update(id, |state| state.broker_url = "http://127.0.0.1:9".into());
    assert_eq!(
        rig.refused().await,
        "the build broker can't be reached; try again"
    );
}

#[tokio::test]
async fn a_job_behind_its_own_checkout_is_not_called_gone() {
    let rig = Rig::new().await;
    let id = rig.waiting(ID);
    let reporter = crate::motor::progress::Reporter::new(false, 2);
    let wait = |cause| LeaseWait {
        cause,
        text: "any text".into(),
    };
    reporter.report_hosted_lease_wait(Some(wait(WaitCause::Checkout)));
    let _submission = rig
        .motor
        .observe_health_submission(id, Platform::Linux, reporter.clone());
    rig.answer(404, json!({"error":"not_waiting"}));
    assert_eq!(
        rig.refused().await,
        format!("{ID} waits for its own checkout, not for a server; it can go first once another build of that checkout ends")
    );
    reporter.report_hosted_lease_wait(Some(wait(WaitCause::Capacity)));
    rig.answer(404, json!({"error":"not_waiting"}));
    assert_eq!(
        rig.refused().await,
        format!("{ID} isn't in the line right now: a server may just be starting for it; if it still waits in a few minutes, try again")
    );
}

#[tokio::test]
async fn jobs_that_do_not_wait_are_explained_from_the_store_without_asking_the_broker() {
    let rig = Rig::new().await;
    let id = rig.waiting(ID);
    rig.update(id, |state| state.lease_queue_key = None);
    assert_eq!(
        rig.refused().await,
        format!("{ID} hasn't asked for a server yet; try again in a few seconds")
    );
    rig.update(id, |state| {
        state.placement = Some(motor_lease::Placement {
            host: "host".into(),
            vm: None,
        })
    });
    assert_eq!(
        rig.refused().await,
        format!("{ID} is no longer waiting: it already has a server")
    );
    rig.update(id, |state| state.started_at_ms = Some(1));
    assert_eq!(
        rig.refused().await,
        format!("{ID} is no longer waiting: it is already running")
    );
    rig.motor
        .storage
        .local_terminal(TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0))
        .unwrap();
    assert_eq!(
        rig.refused().await,
        format!("{ID} is no longer waiting: it has already finished")
    );
    assert_eq!(rig.asked(), 0);
}

#[tokio::test]
async fn macos_and_windows_builds_go_first_too() {
    for platform in ["macos-arm64", "windows-x64"] {
        let rig = Rig::new().await;
        let id = rig.waiting(ID);
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        rig.update(id, |state| {
            state.lease_request = Some(motor_lease::LeaseRequest {
                job_id: ID.into(),
                vcpus: 4,
                platform: platform.into(),
                net: false,
                workspace_key_hash: "a".repeat(43),
                repo_hash: "a".repeat(43),
                placement_hint: None,
                avoid_host: None,
                timeout_s: 60,
                requester_jwk: motor_lease::RequesterJwk::from_key(&key.verifying_key()),
                allow_spill: Some(false),
                mem_mib: None,
                placement: None,
                queue_key: None,
                client: None,
                wait_s: None,
            })
        });
        rig.answer(200, json!({"result":"first", "ahead_of":2}));
        assert_eq!(
            rig.motor.put_first(PREFIX).await,
            Ok(Reply {
                job_id: id,
                ahead_of: 2
            }),
            "{platform}"
        );
        assert_eq!(
            *rig.h.first_bodies.lock().unwrap(),
            vec![json!({"job_id":QUEUE_KEY})]
        );
    }
}

#[tokio::test]
async fn a_prefix_must_name_one_waiting_job() {
    let rig = Rig::new().await;
    assert_eq!(
        rig.refused().await,
        format!("no build here has a job ID that starts with {PREFIX}")
    );
    rig.waiting(ID);
    let twin = rig.waiting(TWIN);
    assert_eq!(
        rig.refused().await,
        format!("{PREFIX} fits several waiting builds: {ID}, {TWIN}; give more of the job ID")
    );
    assert_eq!(rig.asked(), 0);
    // Only waiting builds compete for a prefix.
    rig.update(twin, |state| state.started_at_ms = Some(1));
    rig.answer(200, json!({"result":"first", "ahead_of":1}));
    assert_eq!(rig.motor.put_first(PREFIX).await.unwrap().ahead_of, 1);
}
