use super::*;
use crate::hosted_salt::tests::{motor as test_motor, storage as test_storage};

#[tokio::test]
async fn cloud_capacity_and_budget_replies_distinguish_waiting_from_refusal() {
    let workspace: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/workspace-busy.json"
    ))
    .unwrap();
    let budget: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/budget-reserved.json"
    ))
    .unwrap();
    let h = harness::Harness::new(harness::Behavior::CompleteRun).await;
    // Use normal routing so that the client honors the broker's retry delay.
    let route = HostedJobState {
        fleet_routed: true,
        ..HostedJobState::new(&h.config())
    };
    let client = Client::new(route);
    for (vector, retry_after, expected) in [
        (
            &workspace["lease_refused"],
            "10",
            Error::WorkspaceBusy(10_000),
        ),
        (&workspace["lease_overflow"], "", Error::Provisioning(5_000)),
        (
            &budget["lease_time_reserved"],
            "10",
            Error::NoCapacity(10_000),
        ),
        (&budget["lease_used_up"], "", Error::Budget),
    ] {
        let reply = &vector["reply"];
        assert_eq!(
            reply["headers"]["Retry-After"].as_str().unwrap_or(""),
            retry_after
        );
        h.lease_replies.lock().unwrap().push_back((
            u16::try_from(reply["status"].as_u64().unwrap()).unwrap(),
            serde_json::from_str(reply["body_bytes"].as_str().unwrap()).unwrap(),
            retry_after,
        ));
        let request = &vector["request"];
        assert_eq!(
            client
                .post_authorized::<_, serde_json::Value>(
                    request["pathname"].as_str().unwrap(),
                    &request["body"],
                    "hosted-test-bearer".into(),
                )
                .await,
            Err(expected),
        );
    }
}

#[test]
fn cloud_project_first_refusals_carry_the_order_of_the_project() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/project-first.json"
    ))
    .unwrap();
    let refusal = |name: &str| -> serde_json::Value {
        serde_json::from_str(vectors[name]["reply"]["body_bytes"].as_str().unwrap()).unwrap()
    };
    assert!(ProjectOrder::from_refusal(&refusal("lease_can_go_first")).can_go_first);
    let label = |body: &serde_json::Value| {
        let order = ProjectOrder::from_refusal(body);
        assert!(order.can_go_first);
        let hint = WaitHint {
            order,
            ..WaitHint::default()
        };
        Error::NoCapacity(5_000)
            .lease_wait(LEASE_WAIT_LABEL, hint)
            .map(|wait| wait.text)
    };
    // The broker names the build by its queue key, which ck-motor sets to the
    // job ID. A key from another client leaves an ordinary wait for capacity.
    let mut body = refusal("lease_project_first");
    assert_eq!(
        label(&body).as_deref(),
        Some("a free Linux server (the broker has no free capacity)")
    );
    body["first_job_id"] = "01a29e4b-4fa9-73cd-b7af-bcd639456e67".into();
    assert_eq!(
        label(&body).as_deref(),
        Some("another build of this project goes first: 01a29e4b-4fa9")
    );
}

#[test]
fn a_wait_for_the_accounts_own_limit_says_so() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/account-limit.json"
    ))
    .unwrap();
    let reply = |name: &str| vectors[name]["reply"]["body"].clone();
    let mut body = reply("lease_over_limit");
    let hint = |body: &serde_json::Value| WaitHint {
        account_limit: AccountLimit::from_refusal(body),
        ..WaitHint::default()
    };
    let label = |hint| {
        Error::NoCapacity(5_000)
            .lease_wait(LEASE_WAIT_LABEL, hint)
            .map(|wait| wait.text)
    };
    let limited = hint(&body);
    assert_eq!(
        label(limited).as_deref(),
        Some(
            "a free Linux server (this account may use 16 vCPUs and 48 GiB at once, \
             and 12 and 24 are taken)"
        )
    );
    assert_eq!(
        limited.special_wait().as_deref(),
        Some(
            "waiting for a server; this account may use 16 vCPUs and 48 GiB at once, \
             and 12 and 24 are taken"
        )
    );

    body["account_limit"]["used_vcpus"] = serde_json::Value::Null;
    let unknown = hint(&body);
    assert_eq!(unknown.special_wait(), None);
    assert_eq!(
        label(unknown).as_deref(),
        Some("a free Linux server (the broker has no free capacity)")
    );

    let budget: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/budget-reserved.json"
    ))
    .unwrap();
    let temporary = &budget["lease_time_reserved"]["reply"];
    assert_eq!(temporary["status"], 503);
    let reserved = hint(&temporary["body"]);
    assert_eq!(
        reserved.special_wait().as_deref(),
        Some(
            "waiting for a server; other jobs on this account have reserved build time \
             this job needs"
        )
    );
    let exhausted = &budget["lease_used_up"]["reply"];
    assert_eq!(exhausted["status"], 402);
    assert_eq!(hint(&exhausted["body"]).special_wait(), None);

    let body = reply("lease_too_large");
    let too_large = |reason| {
        Error::NoHostFits(
            body["max_vcpus"].as_u64(),
            body["max_mem_mib"].as_u64(),
            RequestField::new(reason),
        )
    };
    assert_eq!(
        too_large(body["reason"].as_str().unwrap()).detail(),
        "hosted_no_host_fits: a job of this account may ask for at most 16 vCPUs and 48 GiB memory; \
         reason=account_limit"
    );
    assert_eq!(
        too_large("vcpus").detail(),
        "hosted_no_host_fits: a job may ask for at most 16 vCPUs and 48 GiB memory; reason=vcpus"
    );
}

#[test]
fn cloud_overflow_workspace_busy_and_malformed_limits_are_advisory() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/overflow-blocked.json"
    ))
    .unwrap();
    let busy: serde_json::Value = serde_json::from_str(
        vectors["workspace_busy"]["reply"]["body_bytes"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let hint = |body: &serde_json::Value| WaitHint {
        overflow: OverflowLimits::from_refusal(body),
        order: ProjectOrder::from_refusal(body),
        ..WaitHint::default()
    };
    assert_eq!(
        Error::WorkspaceBusy(10_000)
            .lease_wait(LEASE_WAIT_LABEL, hint(&busy))
            .map(|wait| wait.text)
            .as_deref(),
        Some("an earlier job on this checkout; a time limit of 1 hour or less can start sooner"),
    );
    // The advice may promise an overflow machine only while the broker says that
    // they take builds, and name the flag only to whoever can type it.
    for (blocked, network, open, command_line, expected) in [
        (false, false, true, true, "; --allow-spill can start sooner"),
        (false, false, true, false, ""),
        (false, false, false, true, ""),
        (
            true,
            false,
            true,
            true,
            "; at most 12 GiB with --allow-spill can start sooner",
        ),
        (
            true,
            false,
            false,
            true,
            "; at most 12 GiB can start sooner",
        ),
        (
            false,
            true,
            true,
            false,
            "; jobs without network access can start sooner",
        ),
        (
            false,
            true,
            true,
            true,
            "; jobs without network access with --allow-spill can start sooner",
        ),
        (false, true, false, true, ""),
        (false, true, false, false, ""),
    ] {
        let mut body = serde_json::json!({"error": "no_capacity"});
        if blocked {
            body["overflow"] = serde_json::json!({"blocked_by": ["memory"], "max_mem_mib": 12800});
        }
        if open {
            body["overflow_open"] = true.into();
        }
        let hint = WaitHint {
            network,
            command_line,
            ..hint(&body)
        };
        let mut label = "waiting".to_owned();
        hint.append(&mut label, 120);
        assert_eq!(label, format!("waiting{expected}"), "{body}");
    }
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/overflow-open.json"
    ))
    .unwrap();
    for (name, expected) in [
        ("open", "; --allow-spill can start sooner"),
        (
            "and_a_limit",
            "; a time limit of 1 hour or less with --allow-spill can start sooner",
        ),
        ("workspace_busy", "; --allow-spill can start sooner"),
        ("closed", ""),
        ("not_allowed", ""),
    ] {
        let body = vectors[name]["reply"]["body_bytes"].as_str().unwrap();
        let mut label = "waiting".to_owned();
        WaitHint {
            command_line: true,
            ..hint(&serde_json::from_str(body).unwrap())
        }
        .append(&mut label, 120);
        assert_eq!(label, format!("waiting{expected}"), "{name}");
    }
    let unknown = serde_json::json!({"error": "no_capacity", "overflow_open": "yes"});
    let mut label = "waiting".to_owned();
    WaitHint {
        command_line: true,
        ..hint(&unknown)
    }
    .append(&mut label, 120);
    assert_eq!(label, "waiting");
    for (overflow, expected) in [
        (
            serde_json::json!({"blocked_by": ["future_reason", "time_limit", "vcpus", "memory"], "max_timeout_s": "3600", "max_mem_mib": 12800}),
            "; at most 12 GiB can start sooner",
        ),
        (
            serde_json::json!({"blocked_by": ["memory", "vcpus"], "max_mem_mib": -1, "max_vcpus": 1.5}),
            "",
        ),
        (
            serde_json::json!({"blocked_by": ["future_reason"], "max_vcpus": 8}),
            "",
        ),
        (
            serde_json::json!({"blocked_by": "vcpus", "max_vcpus": 8}),
            "",
        ),
        (serde_json::json!([]), ""),
    ] {
        let body = serde_json::json!({"error": "no_capacity", "overflow": overflow});
        let mut label = "waiting".to_owned();
        hint(&body).append(&mut label, 120);
        assert_eq!(label, format!("waiting{expected}"), "{body}");
    }
}

#[test]
fn hosted_config_defaults_omit_all_keys_and_fake_is_forbidden_on_main() {
    let config = Config::default();
    let json = serde_json::to_value(&config).unwrap();
    for key in [
        "hosted_runners",
        "hosted_repositories",
        "broker_url",
        "broker_token_source",
        "spill_to_hosted",
        "spill_after_s",
        "spill_max_vcpus",
        "spill_avoid_host",
    ] {
        assert!(json.get(key).is_none(), "{key}");
    }
    let mut config = config;
    config.broker_token_source = BrokerTokenSource::Fake;
    assert!(config.validate().is_err());
    config.runner_instance = "test".into();
    assert!(config.validate().is_ok());
}

#[test]
fn hosted_paths_are_component_bounded() {
    for path in ["/Users/a/repo", "/home/a/repo"] {
        assert!(allowed_path(Path::new(path)));
    }
    for path in [
        "/Users2/repo",
        "/home2/repo",
        "/tmp/repo",
        "home/repo",
        "/home/../etc",
    ] {
        assert!(!allowed_path(Path::new(path)), "{path}");
    }
}

