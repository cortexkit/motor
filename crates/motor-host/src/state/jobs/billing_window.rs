//! How long the broker waits for a job's usage report, and what that means for
//! the job's start and end. Work that is reported too late is never paid for.
use super::*;
use crate::state::{Lease, LeaseState};

/// The time between a job's end and the arrival of its usage report.
pub(crate) const REPORT_MS: u64 = 60_000;

/// When the broker gives up on a job: it settles the job as lost and refuses a
/// later report. The broker counts from the newest Run token. Nothing else here
/// knows its rule.
pub(crate) fn window_end_ms(lease: &Lease) -> u64 {
    lease
        .claims
        .exp
        .saturating_add(lease.claims.max_s)
        .saturating_add(600)
        .saturating_mul(1000)
}

fn full_run_ms(lease: &Lease) -> u64 {
    lease.claims.max_s.saturating_mul(1000)
}

/// A job may not run past this moment, whatever its own limit says.
pub(crate) fn last_finish_ms(lease: &Lease) -> u64 {
    window_end_ms(lease).saturating_sub(REPORT_MS)
}

/// After this moment a job can't start and still have its full time limit.
#[cfg(unix)]
pub(crate) fn last_full_start_ms(lease: &Lease) -> u64 {
    last_finish_ms(lease).saturating_sub(full_run_ms(lease))
}

/// After this moment starting a job is useless. An upload or a preparation can
/// take part of its time limit away, but a minute and a tenth of it must be left.
pub(crate) fn last_start_ms(lease: &Lease) -> u64 {
    let full = full_run_ms(lease);
    last_finish_ms(lease).saturating_sub((full / 10).max(60_000).min(full))
}

impl Host {
    /// Whether this process has watched the job's VM since its boot. After a
    /// restart the host can learn of a start long after it happened, so a
    /// missing start proves nothing then.
    pub(crate) fn job_watched_since_boot(&self, job: &str) -> bool {
        self.snapshot
            .per_job
            .executions
            .get(job)
            .and_then(|execution| execution.boot_started_at_ms)
            .is_some_and(|boot| boot >= self.restart_ms)
    }

    /// Whether a job that reports its start now has too little time left, and is
    /// treated as never started.
    pub(crate) fn job_starts_too_late(&self, job: &str, now_ms: u64) -> bool {
        self.job_watched_since_boot(job)
            && self.snapshot.leases.get(job).is_some_and(|lease| {
                lease.started_at_ms.is_none()
                    && lease.state != LeaseState::Ended
                    && now_ms > last_start_ms(lease)
            })
    }
}
