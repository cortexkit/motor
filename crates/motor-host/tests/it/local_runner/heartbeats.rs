use super::*;
use crate::state::{Lease, LeaseState};
use motor_lease::Heartbeat;

pub(super) fn latest(f: &Fixture) -> Heartbeat {
    latest_body(f)
}

fn latest_body<T: serde::de::DeserializeOwned>(f: &Fixture) -> T {
    let host = f.runtime.host.lock().unwrap();
    let request = host
        .snapshot
        .outbox
        .iter()
        .rev()
        .find(|r| r.path == "/v1/hosts/host/heartbeat")
        .unwrap();
    serde_json::from_slice(&request.body).unwrap()
}

pub(super) fn reply(free: u32) -> Value {
    json!({"ok":true,"status":{
        "slots_total":2, "slots_free":free, "vm_vcpus":4, "vm_memory_mib":6144,
        "draining":false, "warm":[],
    }})
}

fn set_reservation_reporting(f: &Fixture, platform: LocalPlatform, enabled: bool) {
    let mut host = f.runtime.host.lock().unwrap();
    let HostSettings::LocalRunner(settings) = &mut host.settings else {
        panic!("expected a local-runner fixture");
    };
    settings.platform = platform;
    settings.report_reservation = enabled;
}

#[test]
fn mac_hold_reports_reservation_from_request_through_grant_and_matches_cloud_vectors() {
    let f = Fixture::new();
    set_reservation_reporting(&f, LocalPlatform::MacosArm64, true);
    let mut publisher = Heartbeats::new(f.runtime.clone());
    let at = unix_ms();
    let vector: Value = serde_json::from_str(include_str!(
        "../../../../motor-lease/contracts/cloud/host-reservation.json"
    ))
    .unwrap();
    let exchange = |index: usize| -> Value {
        serde_json::from_str(
            vector["exchanges"][index]["request"]["body_bytes"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    };

    // A waiting hold keeps its real capacity and finish-by bound: CLOUD's
    // "waiting with room" exchange.
    let mut waiting = reply(1);
    waiting["status"]["hold"] = json!({"state":"waiting","accept_until_ms":at + 120_000});
    f.reply(waiting);
    publisher.step(at).unwrap();
    let body: Value = latest_body(&f);
    let expected = exchange(0);
    for field in ["reservation_active", "free_vcpus", "free_mem_mib"] {
        assert_eq!(body.get(field), expected.get(field), "waiting {field}");
    }
    assert_eq!(body["accept_until_ms"], at + 120_000);
    assert!(expected["accept_until_ms"].is_u64());

    // The flag stays on through the grant, with no bound and no capacity:
    // CLOUD's "granted" exchange.
    let mut granted = reply(2);
    granted["status"]["hold"] = json!({"state":"granted"});
    f.reply(granted);
    publisher.step(at + 15_000).unwrap();
    let body: Value = latest_body(&f);
    let expected = exchange(2);
    for field in [
        "reservation_active",
        "free_vcpus",
        "free_mem_mib",
        "accept_until_ms",
    ] {
        assert_eq!(body.get(field), expected.get(field), "granted {field}");
    }
}

#[test]
fn a_reported_reservation_carries_its_end_from_request_through_grant() {
    let f = Fixture::new();
    set_reservation_reporting(&f, LocalPlatform::MacosArm64, true);
    let mut publisher = Heartbeats::new(f.runtime.clone());
    let mut at = unix_ms();
    let accept_until_ms = at + 120_000;
    let expires_ms = at + 3_600_000;
    // An older runner names no end. A hold can be extended after its grant.
    for (hold, end) in [
        (
            json!({"state":"waiting","accept_until_ms":accept_until_ms}),
            None,
        ),
        (
            json!({"state":"waiting","accept_until_ms":accept_until_ms,"expires_ms":expires_ms}),
            Some(expires_ms),
        ),
        (
            json!({"state":"granted","expires_ms":expires_ms}),
            Some(expires_ms),
        ),
        (
            json!({"state":"granted","expires_ms":expires_ms + 60_000}),
            Some(expires_ms + 60_000),
        ),
        (json!({"state":"granted"}), None),
    ] {
        let mut status = reply(1);
        status["status"]["hold"] = hold.clone();
        f.reply(status);
        publisher.step(at).unwrap();
        let body: Value = latest_body(&f);
        assert_eq!(body["reservation_active"], true, "{hold}");
        assert_eq!(
            body.get("reservation_until_ms"),
            end.map(Value::from).as_ref(),
            "{hold}"
        );
        assert_eq!(
            body.get("accept_until_ms").is_some(),
            hold["state"] == "waiting",
            "{hold}"
        );
        at += 15_000;
    }
    // The host signs these exact bytes. In the broker's contract the end
    // stands directly after the reservation it belongs to.
    let mut granted = reply(1);
    granted["status"]["hold"] = json!({"state":"granted","expires_ms":1_792_198_200_123_u64});
    f.reply(granted);
    publisher.step(at).unwrap();
    assert_eq!(
        std::str::from_utf8(
            &f.runtime
                .host
                .lock()
                .unwrap()
                .snapshot
                .outbox
                .last()
                .unwrap()
                .body
        )
        .unwrap(),
        r#"{"free_vcpus":0,"free_mem_mib":0,"queued":0,"warm":[],"running":[],"healthy":true,"reservation_active":true,"reservation_until_ms":1792198200123}"#
    );
    at += 15_000;
    // Once the hold ends, the heartbeat has the bytes it had before the
    // reservation members existed.
    f.reply(reply(1));
    publisher.step(at).unwrap();
    let host = f.runtime.host.lock().unwrap();
    assert_eq!(
        std::str::from_utf8(&host.snapshot.outbox.last().unwrap().body).unwrap(),
        r#"{"free_vcpus":4,"free_mem_mib":6144,"queued":0,"warm":[],"running":[],"healthy":true}"#
    );
}

#[test]
fn reservation_flag_is_omitted_without_an_enabled_mac_hold() {
    let f = Fixture::new();
    let mut publisher = Heartbeats::new(f.runtime.clone());
    let mut at = unix_ms();
    let mut granted = reply(2);
    granted["status"]["hold"] = json!({"state":"granted","expires_ms":at + 3_600_000});

    for (platform, enabled, status) in [
        (LocalPlatform::MacosArm64, true, reply(2)),
        (LocalPlatform::MacosArm64, false, granted.clone()),
        (LocalPlatform::WindowsX64, true, granted.clone()),
        (LocalPlatform::LinuxX64, true, granted),
    ] {
        set_reservation_reporting(&f, platform, enabled);
        f.reply(status.clone());
        publisher.step(at).unwrap();
        let body: Value = latest_body(&f);
        for member in ["reservation_active", "reservation_until_ms"] {
            assert!(
                body.get(member).is_none(),
                "{member}, {platform:?}, reporting enabled: {enabled}, status reply: {status}"
            );
        }
        at += 15_000;
    }
}

#[test]
fn runner_slots_drain_and_holds_reach_the_broker_heartbeat() {
    let f = Fixture::new();
    let mut publisher = Heartbeats::new(f.runtime.clone());
    let at = unix_ms();
    let accept_until_ms = at + 120_000;
    let mut waiting = reply(2);
    waiting["status"]["hold"] = json!({"state":"waiting","accept_until_ms":accept_until_ms});
    f.reply(waiting);
    publisher.step(at).unwrap();
    let published = latest(&f);
    assert_eq!((published.free_vcpus, published.free_mem_mib), (8, 12_288));
    assert!(published.healthy);
    assert!(!published.draining);
    assert_eq!(published.accept_until_ms, Some(accept_until_ms));

    let mut granted = reply(0);
    granted["status"]["hold"] = json!({"state":"granted"});
    f.reply(granted);
    publisher.step(at + 15_000).unwrap();
    let published = latest(&f);
    assert_eq!((published.free_vcpus, published.free_mem_mib), (0, 0));
    assert!(published.healthy);
    assert!(!published.draining);
    assert_eq!(published.accept_until_ms, None);

    let mut draining = reply(0);
    draining["status"]["draining"] = json!(true);
    f.reply(draining);
    publisher.step(at + 30_000).unwrap();
    let published = latest(&f);
    assert!(published.healthy);
    assert!(published.draining);
}

#[test]
fn runner_capacity_accounts_for_run_leases_not_yet_at_the_runner() {
    let f = Fixture::new();
    let mut publisher = Heartbeats::new(f.runtime.clone());
    let at = unix_ms();
    let mut check_capacity = |now, expected| {
        publisher.step(now).unwrap();
        let published = latest(&f);
        assert!(published.healthy);
        assert_eq!((published.free_vcpus, published.free_mem_mib), expected);
    };

    f.reply(reply(1));
    check_capacity(at, (4, 6144));
    f.runtime
        .host
        .lock()
        .unwrap()
        .claim(f.claims.clone(), at)
        .unwrap();
    check_capacity(at + 15_000, (4, 6144));

    let running = super::super::JOB2;
    {
        let mut host = f.runtime.host.lock().unwrap();
        let claims = Claims {
            jti: running.into(),
            ..f.claims.clone()
        };
        let (id, _) = host.claim(claims, at + 15_000).unwrap();
        host.delivered(id).unwrap();
        for (seq, kind) in [
            (1, TenantEventKind::Admitted),
            (2, TenantEventKind::Started),
        ] {
            host.event(
                crate::local_runner::RUNNER_KEY,
                &event(seq, kind, Some(running), None),
                at + 15_000,
            )
            .unwrap();
        }
    }
    check_capacity(at + 30_000, (0, 0));

    f.runtime
        .host
        .lock()
        .unwrap()
        .event(
            crate::local_runner::RUNNER_KEY,
            &event(3, TenantEventKind::Terminal, Some(running), None),
            at + 30_000,
        )
        .unwrap();
    check_capacity(at + 45_000, (4, 6144));

    let mut granted = reply(1);
    granted["status"]["hold"] = json!({"state":"granted"});
    f.reply(granted);
    check_capacity(at + 60_000, (0, 0));
}

#[test]
fn status_failures_publish_zero_instead_of_the_previous_capacity() {
    let f = Fixture::new();
    let mut publisher = Heartbeats::new(f.runtime.clone());
    let mut at = unix_ms();
    let logs = crate::test_logs::Capture::start();
    let mut missing = reply(1);
    missing["status"].as_object_mut().unwrap().remove("warm");
    let mut waiting = reply(1);
    waiting["status"]["hold"] = json!({"state":"waiting","accept_until_ms":at + 90_000});
    for (failure, reason) in [
        (Err("local runner channel timed out"), "timed out"),
        (
            Err("admin channel disconnected"),
            "admin channel disconnected",
        ),
        (Ok(json!({"ok":false})), "refused status"),
        (Ok(missing), "missing field `warm`"),
        (Ok(reply(3)), "slots_free exceeds slots_total"),
    ] {
        f.reply(waiting.clone());
        publisher.step(at).unwrap();
        let good = latest(&f);
        assert!(good.healthy);
        assert_eq!((good.free_vcpus, good.free_mem_mib), (4, 6144));
        assert!(good.accept_until_ms.is_some());

        *f.runner.status.lock().unwrap() = failure;
        publisher.step(at + 15_000).unwrap();
        let failed = latest(&f);
        assert!(!failed.healthy, "{reason} was accepted");
        assert_eq!((failed.free_vcpus, failed.free_mem_mib), (0, 0));
        assert_eq!(failed.accept_until_ms, None);
        assert_eq!(f.authenticate(&f.claims).unwrap_err().check, "capacity");
        assert!(
            logs.lines().iter().any(|line| {
                line.contains("local_runner_status_unavailable") && line.contains(reason)
            }),
            "missing log for {reason}: {:?}",
            logs.lines()
        );
        at += 30_000;
    }
}

#[test]
fn warm_hashes_are_scoped_to_attributable_accounts_in_runner_order() {
    let f = Fixture::new();
    let account = &f.claims.sub;
    let org = account.replace("acct:", "org:");
    let [new, old, unknown, org_only, ambiguous, not_admitted] =
        [1, 2, 3, 4, 5, 6].map(|n| base64url(&[n; 32]));
    let at = unix_ms();
    {
        let mut host = f.runtime.host.lock().unwrap();
        for (i, (hash, subject, state)) in [
            (&old, account, LeaseState::Ended),
            (&new, account, LeaseState::Admitted),
            (&org_only, &org, LeaseState::Started),
            (&ambiguous, account, LeaseState::Admitted),
            (&ambiguous, &org, LeaseState::Started),
            (&not_admitted, account, LeaseState::Reserved),
        ]
        .into_iter()
        .enumerate()
        {
            let job = format!("00000000-0000-7000-8000-{:012x}", i + 1);
            let claims = Claims {
                jti: job.clone(),
                sub: subject.clone(),
                workspace_key_hash: Some(hash.clone()),
                ..f.claims.clone()
            };
            host.snapshot.leases.insert(
                job,
                Lease {
                    claims,
                    cache_write: false,
                    tenant: crate::local_runner::RUNNER_KEY.into(),
                    state,
                    delivered: true,
                    replacing: false,
                    started_at_ms: matches!(state, LeaseState::Started | LeaseState::Ended)
                        .then_some(at),
                    ended_at_ms: (state == LeaseState::Ended).then_some(at),
                    highest_seq: 0,
                    refusal: None,
                    ignored: false,
                    confirmed_deadline_ms: None,
                },
            );
        }
    }
    let mut status = reply(1);
    status["status"]["warm"] = json!([new, ambiguous, unknown, org_only, new, old, not_admitted]);
    f.reply(status);
    let mut publisher = Heartbeats::new(f.runtime.clone());
    publisher.step(at).unwrap();
    assert_eq!(
        latest(&f).warm,
        vec![
            motor_lease::WarmVm {
                tenant: account.clone(),
                workspace_key_hash: new,
                vm: "local-runner".into(),
                busy: true
            },
            motor_lease::WarmVm {
                tenant: account.clone(),
                workspace_key_hash: old,
                vm: "local-runner".into(),
                busy: false
            },
        ]
    );
    f.reply(reply(1));
    publisher.step(at + 15_000).unwrap();
    assert!(latest(&f).warm.is_empty());
}
