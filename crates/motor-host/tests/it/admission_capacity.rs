use super::*;
use motor_host::state::{Admission, Error, LeaseState, Refusal};
use motor_host::wire::heartbeat_violation;

fn permit_host() -> Host {
    let mut h = host();
    h.settings = HostSettings::Sandbox { vcpu_ceiling: 64 };
    h
}

fn refused<T: std::fmt::Debug>(result: Result<T, Error>, reason: Refusal) {
    assert!(
        matches!(result, Err(Error::Refused(r)) if r == reason),
        "{result:?}"
    );
}

fn admit(h: &mut Host, c: Claims, seq: u64, now: u64) {
    let job = c.jti.clone();
    let (id, _) = h.claim(c, now).unwrap();
    h.delivered(id).unwrap();
    h.event(
        RUNNER,
        &event(seq, TenantEventKind::Admitted, Some(&job), None),
        now,
    )
    .unwrap();
}

#[test]
fn workspace_blocked_admitted_leases_release_permits_until_unblocked_or_started() {
    let now = NOW * 1000;
    for transition in [TenantEventKind::Terminal, TenantEventKind::Started] {
        let mut h = permit_host();
        h.guest_ready(RUNNER, 1).unwrap();
        let mut first = claims(JOB);
        first.vcpus = 8;
        admit(&mut h, first, 1, now);
        h.event(
            RUNNER,
            &event(2, TenantEventKind::Started, Some(JOB), None),
            now,
        )
        .unwrap();
        let mut second = claims(JOB2);
        second.vcpus = 12;
        let (id, _) = h.claim(second, now).unwrap();
        assert_eq!(
            h.checked_share(RUNNER, now),
            Some(20),
            "Reserved still counts"
        );
        h.delivered(id).unwrap();
        h.event(
            RUNNER,
            &event(3, TenantEventKind::Admitted, Some(JOB2), None),
            now,
        )
        .unwrap();
        assert_eq!(
            h.checked_share(RUNNER, now),
            Some(8),
            "workspace waiter holds no permits"
        );

        // A Started lease still owns its workspace after its counted deadline.
        assert_eq!(h.checked_share(RUNNER, now + 30_000), Some(0));

        let (job, expected) = match transition {
            TenantEventKind::Terminal => (JOB, 12),
            TenantEventKind::Started => (JOB2, 20),
            _ => unreachable!(),
        };
        h.event(RUNNER, &event(4, transition, Some(job), None), now + 1)
            .unwrap();
        assert_eq!(h.checked_share(RUNNER, now + 1), Some(expected));
    }
}

#[test]
fn workspace_blocking_requires_a_known_matching_hash() {
    let now = NOW * 1000;
    let hash = claims(JOB).workspace_key_hash;
    for (first_hash, second_hash, expected) in [
        (hash.clone(), hash.clone(), 8),
        (hash.clone(), Some(motor_lease::base64url(&[6; 32])), 20),
        (hash.clone(), None, 20),
        (None, None, 20),
        (None, hash, 20),
    ] {
        let mut h = permit_host();
        let mut first = claims(JOB);
        first.vcpus = 8;
        first.workspace_key_hash = first_hash;
        admit(&mut h, first, 1, now);
        h.event(
            RUNNER,
            &event(2, TenantEventKind::Started, Some(JOB), None),
            now,
        )
        .unwrap();
        let mut second = claims(JOB2);
        second.vcpus = 12;
        second.workspace_key_hash = second_hash;
        admit(&mut h, second, 3, now);
        assert_eq!(h.checked_share(RUNNER, now), Some(expected));
    }
}

#[test]
fn workspace_waiters_do_not_bypass_admission_budget_checks() {
    let mut h = permit_host();
    h.settings = HostSettings::Sandbox { vcpu_ceiling: 24 };
    let now = NOW * 1000;
    let mut first = claims(JOB);
    first.vcpus = 8;
    admit(&mut h, first, 1, now);
    h.event(
        RUNNER,
        &event(2, TenantEventKind::Started, Some(JOB), None),
        now,
    )
    .unwrap();
    let mut second = claims(JOB2);
    second.vcpus = 12;
    admit(&mut h, second, 3, now);
    let mut third = claims(JOB3);
    third.vcpus = 16;
    h.claim(third.clone(), now).unwrap();
    assert_eq!(h.pending(JOB3).unwrap(), Admission::Ready);
    refused(
        h.claim(claims("00000000-0000-7000-8000-000000000004"), now),
        Refusal::HostFull,
    );
    h.event(
        RUNNER,
        &event(4, TenantEventKind::Terminal, Some(JOB), None),
        now,
    )
    .unwrap();
    refused(h.pending(JOB3), Refusal::HostFull);
    third.iat += 1;
    third.exp += 1;
    refused(h.claim(third, now), Refusal::HostFull);
}

