//! How long the broker waits for a job's usage report, and what that means for
//! the job's start and end. Work that is reported too late is never paid for.
use crate::state::Lease;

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

/// After this moment starting a job is useless: at least a minute and a tenth of
/// its time limit should be left. This only says when to give up a job that
/// certainly hasn't started. The time proves nothing about a start: the runner
/// doesn't wait for the host before it lets the command go.
#[cfg(unix)]
pub(crate) fn last_start_ms(lease: &Lease) -> u64 {
    let full = full_run_ms(lease);
    last_finish_ms(lease).saturating_sub((full / 10).max(60_000).min(full))
}