#[test]
fn hosted_refusals_use_legacy_reason_and_distinct_codes() {
    for (error, reason, code) in [
        (
            Error::Auth,
            RefusalReason::RunnerAuthenticationFailed,
            "hosted_auth",
        ),
        (
            Error::Expired,
            RefusalReason::RunnerAuthenticationFailed,
            "hosted_expired",
        ),
        (
            Error::Spki,
            RefusalReason::RunnerAuthenticationFailed,
            "hosted_spki_mismatch",
        ),
        (
            Error::HostFull,
            RefusalReason::RunnerFull,
            "hosted_host_full",
        ),
        (
            Error::Capacity,
            RefusalReason::RunnerFull,
            "hosted_capacity",
        ),
        (
            Error::InternalFailure,
            RefusalReason::RequestRejected,
            "hosted_internal_failure",
        ),
        (
            Error::Connect,
            RefusalReason::Unreachable,
            "hosted_connect_failed",
        ),
        (
            Error::Broker,
            RefusalReason::Unreachable,
            "hosted_broker_unreachable",
        ),
        (
            Error::ReattachUnknown,
            RefusalReason::Unreachable,
            "hosted_broker_unreachable",
        ),
        (
            Error::NoTimeout,
            RefusalReason::RequestRejected,
            "hosted_no_timeout",
        ),
        (
            Error::Short,
            RefusalReason::RequestRejected,
            "hosted_max_s_too_short",
        ),
        (
            Error::Path,
            RefusalReason::RequestRejected,
            "hosted_path_outside_roots",
        ),
        (
            Error::Budget,
            RefusalReason::RequestRejected,
            "hosted_budget_exhausted",
        ),
        (
            Error::Platform {
                reason: None,
                max_vcpus: None,
                max_mem_mib: None,
            },
            RefusalReason::PlatformUnsupported,
            "hosted_platform_unsupported",
        ),
    ] {
        assert_eq!(error.reason(), reason);
        assert_eq!(error.code(), code);
    }
    assert_eq!(
        Error::Budget.detail(),
        "hosted_budget_exhausted: this account has used up its build budget"
    );
    assert!(!Error::Auth.replaceable());
    assert!(!Error::Expired.replaceable());
    assert!(!Error::InternalFailure.replaceable());
}

#[tokio::test]
async fn refused_lease_release_job_unknown_is_not_unreachable() {
    let h = Harness::new(Behavior::Normal).await;
    h.broker.lock().unwrap().knobs.refusal = Some((503, "no_capacity".into()));
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let mut route = h.route.clone();
    route.hosted_test = true;
    let storage = stored(&scratch, id, route.clone());
    let client = Client::new(route);
    assert_eq!(
        client
            .run(id, &Harness::request(&scratch.0), &storage)
            .await
            .err(),
        Some(Error::Capacity)
    );
    assert_eq!(
        client.release(id).await.err().map(Error::code),
        Some("hosted_not_granted")
    );
    // An unknown route is not evidence of a refused or already-released lease.
    assert_eq!(
        client
            .post::<_, serde_json::Value>("/missing", &serde_json::json!({}))
            .await,
        Err(Error::Broker)
    );
    assert_eq!(
        *h.requests.lock().unwrap(),
        vec![
            "/v1/leases".to_string(),
            format!("/v1/leases/{id}/release"),
            "/missing".to_string()
        ]
    );
}

#[tokio::test]
async fn job_unknown_is_distinct_only_for_404_reattach() {
    let h = Harness::new(Behavior::Normal).await;
    for (status, code, path, expected) in [
        (
            404,
            "job_unknown",
            "/v1/leases/job/reattach",
            Error::ReattachUnknown,
        ),
        (
            404,
            "job_unknown",
            "/v1/leases/job/release",
            Error::NotGranted,
        ),
        (404, "job_unknown", "/v1/leases", Error::Broker),
        (404, "job_unknown", "/v1/leases/job/finish", Error::Broker),
        (404, "job_unknown", "/missing", Error::Broker),
        (
            503,
            "job_unknown",
            "/v1/leases/job/reattach",
            Error::BrokerTransport,
        ),
        (404, "other", "/v1/leases/job/reattach", Error::Broker),
    ] {
        let http =
            super::test_http::Http::new(move |_, _| (status, serde_json::json!({"error": code})))
                .await;
        let mut route = h.route.clone();
        route.broker_url = http.url.clone();
        let client = Client::new(route);
        assert_eq!(
            client
                .post::<_, serde_json::Value>(path, &serde_json::json!({}))
                .await,
            Err(expected),
            "{status} {code} {path}",
        );
    }
    assert_eq!(
        Error::ReattachUnknown.retry_after_ms(),
        Error::Broker.retry_after_ms()
    );
    assert_eq!(
        Error::ReattachUnknown.replaceable(),
        Error::Broker.replaceable()
    );
}

