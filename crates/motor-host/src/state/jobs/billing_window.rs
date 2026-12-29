//! How long the broker waits for a job's usage report, and what that means for
//! the job's start and end. Work that is reported too late is never paid for.
use crate::state::{Lease, LeaseState, Snapshot};
use motor_lease::{Heartbeat, HeartbeatReply, JobState};
use serde::Deserialize;

/// The time between a job's end and the arrival of its usage report.
pub(crate) const REPORT_MS: u64 = 60_000;

fn token_bound_ms(lease: &Lease, grace_s: u64) -> u64 {
    lease
        .claims
        .exp
        .saturating_add(lease.claims.max_s)
        .saturating_add(grace_s)
        .saturating_mul(1000)
}

/// A Run token guarantees the initial window. Only the broker knows which
/// later deadline it stored; receiving a heartbeat response alone is not proof.
pub(crate) fn window_end_ms(lease: &Lease) -> u64 {
    let initial = token_bound_ms(lease, 600);
    lease
        .confirmed_deadline_ms
        .unwrap_or(initial)
        .clamp(initial, token_bound_ms(lease, 7200))
}

/// Apply confirmations in the same journal transaction as the heartbeat reply,
/// after processing withdrawals. Only the jobs in the sent snapshot count:
/// the queue may have changed while the request was in flight.
pub(crate) fn confirm(next: &mut Snapshot, request: &[u8], reply: &serde_json::Value) {
    let Ok(HeartbeatReply {
        deadlines: Some(rows),
        ..
    }) = HeartbeatReply::deserialize(reply)
    else {
        return;
    };
    let Ok(sent) = serde_json::from_slice::<Heartbeat>(request) else {
        return;
    };
    let mut ids = std::collections::BTreeSet::new();
    if sent.running.iter().any(|entry| !ids.insert(&entry.job_id)) {
        return;
    }
    let mut running = sent.running.iter();
    if !rows.iter().all(|row| {
        running.by_ref().any(|entry| {
            entry.job_id == row.job_id
                && matches!(entry.state, JobState::Admitted | JobState::Started)
        })
    }) {
        return;
    }
    for row in rows {
        let Some(lease) = next.leases.get(&row.job_id) else {
            continue;
        };
        if !matches!(lease.state, LeaseState::Admitted | LeaseState::Started)
            || lease.refusal.is_some()
            || lease.ignored
            || next.revocations.contains_key(&row.job_id)
            || row.until_ms <= window_end_ms(lease)
            || row.until_ms > token_bound_ms(lease, 7200)
        {
            continue;
        }
        next.leases
            .get_mut(&row.job_id)
            .expect("checked lease")
            .confirmed_deadline_ms = Some(row.until_ms);
    }
}

fn full_run_ms(lease: &Lease) -> u64 {
    lease.claims.max_s.saturating_mul(1000)
}

/// A job may not run past this moment, whatever its own limit says.
pub(crate) fn last_finish_ms(lease: &Lease) -> u64 {
    window_end_ms(lease).saturating_sub(REPORT_MS)
}

/// After this moment a job can't start and still have its full time limit.
pub(crate) fn last_full_start_ms(lease: &Lease) -> u64 {
    last_finish_ms(lease).saturating_sub(full_run_ms(lease))
}

/// After this moment starting a job is useless: at least a minute and a tenth of
/// its time limit should be left. This only says when to give up a job that
/// certainly hasn't started. The time proves nothing about a start: the runner
/// doesn't wait for the host before it lets the command go.
pub(crate) fn last_start_ms(lease: &Lease) -> u64 {
    let full = full_run_ms(lease);
    last_finish_ms(lease).saturating_sub((full / 10).max(60_000).min(full))
}
