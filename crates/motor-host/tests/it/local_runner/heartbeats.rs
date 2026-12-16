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
fn granted_mac_hold_reports_reservation_and_matches_cloud_vector() {
    let f = Fixture::new();
    set_reservation_reporting(&f, LocalPlatform::MacosArm64, true);
    let mut granted = reply(2);
    granted["status"]["hold"] = json!({"state":"granted"});
    f.reply(granted);
    Heartbeats::new(f.runtime.clone()).step(unix_ms()).unwrap();

    let body: Value = latest_body(&f);
    assert_eq!(body["reservation_active"], true);
    assert_eq!(body["free_vcpus"], 0);
    assert_eq!(body["free_mem_mib"], 0);

    let vector: Value = serde_json::from_str(include_str!(
        "../../../../motor-lease/contracts/cloud/host-reservation.json"
    ))
    .unwrap();
    let expected: Value = serde_json::from_str(
        vector["exchanges"][0]["request"]["body_bytes"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    for field in ["reservation_active", "free_vcpus", "free_mem_mib"] {
        assert_eq!(body.get(field), expected.get(field), "{field}");
    }
}

#[test]
fn reservation_flag_is_omitted_without_an_enabled_granted_mac_hold() {
    let f = Fixture::new();
    let mut publisher = Heartbeats::new(f.runtime.clone());
    let mut at = unix_ms();
    let mut granted = reply(2);
    granted["status"]["hold"] = json!({"state":"granted"});
    let mut waiting = reply(2);
    waiting["status"]["hold"] = json!({"state":"waiting","accept_until_ms":at + 120_000});

    for (platform, enabled, status) in [
        (LocalPlatform::MacosArm64, true, waiting),
        (LocalPlatform::MacosArm64, true, reply(2)),
        (LocalPlatform::MacosArm64, false, granted.clone()),
        (LocalPlatform::WindowsX64, true, granted.clone()),
        (LocalPlatform::LinuxX64, true, granted),
    ] {
        set_reservation_reporting(&f, platform, enabled);
        f.reply(status.clone());
        publisher.step(at).unwrap();
        let body: Value = latest_body(&f);
        assert!(
            body.get("reservation_active").is_none(),
            "{platform:?}, reporting enabled: {enabled}, status reply: {status}"
        );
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