#[tokio::test]
async fn hosted_internal_failure_is_not_retried_before_or_after_lease_ok() {
    for behavior in [
        Behavior::Refuse("internal_failure"),
        Behavior::RefuseHello("internal_failure"),
    ] {
        let h = Harness::new(behavior).await;
        let scratch = Scratch::new();
        let id = Uuid::now_v7();
        let storage = stored(&scratch, id, h.route.clone());
        assert_eq!(
            Client::new(h.route.clone())
                .run(id, &Harness::request(&scratch.0), &storage)
                .await
                .err(),
            Some(Error::InternalFailure)
        );
        assert_eq!(h.requests.lock().unwrap().len(), 1);
        assert_eq!(h.tokens.load(Ordering::SeqCst), 1);
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn explicit_broker_roundtrips_without_changing_other_defaults() {
    let config: Config = serde_json::from_value(serde_json::json!({
        "broker_url": "https://runners.cortexkit.io"
    }))
    .unwrap();
    config.validate().unwrap();
    assert_eq!(config.broker_token_source, BrokerTokenSource::CkAccount);
    let mut off = config.clone();
    off.broker_url = None;
    assert_eq!(
        serde_json::to_value(&off).unwrap(),
        serde_json::to_value(Config::default()).unwrap()
    );
    assert_eq!(config.runner_instance, Config::default().runner_instance);
}

#[test]
fn hosted_billing_seconds_keep_three_decimals() {
    let mut state = HostedJobState::default();
    assert_eq!(state.billed_line(), "billed: pending");
    state.billing = BillingStatus::Unavailable;
    assert_eq!(state.billed_line(), "billed: unavailable");
    state.billed_vcpu_ms = Some(6001);
    assert_eq!(state.billed_line(), "billed: 6.001 vCPU-s");
}

mod account;
mod account_outage;
mod account_startup;
pub(crate) mod broker_outage;
mod broker_tls;
pub(crate) mod capacity;
pub(crate) mod harness;
mod replacement;
// Windows takes two seconds to refuse each connection to a closed local port.
#[cfg(unix)]
mod server_outage;
mod settled_reattach;
use harness::*;
use motor_lease::Placement;
use motor_protocol::*;
use std::{
    io,
    sync::atomic::{AtomicUsize, Ordering},
};

fn stored(scratch: &Scratch, id: Uuid, route: HostedJobState) -> Arc<Storage> {
    let storage = Arc::new(test_storage(&scratch.0.join("state")).unwrap());
    storage
        .create(id, 30, None, Some("test".into()), false)
        .unwrap();
    storage.hosted_route(id, route).unwrap();
    storage
}

#[tokio::test]
async fn hosted_self_signed_pin_challenge_and_protocol_work() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let storage = stored(&scratch, id, h.route.clone());
    let (channel, lease) = Client::new(h.route.clone())
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .unwrap();
    assert_eq!(lease.max_s, 30);
    assert_eq!(h.tokens.load(Ordering::SeqCst), 1);
    assert_eq!(channel.platforms, vec!["linux"]);
}

#[tokio::test]
async fn hosted_wrong_spki_sends_no_token_and_does_not_replace() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    // Keep the token bound to the same requester key, but replace the expected
    // certificate identity in endpoint_spki_sha256 with a different digest.
    let key = requester().unwrap();
    let client = Client::new(h.route.clone());
    let salt = [9; 32];
    let mut lease: motor_lease::LeaseResponse = client
        .post(
            "/v1/leases",
            &motor_lease::LeaseRequest {
                job_id: id.to_string(),
                vcpus: 2,
                platform: "linux-x64".into(),
                net: false,
                workspace_key_hash: keyed_hash(&salt, "ck-ws-v1", scratch.0.to_str().unwrap()),
                repo_hash: keyed_hash(&salt, "ck-repo-v1", scratch.0.to_str().unwrap()),
                placement_hint: None,
                avoid_host: None,
                timeout_s: 30,
                requester_jwk: motor_lease::RequesterJwk::from_key(&key.verifying_key()),
                allow_spill: Some(true),
                mem_mib: None,
                placement: None,
                queue_key: None,
                client: None,
                wait_s: None,
            },
        )
        .await
        .unwrap();
    lease.endpoint_spki_sha256 = motor_lease::base64url(&[0; 32]);
    assert_eq!(
        super::tls::connect(id, &lease, &key, motor_lease::Purpose::Run)
            .await
            .err()
            .map(|failure| failure.error),
        Some(Error::Spki)
    );
    assert_eq!(h.tokens.load(Ordering::SeqCst), 0);
    assert_eq!(h.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn hosted_capacity_rebooks_but_auth_and_expiry_never_rebook() {
    for (reason, error, rebooks) in [
        ("host_full", Error::NoCapacity(HOST_FULL_RETRY_MS), true),
        ("capacity", Error::NoCapacity(HOST_FULL_RETRY_MS), true),
        ("auth", Error::Auth, false),
        ("expired", Error::Expired, false),
    ] {
        let h = Harness::new(Behavior::Refuse(reason)).await;
        let scratch = Scratch::new();
        let id = Uuid::now_v7();
        let storage = Arc::new(test_storage(&scratch.0.join("state")).unwrap());
        storage.create(id, 3, None, None, false).unwrap();
        storage.hosted_route(id, h.route.clone()).unwrap();
        assert_eq!(
            Client::new(h.route.clone())
                .run(id, &Harness::request(&scratch.0), &storage)
                .await
                .err(),
            Some(error)
        );
        let bodies: Vec<LeaseRequest> = h
            .lease_bodies
            .lock()
            .unwrap()
            .iter()
            .map(|b| serde_json::from_slice(b).unwrap())
            .collect();
        assert_eq!(bodies.len(), if rebooks { 2 } else { 1 });
        if rebooks {
            assert_ne!(bodies[0].job_id, bodies[1].job_id);
        }
        assert!(!h
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.ends_with("/replace")));
        assert_eq!(h.tokens.load(Ordering::SeqCst), bodies.len());
        assert_eq!(h.iats.lock().unwrap().len(), bodies.len());
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        assert!(!storage.job(id).unwrap().hosted.unwrap().run_sent());
    }
}

#[tokio::test]
async fn hosted_wrong_challenge_host_is_terminal_auth() {
    let h = Harness::new(Behavior::WrongHost).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let storage = stored(&scratch, id, h.route.clone());
    assert_eq!(
        Client::new(h.route.clone())
            .run(id, &Harness::request(&scratch.0), &storage)
            .await
            .err(),
        Some(Error::Auth)
    );
    assert_eq!(h.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn hosted_lost_lease_response_rerequests_and_short_cap_stops_before_upload() {
    let h = Harness::new(Behavior::Normal).await;
    h.drop_lease.store(true, Ordering::SeqCst);
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let storage = stored(&scratch, id, h.route.clone());
    let (channel, _) = Client::new(h.route.clone())
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .unwrap();
    drop(channel);
    assert_eq!(h.requests.lock().unwrap().len(), 2);
    assert_eq!(h.tokens.load(Ordering::SeqCst), 1);
    h.broker.lock().unwrap().knobs.max_s = Some(5);
    let id2 = Uuid::now_v7();
    storage
        .create(id2, 30, None, Some("test".into()), false)
        .unwrap();
    storage.hosted_route(id2, h.route.clone()).unwrap();
    assert_eq!(
        Client::new(h.route.clone())
            .run(id2, &Harness::request(&scratch.0), &storage)
            .await
            .err(),
        Some(Error::Short)
    );
    assert_eq!(h.tokens.load(Ordering::SeqCst), 1);
    Client::new(h.route.clone()).release(id2).await.unwrap();
    assert!(h
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .ends_with("/release"));
}

#[tokio::test]
async fn hosted_salt_keeps_domain_separated_hashes_without_a_file() {
    let scratch = Scratch::new();
    let storage = test_storage(&scratch.0.join("state")).unwrap();
    let salt = storage.hosted_salt.get().await.unwrap();
    let ws = keyed_hash(&salt, "ck-ws-v1", scratch.0.to_str().unwrap());
    let repo = keyed_hash(&salt, "ck-repo-v1", scratch.0.to_str().unwrap());
    assert_eq!(ws.len(), 43);
    assert_ne!(ws, repo);
    assert!(!scratch.0.join("state/hosted-salt").exists());
    // Placement hashes the resolved path, so every spelling is one checkout.
    let spelled = format!("{}/.", scratch.0.display());
    let paths = crate::snapshot::CapturedPaths::resolve(&spelled, &spelled).unwrap();
    assert_eq!(keyed_hash(&salt, "ck-ws-v1", &paths.workspace), ws);
    assert_eq!(
        keyed_hash(&salt, "ck-repo-v1", &paths.repository_root),
        repo
    );
}

#[test]
fn checkout_copy_hashes_preserve_copy_one_and_separate_stable_copies() {
    let scratch = Scratch::new();
    let salt = [13; 32];
    let path = scratch.0.to_str().unwrap();
    let hashes = crate::storage::checkout_copies::workspace_hashes(&salt, path);
    assert_eq!(hashes[0], keyed_hash(&salt, "ck-ws-v1", path));
    assert_eq!(
        hashes
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        4
    );
    let spelled = format!("{}/.", scratch.0.display());
    let paths = crate::snapshot::CapturedPaths::resolve(&spelled, &spelled).unwrap();
    let again = crate::storage::checkout_copies::workspace_hashes(&salt, &paths.workspace);
    assert_eq!(again, hashes);
}

async fn seed_running(h: &Harness, scratch: &Scratch, terminal: Option<TerminalRecord>, id: Uuid) {
    let storage = stored(scratch, id, h.route.clone());
    let (_, lease) = Client::new(h.route.clone())
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .unwrap();
    storage
        .hosted_update(id, |s| {
            s.lease(&lease);
            s.terminal = terminal;
        })
        .unwrap();
}

async fn terminal(mut stream: crate::JobStream) -> TerminalRecord {
    let record = tokio::time::timeout(Duration::from_secs(30), stream.records.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match record {
        StreamRecord::Terminal(t) => t,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn hosted_route_survives_switch_flip_restart_cancel_status_and_attach() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    seed_running(&h, &scratch, None, id).await;
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let config = Config {
        runner_instance: "other".into(),
        ..Config::default()
    };
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    let t = terminal(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(t.outcome, Outcome::Exit { code: 23 });
    let state = motor.hosted_state(id).unwrap();
    assert_eq!(state.billing, BillingStatus::Available);
    assert_eq!(state.billed_vcpu_ms, Some(6001));
    assert_eq!(
        motor
            .job_status(id)
            .await
            .unwrap()
            .terminal
            .unwrap()
            .outcome,
        t.outcome
    );
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert!(h
        .requests
        .lock()
        .unwrap()
        .iter()
        .skip(1)
        .all(|p| p.ends_with("/reattach")));
}

#[tokio::test]
async fn hosted_quiet_detach_joins_owner_and_host_drop_reconnects_without_auth_contention() {
    let h = Harness::new(Behavior::QuietAttach).await;
    h.run_gate.send_replace(false);
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    seed_running(&h, &scratch, None, id).await;
    test_storage(&scratch.0.join("state"))
        .unwrap()
        .hosted_update(id, |s| s.mark_run_sent())
        .unwrap();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let mut lifecycle = h.attach_lifecycle.subscribe();
    let mut first = motor.attach(AttachRequest::new(id, 0)).unwrap();
    tokio::time::timeout(Duration::from_secs(5), lifecycle.wait_for(|s| s.2 == 1))
        .await
        .expect("first caller must reach the host")
        .unwrap();
    tokio::task::yield_now().await;
    // Closing the caller's receiver must not depend on also dropping the
    // separate cancellation wake sender stored in JobStream.
    first.records.close();
    drop(first);
    let mut second = motor.attach(AttachRequest::new(id, 0)).unwrap();
    motor.job_status(id).await.unwrap();
    assert_eq!(*lifecycle.borrow(), (1, 0, 1));
    assert_eq!(h.tokens.load(Ordering::SeqCst), 2);
    assert_eq!(
        h.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with("/reattach"))
            .count(),
        1
    );
    h.drop_follow.send_replace(1);
    tokio::time::timeout(Duration::from_secs(15), lifecycle.wait_for(|s| s.2 == 2))
        .await
        .expect("one owner reconnect must replace the dropped relay")
        .unwrap();
    assert_eq!(lifecycle.borrow().1, 1);
    assert_eq!(h.tokens.load(Ordering::SeqCst), 3);
    h.run_gate.send_replace(true);
    let record = tokio::time::timeout(Duration::from_secs(5), second.records.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let StreamRecord::Output(output) = record else {
        panic!("expected live output, got {record:?}");
    };
    assert_eq!(output.seq, 0);
    assert_eq!(output.stream, OutputStream::Stdout);
    assert_eq!(output.bytes.0, b"live after reattach\n");
    assert_eq!(terminal(second).await.outcome, Outcome::Exit { code: 23 });
    assert_eq!(
        motor.hosted_state(id).unwrap().billing,
        BillingStatus::Available
    );
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        h.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.ends_with("/reattach"))
            .count(),
        2
    );
}

#[tokio::test]
async fn hosted_missing_settlement_retries_with_backoff_and_preserves_real_exit_until_expiry() {
    let h = Harness::new(Behavior::DropTerminal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    seed_running(&h, &scratch, None, id).await;
    let storage = test_storage(&scratch.0.join("state")).unwrap();
    storage
        .hosted_update(id, |state| state.mark_run_sent())
        .unwrap();
    drop(storage);
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let mut caller = motor.attach(AttachRequest::new(id, 0)).unwrap();
    let mut lifecycle = h.attach_lifecycle.subscribe();
    let began = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(15), lifecycle.wait_for(|s| s.2 == 3))
        .await
        .unwrap()
        .unwrap();
    assert!(
        began.elapsed() >= Duration::from_secs(3),
        "one- then two-second backoff must separate failed settlement replays"
    );
    let state = motor.hosted_state(id).unwrap();
    let expected = state.terminal.unwrap();
    assert_eq!(expected.job_id, id);
    assert_eq!(expected.outcome, Outcome::Exit { code: 23 });
    assert_eq!(state.billing, BillingStatus::Pending);
    let early = match caller.records.try_recv() {
        Ok(Ok(StreamRecord::Terminal(terminal))) => {
            assert_eq!(terminal, expected, "replays must not invent a terminal");
            assert!(
                caller.records.try_recv().is_err(),
                "replays must not duplicate the terminal"
            );
            Some(terminal)
        }
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => None,
        other => panic!("unexpected record during settlement replay: {other:?}"),
    };
    let result = if let Some(terminal) = early {
        terminal
    } else {
        let record = tokio::time::timeout(Duration::from_secs(15), caller.records.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let StreamRecord::Terminal(terminal) = record else {
            panic!("real terminal missing during pending settlement")
        };
        terminal
    };
    assert_eq!(result, expected);
    assert_eq!(
        motor.hosted_state(id).unwrap().billing,
        BillingStatus::Pending
    );
    motor.expire_hosted_result_for_test(id);
    tokio::time::timeout(Duration::from_secs(15), motor.wait_hosted_cleanup(id))
        .await
        .unwrap();
    assert_eq!(
        motor.hosted_state(id).unwrap().billing,
        BillingStatus::Unavailable
    );
    assert_eq!(h.attach_lifecycle.borrow().2, 3);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert!(
        caller.records.try_recv().is_err(),
        "settlement must not deliver a second terminal"
    );
    let replay = terminal(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(replay, result);
    drop(caller);
    motor.close().await;
}

#[tokio::test]
async fn hosted_finished_without_terminal_is_outcome_unknown() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    seed_running(&h, &scratch, None, id).await;
    h.finished.store(true, Ordering::SeqCst);
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    assert_eq!(
        terminal(motor.attach(AttachRequest::new(id, 0)).unwrap())
            .await
            .outcome,
        Outcome::OutcomeUnknown
    );
    assert_eq!(
        motor.hosted_state(id).unwrap().billing,
        BillingStatus::Unavailable
    );
}

#[tokio::test]
async fn hosted_invalid_requests_refuse_before_snapshot_lease_or_ssh() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    for (request, code) in [
        (
            RunRequest::new("/home/missing", "/home/missing", "/home/missing", "true"),
            "hosted_no_timeout",
        ),
        (
            RunRequest::new("/tmp/missing", "/tmp/missing", "/tmp/missing", "true")
                .with_timeout(30),
            "hosted_path_outside_roots",
        ),
    ] {
        let stream = motor.run(request).unwrap();
        let id = stream.job_id;
        assert!(matches!(
            terminal(stream).await.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        ));
        let state = motor.hosted_state(id).unwrap();
        assert!(state.hosted_no_fallback);
        assert_eq!(state.hosted_code.as_deref(), Some(code));
    }
    motor.status().await;
    assert_eq!(h.requests.lock().unwrap().len(), 0);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn hosted_invalid_memory_refuses_before_snapshot_lease_or_ssh() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut config = h.config();
    config.memory_sizes = true;
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    for memory in [0, 1025, 4097, 263168, 9_007_199_254_740_992] {
        let mut request =
            RunRequest::new("/home/missing", "/home/missing", "/home/missing", "true")
                .with_timeout(30);
        request.memory_mib = Some(memory);
        let t = terminal(motor.run(request).unwrap()).await;
        assert_eq!(
            t.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        );
        assert_eq!(t.ran, Some(Ran::None));
        let detail = t.refusal_detail.unwrap();
        assert!(detail.contains(&format!("memory_mib={memory}")), "{detail}");
    }
    assert!(h.requests.lock().unwrap().is_empty());
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}

// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[tokio::test]
async fn memory_switch_refuses_explicit_sizes_before_any_contact() {
    let h = Harness::new(Behavior::Normal).await;
    for platform in [
        None,
        Some(Platform::Linux),
        Some(Platform::Windows),
        Some(Platform::Macos),
    ] {
        let scratch = Scratch::new();
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let mut config = h.config();
        config.memory_sizes = false;
        let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
        let mut request =
            RunRequest::new("/home/missing", "/home/missing", "/home/missing", "true")
                .with_timeout(30)
                .with_memory_mib(4096);
        request.platform = platform;
        let result = terminal(motor.run(request).unwrap()).await;
        assert_eq!(
            result.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        );
        assert_eq!(result.ran, Some(Ran::None));
        let detail = result.refusal_detail().unwrap();
        assert!(
            detail.starts_with(
                "hosted_request_rejected: memory_mib requires exec-remote-memory/v1; \
                 memory_sizes is disabled"
            ) && detail.contains("set `memory_sizes` to `true`"),
            "{detail}"
        );
        assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    }
    assert!(h.requests.lock().unwrap().is_empty());
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stated_memory_reaches_the_lease_and_its_verified_token() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let storage = stored(&scratch, id, h.route.clone());
    let request = Harness::request(&scratch.0).with_memory_mib(6144);
    let (_connection, _lease) = Client::new(h.route.clone())
        .run(id, &request, &storage)
        .await
        .unwrap();
    let bodies = h.lease_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let sent: LeaseRequest = serde_json::from_slice(&bodies[0]).unwrap();
    assert_eq!(sent.mem_mib, Some(6144));
}

#[cfg(unix)]
#[tokio::test]
async fn hosted_home_requests_refuse_escaping_symlinks_before_snapshot_or_contact() {
    let h = Harness::new(Behavior::Normal).await;
    let (scratch, repo) = super::boat_tests::committed_repo();
    let escape = repo.join("escape");
    std::os::unix::fs::symlink("/", &escape).unwrap();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let state = scratch.0.join("state");
    let motor = test_motor(h.config(), &state, ssh.clone()).unwrap();
    for field in ["workspace_key", "repository_root", "cwd", "sibling"] {
        let mut request = RunRequest::new("/home/u/repo", "/home/u/repo", "/home/u/repo", "true")
            .with_timeout(60);
        let path = escape.to_str().unwrap().to_owned();
        match field {
            "workspace_key" => request.workspace_key = path,
            "repository_root" => request.repository_root = path,
            "cwd" => request.cwd = path,
            _ => request.siblings.push(path),
        }
        assert_eq!(validate(&request), Err(Error::Path), "{field}");
        let stream = motor.run(request).unwrap();
        let id = stream.job_id;
        assert!(matches!(
            terminal(stream).await.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        ));
        let route = motor.hosted_state(id).unwrap();
        assert!(route.hosted_no_fallback && !route.lease_attempted);
        assert_eq!(
            route.hosted_code.as_deref(),
            Some("hosted_path_outside_roots")
        );
    }
    assert!(!state.join("spools").exists());
    assert!(h.requests.lock().unwrap().is_empty());
    assert!(h.frames.lock().unwrap().is_empty());
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}

// This test sends leases for a real checkout and literal siblings; executing /home checkouts needs a tenant VM test.
// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[tokio::test]
async fn hosted_home_and_mixed_siblings_preserve_lease_body_and_spill_policy() {
    let h = Harness::new(Behavior::Normal).await;
    let (scratch, repo) = super::boat_tests::committed_repo();
    let storage = Arc::new(test_storage(&scratch.0.join("state")).unwrap());
    for policy in ["fleet", "hosted", "gate", "network", "repository"] {
        for timeout in [7200, 7201] {
            let mut baseline = None;
            for siblings in [
                vec!["/Users/u/lib".into()],
                vec!["/home/u/lib".into()],
                vec!["/Users/u/lib".into(), "/home/u/lib".into()],
            ] {
                let id = Uuid::now_v7();
                let mut route = h.route.clone();
                route.fleet_routed = matches!(policy, "fleet" | "gate" | "network");
                route.fleet_no_spill = matches!(policy, "gate" | "network");
                route.repository_routed = policy == "repository";
                route.hosted_test = policy == "hosted";
                storage
                    .create(id, 30, None, None, policy == "gate")
                    .unwrap();
                storage.hosted_route(id, route.clone()).unwrap();
                let mut request = Harness::request(&repo)
                    .with_timeout(timeout)
                    .with_siblings(siblings);
                if policy == "network" {
                    request = request.with_network(Network::Outbound);
                }
                validate(&request).unwrap();
                let (channel, _) = Client::new(route)
                    .run(id, &request, &storage)
                    .await
                    .unwrap();
                assert_eq!(channel.platforms, vec!["linux"]);
                let mut body: serde_json::Value =
                    serde_json::from_slice(h.lease_bodies.lock().unwrap().last().unwrap()).unwrap();
                assert_eq!(body["allow_spill"], matches!(policy, "fleet" | "hosted"));
                let fields = body.as_object_mut().unwrap();
                fields.remove("job_id");
                fields.remove("requester_jwk");
                assert_eq!(fields.remove("queue_key"), Some(id.to_string().into()));
                if let Some(expected) = &baseline {
                    assert_eq!(&body, expected, "{policy}, {timeout}");
                } else {
                    baseline = Some(body);
                }
                // This fixture stops at connecting, before the runner could
                // write a terminal. End each job so the next uses the same
                // checkout hash and only the sibling spelling changes.
                drop(channel);
                storage
                    .local_terminal(TerminalRecord::new(
                        id,
                        Outcome::RefusedBeforeStart {
                            reason: RefusalReason::RequestRejected,
                        },
                        0,
                        0,
                        0,
                    ))
                    .unwrap();
            }
        }
    }
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 30);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
}

// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[tokio::test]
async fn return_paths_hosted_limits_refuse_before_lease_and_keep_no_fallback() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    for returns in [
        crate::ReturnOptions {
            return_paths: vec!["/home/missing/out".into()],
            return_max_bytes: RETURN_MAX_BYTES + 1,
            return_chunked: false,
        },
        crate::ReturnOptions {
            return_paths: vec!["/home/missing/out".into(); 65],
            return_max_bytes: 1,
            return_chunked: false,
        },
        crate::ReturnOptions {
            return_paths: vec![format!("/home/missing/{}", "x".repeat(4096))],
            return_max_bytes: 1,
            return_chunked: false,
        },
        crate::ReturnOptions {
            return_paths: vec!["/home/elsewhere/out".into()],
            return_max_bytes: 1,
            return_chunked: false,
        },
    ] {
        let stream = motor
            .run_with_returns(
                RunRequest::new("/home/missing", "/home/missing", "/home/missing", "true")
                    .with_timeout(30),
                returns,
            )
            .unwrap();
        let id = stream.job_id;
        let t = terminal(stream).await;
        assert_eq!(
            t.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        );
        let state = motor.hosted_state(id).unwrap();
        assert!(state.hosted_no_fallback);
        assert_eq!(state.hosted_code.as_deref(), Some("return_paths_exceeded"));
    }
    assert_eq!(h.requests.lock().unwrap().len(), 0);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn return_paths_hosted_failure_is_stored_without_changing_remote_terminal() {
    let h = Harness::new(Behavior::ReturnCapFailure).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    seed_running(&h, &scratch, None, id).await;
    let storage = crate::hosted_salt::tests::storage(&scratch.0.join("state")).unwrap();
    storage
        .return_requested(id, vec!["/home/test/repo/out".into()])
        .unwrap();
    storage.shutdown().unwrap();
    drop(storage);
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let t = terminal(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(t.outcome, Outcome::Exit { code: 23 });
    assert_eq!(t.ran, Some(Ran::Remote));
    let result = motor.return_result(id).unwrap();
    assert_eq!(result.returned_files, None);
    assert_eq!(
        result.return_paths_failed,
        Some(ReturnPathsFailed {
            measured_bytes: 2,
            cap_bytes: 1,
            cause: ReturnFailureCause::OverCap
        })
    );
    let replayed = terminal(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(replayed, t);
    assert_eq!(motor.return_result(id), Some(result));
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
}

// This ignored test snapshots a real repository below the current checkout.
// Hosted workspace paths must be under /Users or /home, so it requires a checkout
// in one of those roots; the ordinary tests work from any checkout location.
#[tokio::test]
#[ignore = "requires checkout under /Users or /home"]
async fn hosted_real_snapshot_lost_run_ack_never_resubmits_and_refusals_release() {
    let (scratch, repo) =
        Scratch::with_checkout_under(&Path::new(env!("CARGO_MANIFEST_DIR")).join("target"));
    std::fs::create_dir_all(&repo).unwrap();
    assert!(allowed_path(&std::fs::canonicalize(&repo).unwrap()));
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--initial-branch=main"]);
    std::fs::write(repo.join("source"), "hello\n").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "-m",
        "initial",
    ]);
    for behavior in [
        Behavior::DropRunAck,
        Behavior::Refuse("host_full"),
        Behavior::Refuse("auth"),
        Behavior::Refuse("capacity"),
        Behavior::ConnectFailure,
        Behavior::DropHave,
        Behavior::Normal,
    ] {
        let h = Harness::new(behavior).await;
        if matches!(behavior, Behavior::Refuse("capacity")) {
            h.release_admitted.store(true, Ordering::SeqCst);
        }
        if matches!(behavior, Behavior::DropRunAck) {
            h.broker.lock().unwrap().knobs.max_s = Some(30);
        }
        if matches!(behavior, Behavior::Normal) {
            h.broker.lock().unwrap().knobs.max_s = Some(5);
        }
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let root = scratch.0.join(format!("state-{}", Uuid::now_v7()));
        let motor = test_motor(h.config(), &root, ssh.clone()).unwrap();
        let mut request = Harness::request(&repo).with_timeout(120);
        if matches!(behavior, Behavior::ConnectFailure) {
            // A server that can't be reached is tried until this ends.
            request.queue_wait_limit_s = Some(3);
        }
        let stream = motor.run(request).unwrap();
        let id = stream.job_id;
        let t = terminal(stream).await;
        let state = motor.hosted_state(id).unwrap();
        if matches!(behavior, Behavior::DropRunAck) {
            assert_eq!(t.outcome, Outcome::Exit { code: 23 });
            assert_eq!(state.billing, BillingStatus::Available);
            assert_eq!(h.runs.load(Ordering::SeqCst), 1);
            let frames = h.frames.lock().unwrap();
            let run = frames
                .iter()
                .find_map(|f| if let Frame::Run(r) = f { Some(r) } else { None })
                .unwrap();
            assert_eq!(run.timeout, Some(30));
            assert_eq!(run.weight_hint, Some(2));
            drop(frames);
            assert_eq!(
                h.frames
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|f| matches!(f, Frame::Run(_)))
                    .count(),
                1
            );
            assert!(!h
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.ends_with("/release")));
        } else if matches!(behavior, Behavior::Refuse("capacity")) {
            assert_eq!(t.outcome, Outcome::Exit { code: 23 });
            assert_eq!(state.billing, BillingStatus::Available);
            assert!(!state.hosted_no_fallback);
            assert_eq!(h.runs.load(Ordering::SeqCst), 0);
            assert!(h
                .requests
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.ends_with("/reattach")));
        } else {
            assert!(
                matches!(t.outcome, Outcome::RefusedBeforeStart { .. }),
                "{t:?}"
            );
            assert!(state.hosted_no_fallback);
            if matches!(behavior, Behavior::ConnectFailure | Behavior::DropHave) {
                assert_eq!(
                    h.requests
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|p| p.as_str() == "/v1/leases")
                        .count(),
                    if matches!(behavior, Behavior::DropHave) {
                        3
                    } else {
                        1
                    }
                );
                assert_eq!(state.hosted_code.as_deref(), Some("hosted_connect_failed"));
            }
            assert_eq!(h.runs.load(Ordering::SeqCst), 0);
            assert!(h
                .requests
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .ends_with("/release"));
        }
        assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn lease_platform_is_architecture_qualified() {
    assert_eq!(lease_platform(None), Ok("linux-x64"));
    assert_eq!(lease_platform(Some(&Platform::Linux)), Ok("linux-x64"));
    assert_eq!(lease_platform(Some(&Platform::Macos)), Ok("macos-arm64"));
    assert_eq!(lease_platform(Some(&Platform::Windows)), Ok("windows-x64"));
}

// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[test]
fn cloud_hmac_and_client_request_bodies_match_canonical_lease_vector() {
    let v: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/lease.json"
    ))
    .unwrap();
    let tokens: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/job-tokens.json"
    ))
    .unwrap();
    let decode_hex = |text: &str| -> [u8; 32] {
        text.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| u8::from_str_radix(std::str::from_utf8(bytes).unwrap(), 16).unwrap())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap()
    };
    let salt = decode_hex(v["hash_derivation"]["test_only_salt_hex"].as_str().unwrap());
    let workspace = keyed_hash_input(
        &salt,
        v["hash_derivation"]["workspace_input"].as_str().unwrap(),
    );
    let repo = keyed_hash_input(&salt, v["hash_derivation"]["repo_input"].as_str().unwrap());
    assert_eq!(workspace, v["request"]["body"]["workspace_key_hash"]);
    assert_eq!(repo, v["request"]["body"]["repo_hash"]);
    let key = SigningKey::from_bytes(&decode_hex(
        tokens["test_only_requester_seed_hex"].as_str().unwrap(),
    ));
    let request = RunRequest::new(
        "/home/test/workspace",
        "/home/test/workspace/repo",
        "/home/test/workspace",
        "true",
    )
    .with_platform(Platform::Linux)
    .with_weight_hint(v["request"]["body"]["vcpus"].as_u64().unwrap() as u32)
    .with_timeout(v["request"]["body"]["timeout_s"].as_u64().unwrap())
    .with_network(Network::Outbound);
    let id = Uuid::parse_str(v["request"]["body"]["job_id"].as_str().unwrap()).unwrap();
    let body = lease_body(
        id,
        &request,
        (workspace, repo),
        Some(serde_json::from_value(v["request"]["body"]["placement_hint"].clone()).unwrap()),
        serde_json::from_value(v["request"]["body"]["avoid_host"].clone()).unwrap(),
        RequesterJwk::from_key(&key.verifying_key()),
        // An ordinary spilled lease, as `Client::run` builds it for a job that
        // was not routed to hosted runners by repository.
        Some(true),
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&body).unwrap(), v["request"]["body"]);
    // Path hashes are supplied separately; caller and sibling roots must not change the other lease fields.
    for prefix in ["/Users", "/home"] {
        for siblings in [
            vec![format!("{prefix}/test/lib")],
            vec!["/Users/test/lib".into(), "/home/test/lib".into()],
        ] {
            let mut equivalent = request.clone();
            equivalent.workspace_key = format!("{prefix}/test/workspace");
            equivalent.repository_root = format!("{prefix}/test/workspace/repo");
            equivalent.cwd = format!("{prefix}/test/workspace");
            equivalent.siblings = siblings;
            validate(&equivalent).unwrap();
            let equivalent_body = lease_body(
                id,
                &equivalent,
                (body.workspace_key_hash.clone(), body.repo_hash.clone()),
                body.placement_hint.clone(),
                body.avoid_host.clone(),
                body.requester_jwk.clone(),
                body.allow_spill,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(equivalent_body).unwrap(),
                v["request"]["body"]
            );
        }
    }
    // The broker's lease hash takes the fields in this order, and
    // `avoid_host` comes right after `placement_hint`. ck-motor sends
    // `allow_spill` where the hash places it, before `requester_jwk`; the
    // broker accepts members in any order.
    let text = serde_json::to_string(&body).unwrap();
    let positions: Vec<_> = [
        "job_id",
        "vcpus",
        "platform",
        "net",
        "workspace_key_hash",
        "repo_hash",
        "placement_hint",
        "avoid_host",
        "timeout_s",
        "allow_spill",
        "requester_jwk",
    ]
    .iter()
    .map(|key| text.find(&format!("\"{key}\":")).unwrap())
    .collect();
    assert!(positions.is_sorted(), "{text}");
    assert_eq!(
        serde_json::to_value(reattach_body(&key)).unwrap(),
        v["reattach"]["request"]["body"]
    );
    assert_eq!(
        serde_json::to_value(ReleaseRequest::default()).unwrap(),
        v["release"]["request"]["body"]
    );
}