#[test]
fn permit_admission_accepts_exact_budget_but_not_an_oversized_claim() {
    let mut h = permit_host();
    let now = NOW * 1000;
    let mut oversized = claims(JOB);
    oversized.vcpus = 65;
    refused(h.claim(oversized, now), Refusal::HostFull);
    assert!(h.snapshot.leases.is_empty());

    for (job, weight, total) in [
        (JOB, 24, 24),
        (JOB2, 6, 30),
        (JOB3, 24, 54),
        ("00000000-0000-7000-8000-000000000004", 10, 64),
    ] {
        let mut c = claims(job);
        c.vcpus = weight;
        h.claim(c, now).unwrap();
        assert_eq!(h.checked_share(RUNNER, now), Some(total));
        assert_eq!(h.pending(job).unwrap(), Admission::Ready);
    }
    refused(
        h.claim(claims("00000000-0000-7000-8000-000000000005"), now),
        Refusal::HostFull,
    );
    assert_eq!(h.snapshot.leases.len(), 4);
    let mut replacement = h.snapshot.leases[JOB].claims.clone();
    replacement.iat += 1;
    replacement.exp += 1;
    h.claim(replacement, now).unwrap();
    assert_eq!(h.checked_share(RUNNER, now), Some(64));
}

#[test]
fn permit_admission_fails_closed_on_counted_weight_overflow() {
    let mut h = permit_host();
    let now = NOW * 1000;
    h.claim(claims(JOB), now).unwrap();
    h.claim(claims(JOB2), now).unwrap();
    // A damaged or older journal must not wrap the weight back into capacity.
    h.snapshot.leases.get_mut(JOB).unwrap().claims.vcpus = u32::MAX;
    h.settings = HostSettings::Sandbox {
        vcpu_ceiling: u32::MAX,
    };
    refused(h.claim(claims(JOB3), now), Refusal::HostFull);
    refused(h.pending(JOB2), Refusal::HostFull);
}

#[test]
fn host_lease_cap_retains_every_non_ended_job_and_allows_reconnects() {
    let mut h = permit_host();
    let now = NOW * 1000;
    let mut ids = Vec::new();
    for n in 1..=64 {
        let job = format!("00000000-0000-7000-8000-{n:012x}");
        let (id, _) = h.claim(claims(&job), now).unwrap();
        ids.push((id, job.clone()));
        // Released entries no longer consume weight, but the broker still
        // requires them in `running` until they become Ended.
        h.close(id).unwrap();
        let heartbeat = h.heartbeat(now, 123, true);
        assert_eq!(heartbeat.running.len(), n as usize);
        assert_eq!(heartbeat_violation(&heartbeat), None);
    }
    // A Started lease past its weight deadline also retains its wire entry.
    let lease = h.snapshot.leases.get_mut(JOB2).unwrap();
    lease.state = LeaseState::Started;
    lease.started_at_ms = Some(now - 30_000);
    refused(
        h.claim(claims("00000000-0000-7000-8000-000000000065"), now),
        Refusal::HostFull,
    );
    h.claim(claims(JOB), now).unwrap();
    let mut newer = claims(JOB);
    newer.iat += 1;
    newer.exp += 1;
    h.claim(newer, now).unwrap();
    let mut attach = claims(JOB2);
    attach.purpose = Purpose::Attach;
    h.claim(attach, now).unwrap();
    let heartbeat = h.heartbeat(now, 123, true);
    assert_eq!(heartbeat_violation(&heartbeat), None);
    assert_eq!(heartbeat.running.len(), 64);
    assert_eq!(
        heartbeat
            .running
            .iter()
            .map(|r| r.job_id.as_str())
            .collect::<Vec<_>>(),
        ids.iter().map(|(_, job)| job.as_str()).collect::<Vec<_>>()
    );

    h.event(
        RUNNER,
        &event(1, TenantEventKind::Terminal, Some(JOB2), None),
        now,
    )
    .unwrap();
    h.claim(claims("00000000-0000-7000-8000-000000000065"), now)
        .unwrap();
    assert_eq!(h.snapshot.leases.len(), 65);
    let heartbeat = h.heartbeat(now, 123, true);
    assert_eq!(heartbeat.running.len(), 64);
    assert!(!heartbeat.running.iter().any(|r| r.job_id == JOB2));
    assert_eq!(heartbeat_violation(&heartbeat), None);
}