#[tokio::test]
async fn hosted_job_released_stops_reattaching_without_resubmitting() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    seed_running(&h, &scratch, None, id).await;
    Client::new(h.route.clone()).release(id).await.unwrap();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let result = terminal(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    // The seeded lease never sent Run, so the released booking proves the job
    // never started. A release after Run stays may-have-run; that case is in
    // motor::hosted_released_tests.
    assert_eq!(
        result.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::LostToRestart
        }
    );
    assert_eq!(
        motor.hosted_state(id).unwrap().billing,
        BillingStatus::Unavailable
    );
    assert_eq!(
        h.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with("/reattach"))
            .count(),
        1
    );
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}

// Repeating a lease after an update or a key rotation must not change its
// identity. This projection is only used to compare with the broker's hashes.
pub(crate) fn canonical_lease_bytes(body: &motor_lease::LeaseRequest) -> String {
    let mut body = body.clone();
    body.client = None;
    body.wait_s = None;
    let wire = serde_json::to_string(&body).unwrap();
    let requester = format!(
        ",\"requester_jwk\":{}",
        serde_json::to_string(&body.requester_jwk).unwrap()
    );
    assert!(wire.contains(&requester));
    wire.replacen(&requester, "", 1)
}

fn assert_client_lease_body_and_hash(body_bytes: &str, expected_hash: &str) {
    let expected: motor_lease::LeaseRequest = serde_json::from_str(body_bytes).unwrap();
    assert_eq!(expected.platform, "linux-x64");
    let mut request = RunRequest::new(
        "/home/test/repo",
        "/home/test/repo",
        "/home/test/repo",
        "true",
    )
    .with_platform(Platform::Linux)
    .with_timeout(expected.timeout_s)
    .with_weight_hint(expected.vcpus);
    if expected.net {
        request.network = Some(Network::Outbound);
    }
    let body = lease_body(
        Uuid::parse_str(&expected.job_id).unwrap(),
        &request,
        (
            expected.workspace_key_hash.clone(),
            expected.repo_hash.clone(),
        ),
        expected.placement_hint.clone(),
        expected.avoid_host.clone(),
        expected.requester_jwk.clone(),
        expected.allow_spill,
    )
    .unwrap();
    assert_eq!(body, expected);
    assert_eq!(
        motor_lease::sha256_hex(canonical_lease_bytes(&body).as_bytes()),
        expected_hash,
        "lease hash for {}",
        expected.job_id
    );
}

#[test]
fn cloud_explicit_only_lease_bodies_match_the_pinned_hashes() {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/explicit-only-leases.json"
    ))
    .unwrap();
    let exchanges = vector["exchanges"].as_array().unwrap();
    assert_eq!(exchanges.len(), 2);
    for exchange in exchanges {
        assert_client_lease_body_and_hash(
            exchange["request"]["body_bytes"].as_str().unwrap(),
            exchange["lease_hash"].as_str().unwrap(),
        );
    }
}

#[test]
fn derived_non_null_placement_hint_lease_body_matches_the_cross_check_hash() {
    // This body is a derived cross-check, not a CLOUD lease-route exchange.
    let body_bytes = r#"{"job_id":"019e4567-89ab-7cde-8012-3456789abcd8","vcpus":2,"platform":"linux-x64","net":true,"workspace_key_hash":"WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW","repo_hash":"RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRR","placement_hint":{"host":"staging-fra-1","vm":"t1"},"avoid_host":null,"timeout_s":100,"requester_jwk":{"kty":"OKP","crv":"Ed25519","x":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"},"allow_spill":true}"#;
    assert_client_lease_body_and_hash(
        body_bytes,
        "bf25b1ca5d91ce3edfb35e7bf66efb259bb5b2877e4e3fc870b090d23b1f1282",
    );
}

#[test]
fn cloud_no_spill_request_serializes_to_the_exact_canonical_bytes_and_hash() {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/no-spill-lease.json"
    ))
    .unwrap();
    let expected: motor_lease::LeaseRequest =
        serde_json::from_str(vector["request"]["body_bytes"].as_str().unwrap()).unwrap();
    let mut request = RunRequest::new(
        "/home/test/repo",
        "/home/test/repo",
        "/home/test/repo",
        "true",
    )
    .with_platform(Platform::Linux)
    .with_timeout(expected.timeout_s)
    .with_weight_hint(expected.vcpus);
    if expected.net {
        request.network = Some(Network::Outbound);
    }
    let body = lease_body(
        Uuid::parse_str(&expected.job_id).unwrap(),
        &request,
        (
            expected.workspace_key_hash.clone(),
            expected.repo_hash.clone(),
        ),
        expected.placement_hint.clone(),
        expected.avoid_host.clone(),
        expected.requester_jwk.clone(),
        Some(false),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&body).unwrap(),
        vector["request"]["body"]
    );
    let canonical = canonical_lease_bytes(&body);
    assert_eq!(canonical, vector["canonical_lease_bytes"].as_str().unwrap());
    assert_eq!(
        motor_lease::sha256_hex(canonical.as_bytes()),
        vector["lease_hash"]
    );
    let mut changed = body.clone();
    changed.requester_jwk =
        motor_lease::RequesterJwk::from_key(&SigningKey::from_bytes(&[8; 32]).verifying_key());
    assert_eq!(
        canonical_lease_bytes(&changed),
        canonical,
        "Requester rotation is not part of the lease hash"
    );
    changed.allow_spill = None;
    let absent = canonical_lease_bytes(&changed);
    changed.allow_spill = Some(true);
    let spill = canonical_lease_bytes(&changed);
    assert_ne!(
        absent, spill,
        "An absent member and true project to different lease-hash inputs"
    );
    assert_ne!(absent, canonical);
    assert_ne!(spill, canonical);
}

#[test]
fn non_null_hint_keeps_the_pinned_broker_canonical_member_order() {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/no-spill-lease.json"
    ))
    .unwrap();
    let mut body: motor_lease::LeaseRequest =
        serde_json::from_str(vector["request"]["body_bytes"].as_str().unwrap()).unwrap();
    body.placement_hint = Some(Placement {
        host: "control-host".into(),
        vm: Some("t1".into()),
    });
    // This variant derives a non-null hint from the no-spill vector. Preserve its
    // projection order without claiming a broker-supplied hash for this variant.
    let expected = vector["canonical_lease_bytes"].as_str().unwrap().replace(
        "\"placement_hint\":null",
        "\"placement_hint\":{\"host\":\"control-host\",\"vm\":\"t1\"}",
    );
    let canonical = canonical_lease_bytes(&body);
    assert_eq!(canonical, expected);
    assert_ne!(
        motor_lease::sha256_hex(canonical.as_bytes()),
        vector["lease_hash"]
    );
}

#[test]
fn cloud_queue_key_request_serializes_to_the_exact_canonical_bytes_and_hash() {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/queue-key-lease.json"
    ))
    .unwrap();
    let expected: LeaseRequest =
        serde_json::from_value(vector["granted"]["request"]["body"].clone()).unwrap();
    let mut request = RunRequest::new("/home/test", "/home/test", "/home/test", "true")
        .with_platform(Platform::Linux)
        .with_timeout(expected.timeout_s)
        .with_weight_hint(expected.vcpus);
    request.network = Some(Network::Outbound);
    request.memory_mib = expected.mem_mib;
    let mut body = lease_body(
        expected.job_id.parse().unwrap(),
        &request,
        (
            expected.workspace_key_hash.clone(),
            expected.repo_hash.clone(),
        ),
        expected.placement_hint.clone(),
        expected.avoid_host.clone(),
        expected.requester_jwk.clone(),
        expected.allow_spill,
    )
    .unwrap();
    body.queue_key.clone_from(&expected.queue_key);
    assert_eq!(body, expected);
    assert_eq!(invalid_lease_field(&body), None);
    let canonical = canonical_lease_bytes(&body);
    assert_eq!(canonical, vector["canonical_lease_bytes"].as_str().unwrap());
    assert_eq!(
        motor_lease::sha256_hex(canonical.as_bytes()),
        vector["lease_hash"]
    );

    // The pinned vector has no Boat placement. Add one to check the relative
    // wire order, and leave memory unstated to exercise that serializer path.
    body.placement = Some(motor_lease::LeasePlacement::Boat);
    body.mem_mib = None;
    let wire = serde_json::to_string(&body).unwrap();
    let requester = serde_json::to_string(&body.requester_jwk).unwrap();
    assert!(wire.ends_with(&format!(
        ",\"requester_jwk\":{requester},\"allow_spill\":true,\"placement\":\"boat\",\"queue_key\":\"build.A_1-\"}}"
    )));
    body.queue_key = None;
    assert!(!serde_json::to_string(&body)
        .unwrap()
        .contains("\"queue_key\""));
}

/// CLOUD's `no-host-fits-lease.json` records a 16-vCPU repository-routed lease
/// (`allow_spill: false`) and its lease hash; ck-motor's body for the same job
/// has the same members and the same hash.
#[test]
fn cloud_no_host_fits_request_matches_the_vector_body_and_hash() {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/no-host-fits-lease.json"
    ))
    .unwrap();
    let expected: motor_lease::LeaseRequest =
        serde_json::from_str(vector["request"]["body_bytes"].as_str().unwrap()).unwrap();
    assert_eq!(expected.allow_spill, Some(false));
    let mut request = RunRequest::new(
        "/home/test/repo",
        "/home/test/repo",
        "/home/test/repo",
        "true",
    )
    .with_platform(Platform::Linux)
    .with_timeout(expected.timeout_s)
    .with_weight_hint(expected.vcpus);
    if expected.net {
        request.network = Some(Network::Outbound);
    }
    let body = lease_body(
        Uuid::parse_str(&expected.job_id).unwrap(),
        &request,
        (
            expected.workspace_key_hash.clone(),
            expected.repo_hash.clone(),
        ),
        expected.placement_hint.clone(),
        expected.avoid_host.clone(),
        expected.requester_jwk.clone(),
        Some(false),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&body).unwrap(),
        vector["request"]["body"]
    );
    assert_eq!(
        motor_lease::sha256_hex(canonical_lease_bytes(&body).as_bytes()),
        vector["lease_hash"]
    );
}

#[test]
fn cloud_stated_memory_lease_body_hash_and_stored_bytes_match_vectors() {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/stated-memory-lease.json"
    ))
    .unwrap();
    let malformed: LeaseRequest =
        serde_json::from_value(vector["malformed"]["request"]["body"].clone()).unwrap();
    assert_eq!(invalid_lease_field(&malformed), Some("mem_mib"));
    let mut null_memory = vector["stated"]["request"]["body"].clone();
    null_memory["mem_mib"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<LeaseRequest>(null_memory).is_err());
    for name in ["stated", "raised", "no_host_fits"] {
        let exchange = &vector[name];
        let expected = &exchange["request"]["body"];
        let mut request = RunRequest::new(
            "/home/test/repo",
            "/home/test/repo",
            "/home/test/repo",
            "true",
        )
        .with_platform(Platform::Linux)
        .with_timeout(100)
        .with_weight_hint(4);
        request.network = Some(Network::Outbound);
        request.memory_mib = expected["mem_mib"].as_u64();
        let body = lease_body(
            Uuid::parse_str(expected["job_id"].as_str().unwrap()).unwrap(),
            &request,
            (
                expected["workspace_key_hash"].as_str().unwrap().into(),
                expected["repo_hash"].as_str().unwrap().into(),
            ),
            serde_json::from_value(expected["placement_hint"].clone()).unwrap(),
            None,
            serde_json::from_value(expected["requester_jwk"].clone()).unwrap(),
            Some(false),
        )
        .unwrap();
        // Encode the vector's fields in its recorded order, independently of
        // LeaseRequest's serializer. The vector has no compact body_bytes member.
        let fields = [
            "job_id",
            "vcpus",
            "platform",
            "net",
            "workspace_key_hash",
            "repo_hash",
            "placement_hint",
            "avoid_host",
            "timeout_s",
            "requester_jwk",
            "allow_spill",
            "mem_mib",
        ];
        let members: Vec<_> = fields
            .into_iter()
            .map(|field| {
                let value = if field == "requester_jwk" {
                    let jwk: RequesterJwk =
                        serde_json::from_value(expected[field].clone()).unwrap();
                    serde_json::to_string(&jwk).unwrap()
                } else {
                    serde_json::to_string(&expected[field]).unwrap()
                };
                format!("\"{field}\":{value}")
            })
            .collect();
        let wire = serde_json::to_vec(&body).unwrap();
        assert_eq!(
            wire,
            format!("{{{}}}", members.join(",")).as_bytes(),
            "{name}"
        );
        assert_eq!(
            motor_lease::sha256_hex(canonical_lease_bytes(&body).as_bytes()),
            exchange["lease_hash"],
            "{name}"
        );
        assert_eq!(invalid_lease_field(&body), None);
        let mut state = HostedJobState::new(&Config::default());
        state.lease_request = Some(body.clone());
        let restored: HostedJobState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_vec(&restored.lease_request.unwrap()).unwrap(),
            wire
        );
        if name != "no_host_fits" {
            use base64::Engine;
            let token = exchange["reply"]["body"]["job_token"].as_str().unwrap();
            let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(token.split('.').nth(1).unwrap())
                .unwrap();
            let mut claims: motor_lease::Claims = serde_json::from_slice(&payload).unwrap();
            assert_eq!(resource_mismatch(&claims, &body, false), None, "{name}");
            claims.mem_mib += 1024;
            assert_eq!(
                resource_mismatch(&claims, &body, false).unwrap().0,
                "mem_mib"
            );
            // The broker raises stated memory to a host default it clamps to
            // that host's per-job ceiling: 20 vCPUs stating 8 GiB on a 32 GiB
            // host get 32 GiB, not 40 GiB. Both raises are accepted; less than
            // the 16 GiB floor, or more than the unclamped raise, is not.
            let mut wide = body.clone();
            wide.vcpus = 20;
            wide.mem_mib = Some(8192);
            claims.vcpus = 20;
            for (mem_mib, accepted) in [
                (32768, true),
                (40960, true),
                (16384, true),
                (15360, false),
                (41984, false),
                (32769, false),
            ] {
                claims.mem_mib = mem_mib;
                assert_eq!(
                    resource_mismatch(&claims, &wide, false).map(|m| m.0),
                    (!accepted).then_some("mem_mib"),
                    "{name} {mem_mib}"
                );
            }
            wide.mem_mib = None;
            claims.mem_mib = 32768;
            assert_eq!(resource_mismatch(&claims, &wide, false), None, "{name}");
        }
    }
}

#[test]
fn resource_mismatch_accepts_new_and_old_registered_host_defaults() {
    use base64::Engine;
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/stated-memory-lease.json"
    ))
    .unwrap();
    let exchange = &vector["raised"];
    let mut body: LeaseRequest =
        serde_json::from_value(exchange["request"]["body"].clone()).unwrap();
    let token = exchange["reply"]["body"]["job_token"].as_str().unwrap();
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    let mut claims: motor_lease::Claims = serde_json::from_slice(&payload).unwrap();

    for (vcpus, new, old) in [(3, 5120, 6144), (8, 12288, 16384)] {
        body.vcpus = vcpus;
        claims.vcpus = vcpus;
        for stated in [None, Some(4096)] {
            body.mem_mib = stated;
            for (mem, accepted) in [(new, true), (old, true), (new - 1024, false)] {
                claims.mem_mib = mem;
                assert_eq!(
                    resource_mismatch(&claims, &body, false).map(|m| m.0),
                    (!accepted).then_some("mem_mib"),
                    "{vcpus} vCPUs, stated {stated:?}, token {mem} MiB"
                );
            }
        }
    }
}

/// A Boat sandbox states its whole usable memory. The broker places an 8-vCPU
/// job that states 12 GiB on the 12,800 MiB `large` size, which is less than
/// 2 GiB per vCPU (16 GiB), so the token only has to cover the stated memory.
#[test]
fn boat_lease_needs_only_the_stated_memory() {
    use base64::Engine;
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/stated-memory-lease.json"
    ))
    .unwrap();
    let exchange = &vector["raised"];
    let mut body: LeaseRequest =
        serde_json::from_value(exchange["request"]["body"].clone()).unwrap();
    let token = exchange["reply"]["body"]["job_token"].as_str().unwrap();
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    let mut claims: motor_lease::Claims = serde_json::from_slice(&payload).unwrap();
    body.vcpus = 8;
    claims.vcpus = 8;
    claims.mem_mib = 12800;
    for (stated, accepted) in [
        (None, true),
        (Some(12288), true),
        (Some(12800), true),
        (Some(13312), false),
    ] {
        body.mem_mib = stated;
        assert_eq!(
            resource_mismatch(&claims, &body, true).map(|m| m.0),
            (!accepted).then_some("mem_mib"),
            "stated {stated:?}"
        );
    }
}

#[test]
fn cloud_default_memory_lease_vectors_pass_resource_and_claim_checks() {
    use base64::Engine;
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/default-memory-lease.json"
    ))
    .unwrap();
    let cases = vector["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 4);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let body: motor_lease::LeaseRequest =
            serde_json::from_value(case["request"]["body"].clone()).unwrap();
        let mut lease: motor_lease::LeaseResponse =
            serde_json::from_value(case["reply"]["body"].clone()).unwrap();
        let claims: motor_lease::Claims = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(lease.job_token.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(resource_mismatch(&claims, &body, false), None, "{name}");
        // The client checks the payload against the live clock, so refresh the
        // broker's timestamps; the requester's private key is not recorded, so
        // rebind the confirmation to a fresh local key. Resource claims stay
        // exactly as the broker signed them.
        let mut live = claims.clone();
        let requester = SigningKey::from_bytes(&[9; 32]);
        live.cnf.jkt = motor_lease::RequesterJwk::from_key(&requester.verifying_key())
            .thumbprint()
            .unwrap();
        live.iat = now_s();
        live.exp = live.iat + 300;
        lease.job_token = motor_lease::sign_token(&live, "test", &requester).unwrap();
        lease.token_expires_at_ms = live.exp * 1000;
        let id = Uuid::parse_str(&live.jti).unwrap();
        super::tls::claims(id, &lease, &requester, live.purpose).unwrap();
        let burst = live.mem_burst_mib.unwrap();
        let limit = live.mem_mib.checked_add(burst).unwrap();
        assert_eq!(motor_lease::memory_limit_mib(&live), Some(limit), "{name}");
        println!(
            "case {name}: vcpus={} mem_mib={} mem_burst_mib={burst} limit={limit}",
            live.vcpus, live.mem_mib
        );
    }
    // The hand-signed token carries no lease request, but its overbound
    // allowance still has no usable limit.
    let token = vector["host_must_refuse"]["job_token"].as_str().unwrap();
    let refused: motor_lease::Claims = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(!refused.mem_burst_mib_accepted());
    assert_eq!(motor_lease::memory_limit_mib(&refused), None);
}

#[test]
fn hosted_capabilities_do_not_advertise_memory_enforcement() {
    let manifest = serde_json::to_value(crate::module::manifest("ck-motor")).unwrap();
    assert!(!manifest["capabilities"]["provides"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value == "exec-remote-memory/v1"));
}

#[test]
fn lease_without_stated_memory_keeps_legacy_serialized_bytes() {
    let legacy = r#"{"job_id":"019e4567-89ab-7cde-8012-3456789abcd8","vcpus":2,"platform":"linux-x64","net":true,"workspace_key_hash":"WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW","repo_hash":"RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRR","placement_hint":null,"avoid_host":null,"timeout_s":100,"allow_spill":true,"requester_jwk":{"kty":"OKP","crv":"Ed25519","x":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}}"#;
    let body: LeaseRequest = serde_json::from_str(legacy).unwrap();
    assert_eq!(body.mem_mib, None);
    assert_eq!(serde_json::to_string(&body).unwrap(), legacy);
}

#[tokio::test]
async fn stored_legacy_cached_hint_is_replayed_without_changing_the_lease_hash() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let request = Harness::request(&scratch.0);
    let hint = Placement {
        host: "draining-host".into(),
        vm: Some("old-vm".into()),
    };
    let body = lease_body(
        id,
        &request,
        (
            motor_lease::base64url(&[1; 32]),
            motor_lease::base64url(&[2; 32]),
        ),
        Some(hint.clone()),
        None,
        RequesterJwk::from_key(&SigningKey::from_bytes(&[3; 32]).verifying_key()),
        Some(true),
    )
    .unwrap();
    let expected = canonical_lease_bytes(&body);
    let mut route = h.route.clone();
    route.fleet_routed = true;
    route.lease_request = Some(body);
    let storage = stored(&scratch, id, route.clone());
    drop(storage);

    let storage = Arc::new(test_storage(&scratch.0.join("state")).unwrap());
    assert!(storage
        .job(id)
        .unwrap()
        .hosted
        .unwrap()
        .repository_placement_hint
        .is_none());
    for _ in 0..2 {
        drop(
            Client::new(route.clone())
                .run(id, &request, &storage)
                .await
                .unwrap()
                .0,
        );
    }
    let bodies = h.lease_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    for bytes in bodies.iter() {
        let wire: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert!(wire.get("queue_key").is_none());
        let sent: LeaseRequest = serde_json::from_slice(bytes).unwrap();
        assert_eq!(sent.placement_hint, Some(hint.clone()));
        assert_eq!(canonical_lease_bytes(&sent), expected);
    }
    assert_eq!(
        canonical_lease_bytes(
            &storage
                .job(id)
                .unwrap()
                .hosted
                .unwrap()
                .lease_request
                .unwrap()
        ),
        expected
    );
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stored_keyed_lease_replays_the_same_queue_key_after_reopen() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let request = Harness::request(&scratch.0);
    let storage = stored(&scratch, id, h.route.clone());
    let client = Client::new(h.route.clone());
    drop(client.run(id, &request, &storage).await.unwrap().0);
    drop(storage);

    let storage = Arc::new(test_storage(&scratch.0.join("state")).unwrap());
    let restored = storage.job(id).unwrap().hosted.unwrap();
    assert_eq!(restored.lease_queue_key, Some(id.to_string()));
    assert!(restored.lease_request.as_ref().unwrap().queue_key.is_none());
    drop(
        Client::new(restored)
            .run(id, &request, &storage)
            .await
            .unwrap()
            .0,
    );

    let bodies = h.lease_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let initial: LeaseRequest = serde_json::from_slice(&bodies[0]).unwrap();
    let replayed: LeaseRequest = serde_json::from_slice(&bodies[1]).unwrap();
    assert_eq!(initial.queue_key, Some(id.to_string()));
    assert_eq!(
        canonical_lease_bytes(&replayed),
        canonical_lease_bytes(&initial)
    );
}

#[tokio::test]
async fn stored_allow_spill_presence_and_value_survive_lease_re_requests() {
    for allow_spill in [None, Some(false), Some(true)] {
        let h = Harness::new(Behavior::Normal).await;
        let scratch = Scratch::new();
        let id = Uuid::now_v7();
        let request = Harness::request(&scratch.0).with_timeout(7201);
        let body = lease_body(
            id,
            &request,
            (
                motor_lease::base64url(&[1; 32]),
                motor_lease::base64url(&[2; 32]),
            ),
            None,
            None,
            motor_lease::RequesterJwk::from_key(&SigningKey::from_bytes(&[3; 32]).verifying_key()),
            allow_spill,
        )
        .unwrap();
        let expected = canonical_lease_bytes(&body);
        let mut route = h.route.clone();
        // Deliberately disagree with the saved request: a config change must
        // not change either the presence or the value on a re-request.
        route.repository_routed = allow_spill != Some(false);
        route.lease_request = Some(body);
        let storage = stored(&scratch, id, route.clone());
        drop(storage);
        let storage = Arc::new(test_storage(&scratch.0.join("state")).unwrap());
        let route = storage.job(id).unwrap().hosted.unwrap();
        for _ in 0..2 {
            let result = Client::new(route.clone()).run(id, &request, &storage).await;
            if allow_spill.is_some() {
                drop(result.unwrap().0);
            } else {
                // A stored request missing allow_spill, which the broker
                // requires, is never sent: the client refuses it itself,
                // naming the member, instead of collecting the broker's 400.
                assert_eq!(
                    result.err(),
                    Some(Error::RequestInvalid(RequestField::new("allow_spill")))
                );
            }
        }
        let bodies = h.lease_bodies.lock().unwrap();
        assert_eq!(bodies.len(), if allow_spill.is_some() { 2 } else { 0 });
        for bytes in bodies.iter() {
            let sent: motor_lease::LeaseRequest = serde_json::from_slice(bytes).unwrap();
            assert_eq!(sent.allow_spill, allow_spill);
            assert_eq!(canonical_lease_bytes(&sent), expected);
        }
        assert_eq!(
            storage
                .job(id)
                .unwrap()
                .hosted
                .unwrap()
                .lease_request
                .unwrap()
                .allow_spill,
            allow_spill
        );
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn stored_stated_memory_survives_restart_and_request_changes() {
    for memory in [None, Some(2048), Some(12288)] {
        let h = Harness::new(Behavior::Normal).await;
        // Refuse at placement so this test exercises only the persisted lease
        // identity, without starting a job.
        {
            let mut broker = h.broker.lock().unwrap();
            broker.knobs.max_vcpus = Some(1);
            broker.knobs.max_mem_mib = Some(100_352);
        }
        let scratch = Scratch::new();
        let id = Uuid::now_v7();
        let mut request = Harness::request(&scratch.0);
        request.memory_mib = memory;
        let body = lease_body(
            id,
            &request,
            (
                motor_lease::base64url(&[1; 32]),
                motor_lease::base64url(&[2; 32]),
            ),
            None,
            None,
            motor_lease::RequesterJwk::from_key(&SigningKey::from_bytes(&[3; 32]).verifying_key()),
            Some(true),
        )
        .unwrap();
        let expected = canonical_lease_bytes(&body);
        let mut route = h.route.clone();
        route.lease_request = Some(body);
        drop(stored(&scratch, id, route));
        // A changed caller request after restart cannot alter a saved lease's identity.
        request.memory_mib = Some(32768);
        let storage = Arc::new(test_storage(&scratch.0.join("state")).unwrap());
        let route = storage.job(id).unwrap().hosted.unwrap();
        assert_eq!(
            Client::new(route).run(id, &request, &storage).await.err(),
            Some(Error::NoHostFits(Some(1), Some(100_352), None))
        );
        let bodies = h.lease_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        let sent: LeaseRequest = serde_json::from_slice(&bodies[0]).unwrap();
        assert_eq!(sent.mem_mib, memory);
        assert_eq!(canonical_lease_bytes(&sent), expected);
    }
}

/// Exact broker reply bytes for lease-creation bad requests, including a 400
/// without a field so older brokers stay compatible.
pub(crate) fn cloud_bad_request_replies() -> Vec<(u16, String)> {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/bad-request.json"
    ))
    .unwrap();
    vector["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["request"]["pathname"] == "/v1/leases")
        .map(|case| {
            let status = case["reply"]["status"].as_u64().unwrap();
            assert_eq!(status, 400);
            (
                status as u16,
                case["reply"]["body"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The broker's recorded refusal of a closed account's new lease.
pub(crate) fn cloud_account_closed_reply() -> (u16, serde_json::Value) {
    let v: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/account-closure.json"
    ))
    .unwrap();
    let reply = &v["lease"]["reply"];
    assert_eq!(reply["retry_after"], serde_json::Value::Null);
    assert_eq!(
        serde_json::to_string(&reply["body"]).unwrap(),
        r#"{"error":"account_closed"}"#
    );
    (
        reply["status"].as_u64().unwrap() as u16,
        reply["body"].clone(),
    )
}

/// A 403 `account_closed` lease refusal is final whatever routed the job
/// hosted (configuration, the fleet, repository routing or a direct hosted
/// test): one lease request, a typed refusal that tells the caller not to
/// repeat the request, no retry delay. A 403 on any other broker route is
/// still an authentication failure, since the contract sends `account_closed`
/// only on lease creation.
#[tokio::test]
async fn cloud_account_closed_lease_is_one_final_request_on_every_route() {
    let (status, body) = cloud_account_closed_reply();
    let broker = super::test_http::Http::new(move |path, _| {
        if path == "/v1/leases" || path.ends_with("/reattach") {
            (status, body.clone())
        } else {
            (404, serde_json::json!({"error": "job_unknown"}))
        }
    })
    .await;
    let h = Harness::new(Behavior::Normal).await;
    for kind in [
        "configured",
        "fleet_routed",
        "repository_routed",
        "hosted_test",
    ] {
        let scratch = Scratch::new();
        let id = Uuid::now_v7();
        let mut route = h.route.clone();
        route.broker_url = broker.url.clone();
        match kind {
            "fleet_routed" => route.fleet_routed = true,
            "repository_routed" => route.repository_routed = true,
            "hosted_test" => route.hosted_test = true,
            _ => {}
        }
        let storage = stored(&scratch, id, route.clone());
        let before = broker.requests.lock().unwrap().len();
        let client = Client::new(route);
        let error = client
            .run(id, &Harness::request(&scratch.0), &storage)
            .await
            .err();
        assert_eq!(error, Some(Error::AccountClosed), "{kind}");
        let requests = broker.requests.lock().unwrap()[before..].to_vec();
        assert_eq!(requests.len(), 1, "{kind}: {requests:?}");
        assert_eq!(requests[0].0, "/v1/leases", "{kind}");
        assert_eq!(client.broker_code().as_deref(), Some("account_closed"));
        assert_eq!(
            client
                .post::<_, serde_json::Value>(
                    &format!("/v1/leases/{id}/reattach"),
                    &serde_json::json!({})
                )
                .await,
            Err(Error::Auth),
            "{kind}"
        );
    }
    let error = Error::AccountClosed;
    assert_eq!(error.reason(), RefusalReason::RequestRejected);
    assert_eq!(error.code(), "hosted_account_closed");
    assert_eq!(
        error.detail(),
        "hosted_account_closed: hosted account closed"
    );
    assert_eq!(error.retry_after_ms(), None);
    assert!(!error.replaceable());
    assert_eq!(h.tokens.load(Ordering::SeqCst), 0);
}

/// Closure refuses new jobs only. A job the broker placed before the account
/// closed is asked for again with its stored lease body and runs, while a new
/// job for the same account is refused `account_closed`.
#[tokio::test]
async fn closed_account_rerequest_of_a_placed_job_still_runs_but_a_new_job_is_refused() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let request = Harness::request(&scratch.0);
    let id = Uuid::now_v7();
    let path = scratch.0.to_str().unwrap();
    let salt = [9; 32];
    let body = lease_body(
        id,
        &request,
        (
            keyed_hash(&salt, "ck-ws-v1", path),
            keyed_hash(&salt, "ck-repo-v1", path),
        ),
        None,
        None,
        RequesterJwk::from_key(&requester().unwrap().verifying_key()),
        Some(true),
    )
    .unwrap();
    let placed: motor_lease::LeaseResponse = Client::new(h.route.clone())
        .post("/v1/leases", &body)
        .await
        .unwrap();
    h.broker
        .lock()
        .unwrap()
        .knobs
        .closed_subjects
        .insert("acct:01ARZ3NDEKTSV4RRFFQ69G5FAV".into());
    let mut route = h.route.clone();
    route.lease_request = Some(body);
    let storage = stored(&scratch, id, route);
    let (channel, lease) = Client::new(h.route.clone())
        .run(id, &request, &storage)
        .await
        .unwrap();
    drop(channel);
    assert_eq!(lease.lease_id, placed.lease_id);
    assert_eq!(h.tokens.load(Ordering::SeqCst), 1);

    let fresh = Uuid::now_v7();
    storage
        .create(fresh, 30, None, Some("test".into()), false)
        .unwrap();
    storage.hosted_route(fresh, h.route.clone()).unwrap();
    assert_eq!(
        Client::new(h.route.clone())
            .run(fresh, &request, &storage)
            .await
            .err(),
        Some(Error::AccountClosed)
    );
    assert_eq!(h.tokens.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| *p == "/v1/leases")
            .count(),
        3
    );
}

/// `invalid_lease_field` names the member CLOUD's lease parser refuses with
/// 400 `bad_request`, for each rule of the pinned runners contract, and
/// accepts the bounds and the `boat:` placement hint the contract allows.
#[test]
fn invalid_lease_field_names_each_member_the_broker_refuses() {
    let request =
        RunRequest::new("/home/a/repo", "/home/a/repo", "/home/a/repo", "true").with_timeout(30);
    let valid = lease_body(
        Uuid::now_v7(),
        &request,
        ("A".repeat(43), "b-_9".repeat(10) + "abc"),
        None,
        Some("build-server-1".into()),
        RequesterJwk::from_key(&SigningKey::from_bytes(&[7; 32]).verifying_key()),
        Some(true),
    )
    .unwrap();
    assert_eq!(invalid_lease_field(&valid), None);
    type Mutation = fn(&mut LeaseRequest);
    let accepted: [(&str, Mutation); 8] = [
        ("timeout_s 10", |b| b.timeout_s = 10),
        ("timeout_s 7200", |b| b.timeout_s = 7200),
        ("timeout_s 7201", |b| b.timeout_s = 7201),
        ("timeout_s 21600", |b| b.timeout_s = 21600),
        ("vcpus 1", |b| b.vcpus = 1),
        ("vcpus 64", |b| b.vcpus = 64),
        ("avoid_host null", |b| b.avoid_host = None),
        ("boat hint", |b| {
            b.placement_hint = Some(Placement {
                host: "boat:bx_1".into(),
                vm: Some("bx_1".into()),
            })
        }),
    ];
    for (name, mutate) in accepted {
        let mut body = valid.clone();
        mutate(&mut body);
        assert_eq!(invalid_lease_field(&body), None, "{name}");
    }
    let refused: [(&str, Mutation); 16] = [
        ("job_id", |b| b.job_id.replace_range(14..15, "4")),
        ("job_id", |b| {
            b.job_id = "0190f0e2-1b2c-7d3e-8f4a-5b6c7d8e9F0a".into()
        }),
        ("vcpus", |b| b.vcpus = 0),
        ("vcpus", |b| b.vcpus = 65),
        ("platform", |b| b.platform = "linux x64".into()),
        ("workspace_key_hash", |b| {
            b.workspace_key_hash = "A".repeat(42)
        }),
        ("repo_hash", |b| {
            b.repo_hash = format!("{}=", "A".repeat(42))
        }),
        ("placement_hint", |b| {
            b.placement_hint = Some(Placement {
                host: "host-1".into(),
                vm: None,
            })
        }),
        ("placement_hint", |b| {
            b.placement_hint = Some(Placement {
                host: "host/1".into(),
                vm: Some("vm".into()),
            })
        }),
        ("avoid_host", |b| b.avoid_host = Some("boat:bx_1".into())),
        ("timeout_s", |b| b.timeout_s = 9),
        ("timeout_s", |b| b.timeout_s = 21601),
        ("requester_jwk", |b| b.requester_jwk.kty = "EC".into()),
        ("requester_jwk", |b| b.requester_jwk.crv = "X25519".into()),
        ("requester_jwk", |b| b.requester_jwk.x = "B".repeat(43)),
        ("allow_spill", |b| b.allow_spill = None),
    ];
    for (field, mutate) in refused {
        let mut body = valid.clone();
        mutate(&mut body);
        assert_eq!(invalid_lease_field(&body), Some(field), "{body:?}");
    }
    let mut no_spill = valid.clone();
    no_spill.allow_spill = Some(false);
    assert_eq!(invalid_lease_field(&no_spill), None);
}

/// macOS and Windows jobs run on the machine's fixed VM, so a larger vCPU
/// request is accepted and the lease asks for the VM's size.
// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[test]
fn fixed_vm_platforms_accept_any_vcpu_count_and_lease_the_vm_size() {
    for platform in [Platform::Macos, Platform::Windows] {
        for weight in [None, Some(1), Some(8), Some(64)] {
            let mut request =
                RunRequest::new("/home/a/repo", "/home/a/repo", "/home/a/repo", "true");
            request.timeout = Some(600);
            request.platform = Some(platform.clone());
            request.weight_hint = weight;
            assert_eq!(validate(&request), Ok(()), "{platform:?} {weight:?}");
            assert_eq!(lease_vcpus(&request), 4, "{platform:?} {weight:?}");
        }
    }
}

/// A run request whose timeout or vCPU count no lease body can carry is
/// refused before any lease, naming the member; a missing timeout keeps its
/// own refusal.
// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[test]
fn validate_refuses_requests_no_valid_lease_body_can_carry() {
    let request = |timeout: Option<u64>, weight: Option<u32>| {
        let mut request = RunRequest::new("/home/a/repo", "/home/a/repo", "/home/a/repo", "true");
        request.timeout = timeout;
        request.weight_hint = weight;
        request
    };
    assert_eq!(validate(&request(None, None)), Err(Error::NoTimeout));
    assert_eq!(validate(&request(Some(10), None)), Ok(()));
    assert_eq!(validate(&request(Some(7200), Some(64))), Ok(()));
    assert_eq!(validate(&request(Some(21600), Some(64))), Ok(()));
    for (timeout, weight, field) in [
        (9, None, "timeout_s"),
        (21601, None, "timeout_s"),
        (30, Some(0), "vcpus"),
        (30, Some(65), "vcpus"),
    ] {
        let refused = validate(&request(Some(timeout), weight));
        assert_eq!(
            refused,
            Err(Error::RequestInvalid(RequestField::new(field)))
        );
        assert_eq!(
            refused.unwrap_err().detail(),
            format!("hosted_request_invalid: {field}")
        );
    }
}

/// The broker finds a warm disk by these hashes, so every spelling of a Windows
/// folder has to give the hash of the one name that runners know.
#[test]
fn a_windows_folder_is_hashed_by_its_stand_in() {
    let hash = |path: &str, caller| {
        keyed_hash(
            &[7; 32],
            "ck-ws-v1",
            &super::broker_path(path, caller).unwrap(),
        )
    };
    let known = hash("/Users/win-c/Users/Ana/shop", Caller::Same);
    for path in [r"C:\Users\Ana\shop", r"\\?\C:\Users\Ana\shop"] {
        assert_eq!(hash(path, Caller::Windows), known, "{path}");
    }
    assert_eq!(
        super::broker_path(r"\\nas\shop", Caller::Windows),
        Err(Error::Path)
    );
}

#[test]
fn a_refused_windows_folder_is_explained_without_the_stand_in() {
    let request = RunRequest::new(r"C:\shop", r"C:\shop", r"C:\shop", "true");
    assert_eq!(super::refused_path(&request, Caller::Windows), None);
    let request = request.with_siblings(vec![r"\\?\UNC\nas\lib".into()]);
    let refused = super::refused_path(&request, Caller::Windows).unwrap();
    assert!(
        refused.starts_with(r"\\?\UNC\nas\lib: this folder is on the network"),
        "{refused}"
    );
    assert!(!refused.contains("/Users"), "{refused}");
}
