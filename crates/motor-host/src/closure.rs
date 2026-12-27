//! Closed customer accounts: the broker lists them, the host stops admitting
//! their new jobs, and once an account's jobs and client connections have
//! drained deletes its checkout disks and kept replay output.
//!
//! The broker's heartbeat reply lists erasure orders and other closed
//! subjects (`acct:<ULID>` or `org:<ULID>`) in `closed_subjects`. An older
//! broker may omit the member. Closure is permanent, even after the broker
//! stops listing a subject. The sender only confirms erasure for subjects in
//! its last reply.
use crate::{
    config::HostSettings,
    state::{Error, Host, LeaseState},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[cfg(target_os = "linux")]
mod accounting;

/// A per-job account's removal still pending this long after closure is
/// logged once as an overdue error, and every failed attempt after it as an
/// error too. Removal otherwise starts as soon as jobs, leases and client
/// connections end; 24 hours leaves room for a job that runs for hours.
pub const REMOVAL_OVERDUE_MS: u64 = 24 * 60 * 60 * 1000;
/// How long after a closed account's job ended a client still connected to it
/// holds back the deletion. An hour is enough to receive the largest result
/// over a slow line.
pub const CLOSED_ACCOUNT_CLIENT_MS: u64 = 60 * 60 * 1000;
/// The first retry of a failed removal waits this long; each further failure
/// doubles the wait up to `REMOVAL_RETRY_MAX_MS`.
pub const REMOVAL_RETRY_MS: u64 = 60 * 1000;
pub const REMOVAL_RETRY_MAX_MS: u64 = 6 * 60 * 60 * 1000;

/// A closure reported by the broker, keyed by the account's subject. Entries
/// under a name without a colon are from hosts that once ran VMs shared by an
/// account; they stay because that VM's data may still be on the disk.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ClosedTenant {
    /// The account subject the broker reported.
    pub sub: String,
    /// When this host first learned of the closure.
    pub since_ms: u64,
    pub attempts: u32,
    /// No removal is attempted before this time (backoff after a failure).
    pub retry_at_ms: u64,
    /// When removal completed; `None` while removal is pending.
    pub removed_ms: Option<u64>,
    /// Where an earlier version moved a shared VM's data. Never set now.
    pub quarantine: Option<String>,
    /// Whether the once-only overdue error has been logged.
    pub overdue_logged: bool,
}
impl crate::state::Record for ClosedTenant {
    const TRACKS_OPEN: bool = true;
    /// While its removal is pending.
    fn is_open(&self) -> bool {
        self.removed_ms.is_none()
    }
}

/// The well-formed subjects in a heartbeat reply's `closed_subjects`. Any
/// other shape (a missing or non-array field, non-string or malformed entries,
/// a reply that is not an object) yields nothing for that part: a malformed
/// reply must never fail the heartbeat that carried it.
pub fn closed_subjects(reply: &Value) -> Vec<String> {
    let Some(entries) = reply.get("closed_subjects").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(Value::as_str)
        .filter(|subject| motor_lease::valid_erasure_subject(subject))
        .map(str::to_owned)
        .collect()
}

/// A subject contains a colon, which the name of a shared VM could not.
pub(crate) fn account_closure_key(key: &str) -> bool {
    motor_lease::valid_erasure_subject(key)
}

impl Host {
    /// Records closures durably and returns the newly closed subjects of a
    /// per-job host. Provider-managed sandbox hosts ignore the list.
    pub fn close_subjects(
        &mut self,
        subjects: &[String],
        now_ms: u64,
    ) -> Result<Vec<String>, Error> {
        if self.provider_managed {
            return Ok(Vec::new());
        }
        let mut next = self.snapshot.clone();
        let mut changed = false;
        let mut closed = Vec::new();
        let per_job = matches!(self.settings, HostSettings::PerJob(_));
        let mut new_per_job = BTreeSet::new();
        let mut check_replay = BTreeSet::new();
        for subject in subjects {
            if !account_closure_key(subject) {
                continue;
            }
            if let Some(record) = next.closed.get(subject) {
                if per_job && record.removed_ms.is_some() {
                    check_replay.insert(subject.as_str());
                }
            } else {
                next.closed.insert(
                    subject.clone(),
                    ClosedTenant {
                        sub: subject.clone(),
                        since_ms: now_ms,
                        ..ClosedTenant::default()
                    },
                );
                changed = true;
                if per_job {
                    new_per_job.insert(subject.as_str());
                    tracing::info!(subject, "tenant_account_closed");
                    closed.push(subject.clone());
                }
            }
        }
        // Most deletion orders can name a subject this server never held.
        // Avoid scheduling a removal worker for every such subject.
        if !new_per_job.is_empty() {
            for sub in self
                .snapshot
                .per_job
                .executions
                .values()
                .map(|e| e.claims.sub.as_str())
                .chain(
                    self.snapshot
                        .per_job
                        .disks
                        .values()
                        .filter(|d| d.workspace_deletion_pending())
                        .map(|d| d.sub.as_str()),
                )
                .chain(
                    self.snapshot
                        .leases
                        .values()
                        .filter(|l| l.state != LeaseState::Ended)
                        .map(|l| l.claims.sub.as_str()),
                )
            {
                new_per_job.remove(sub);
            }
            for subject in new_per_job {
                next.closed.get_mut(subject).unwrap().removed_ms = Some(now_ms);
            }
        }
        // Older hosts marked the checkout removed without deleting job replay.
        // Reopen cleanup when the broker lists one of those subjects again.
        for subject in self.subjects_with_replay(&check_replay) {
            next.closed.get_mut(subject).unwrap().removed_ms = None;
            changed = true;
        }
        if changed {
            self.save(next)?;
        }
        Ok(closed)
    }

    #[cfg(unix)]
    fn subjects_with_replay<'a>(&'a self, subjects: &BTreeSet<&str>) -> BTreeSet<&'a str> {
        use crate::state::jobs::storage::ReplayCompletion;
        if subjects.is_empty() {
            return BTreeSet::new();
        }
        let directory = self.journal_directory();
        self.snapshot
            .per_job
            .executions
            .iter()
            .filter_map(|(job, e)| {
                let sub = e.claims.sub.as_str();
                if !subjects.contains(sub) {
                    return None;
                }
                // Until the execution is fenced, Attach can reopen the replay.
                // Quarantine alone is not proof of removal: it can retain files.
                (e.replay_completion != Some(ReplayCompletion::Quarantined)
                    || directory
                        .as_ref()
                        .is_some_and(|root| crate::replay::present(root, job).unwrap_or(true)))
                .then_some(sub)
            })
            .collect()
    }

    #[cfg(windows)]
    fn subjects_with_replay<'a>(&'a self, subjects: &BTreeSet<&str>) -> BTreeSet<&'a str> {
        // Windows does not own Job VM replay. Never confirm erasure for a
        // ledger that nevertheless contains an execution from that mode.
        self.snapshot
            .per_job
            .executions
            .values()
            .map(|job| job.claims.sub.as_str())
            .filter(|sub| subjects.contains(sub))
            .collect()
    }

    pub(crate) fn closed_gone(&self, listed: &BTreeSet<String>) -> Vec<String> {
        // Only a per-job host can tell from its own records what it holds.
        if listed.is_empty()
            || self.provider_managed
            || !matches!(self.settings, HostSettings::PerJob(_))
        {
            return Vec::new();
        }
        let mut candidates: BTreeSet<_> = listed
            .iter()
            .map(String::as_str)
            .filter(|sub| self.is_closed(sub))
            .collect();
        #[cfg(target_os = "linux")]
        candidates.retain(|sub| self.is_removed(sub));
        // Per-job warm entries all come from checkout disks. Use the full
        // ledger rather than the capped warm list sent to the broker.
        for disk in self.snapshot.per_job.disks.values() {
            if disk.workspace_deletion_pending() {
                candidates.remove(disk.sub.as_str());
            }
            #[cfg(target_os = "linux")]
            if accounting::retains_disk_identity(disk) {
                candidates.remove(disk.sub.as_str());
            }
        }
        for (job, lease) in &self.snapshot.leases {
            let sub = lease.claims.sub.as_str();
            if lease.state != LeaseState::Ended {
                candidates.remove(sub);
            }
            #[cfg(target_os = "linux")]
            if candidates.contains(sub)
                && (lease.claims.workspace_key_hash.is_some()
                    || accounting::retains_job_output(&self.snapshot, job))
            {
                candidates.remove(sub);
            }
            #[cfg(not(target_os = "linux"))]
            let _ = job;
        }
        for (job, e) in &self.snapshot.per_job.executions {
            let sub = e.claims.sub.as_str();
            if !e.ended || !self.is_removed(sub) {
                candidates.remove(sub);
            }
            #[cfg(target_os = "linux")]
            if candidates.contains(sub)
                && (e.claims.workspace_key_hash.is_some()
                    || (!self.snapshot.leases.contains_key(job)
                        && accounting::retains_job_output(&self.snapshot, job)))
            {
                candidates.remove(sub);
            }
            #[cfg(not(target_os = "linux"))]
            let _ = job;
        }
        // The host cannot tell whether a removed shared VM's data is gone.
        for (key, tenant) in &self.snapshot.closed {
            if !account_closure_key(key) {
                candidates.remove(tenant.sub.as_str());
            }
        }
        for sub in self.subjects_with_replay(&candidates) {
            candidates.remove(sub);
        }
        candidates
            .into_iter()
            .take(motor_lease::CLOSED_GONE_LIMIT)
            .map(str::to_owned)
            .collect()
    }
    pub fn is_closed(&self, tenant: &str) -> bool {
        self.snapshot.closed.contains_key(tenant)
    }
    pub fn is_removed(&self, tenant: &str) -> bool {
        self.snapshot
            .closed
            .get(tenant)
            .is_some_and(|c| c.removed_ms.is_some())
    }
    /// Closures ready for removal, excluding those backing off after failure.
    /// Also logs, once, removals still pending past `REMOVAL_OVERDUE_MS`.
    pub fn removals_due(&mut self, now_ms: u64) -> Result<Vec<String>, Error> {
        let mut overdue = Vec::new();
        let mut due = Vec::new();
        for (subject, closed) in self.snapshot.closed.open() {
            if !account_closure_key(subject) {
                continue;
            }
            if now_ms.saturating_sub(closed.since_ms) >= REMOVAL_OVERDUE_MS
                && !closed.overdue_logged
            {
                overdue.push(subject.clone());
            }
            if now_ms >= closed.retry_at_ms && self.account_removal_ready(subject, now_ms) {
                due.push(subject.clone());
            }
        }
        if !overdue.is_empty() {
            let mut next = self.snapshot.clone();
            for subject in &overdue {
                let closed = next.closed.get_mut(subject).expect("closed account");
                tracing::error!(subject, since_ms = closed.since_ms,
                    attempts = closed.attempts,
                    "tenant_removal_overdue: a closed account's checkout or replay removal is still pending");
                closed.overdue_logged = true;
            }
            self.save(next)?;
        }
        Ok(due)
    }

    /// Whether a closed per-job account's data can be removed now: no
    /// unfinished execution, no open lease, no open client connection or
    /// connection setup, and its pending checkout disks idle or all deleted.
    /// Only open leases and open executions are scanned so a closed account
    /// waiting on a long job never scans the day's retained records per tick.
    pub(crate) fn account_removal_ready(&self, subject: &str, now_ms: u64) -> bool {
        if self
            .snapshot
            .closed
            .get(subject)
            .is_none_or(|c| c.removed_ms.is_some() || now_ms < c.retry_at_ms)
            || self
                .snapshot
                .per_job
                .executions
                .open()
                .any(|(_, e)| e.claims.sub == subject && !e.ended)
            // `open` holds only leases whose state is not Ended.
            || self
                .snapshot
                .leases
                .open()
                .any(|(_, lease)| lease.claims.sub == subject)
            || self.account_busy(subject, now_ms)
        {
            return false;
        }
        let disks = || {
            self.snapshot
                .per_job
                .disks
                .values()
                .filter(|d| d.sub == subject)
        };
        disks().any(|d| d.workspace_deletion_pending() && d.workspace_deletion_idle())
            || !disks().any(|d| d.workspace_deletion_pending())
    }

    /// Records a failed removal attempt and when to retry it.
    pub fn removal_failed(&mut self, subject: &str, now_ms: u64, error: &str) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let Some(closed) = next.closed.get_mut(subject) else {
            return Ok(());
        };
        closed.attempts = closed.attempts.saturating_add(1);
        let wait = REMOVAL_RETRY_MS
            .saturating_mul(1 << closed.attempts.saturating_sub(1).min(20))
            .min(REMOVAL_RETRY_MAX_MS);
        closed.retry_at_ms = now_ms.saturating_add(wait);
        if now_ms.saturating_sub(closed.since_ms) >= REMOVAL_OVERDUE_MS {
            tracing::error!(subject, attempts = closed.attempts, error, retry_in_ms = wait,
                "tenant_removal_failed_overdue: a closed account's checkout or replay removal is still pending");
        } else {
            tracing::warn!(
                subject,
                attempts = closed.attempts,
                error,
                retry_in_ms = wait,
                "tenant_removal_failed"
            );
        }
        self.save(next)
    }

    #[cfg(unix)]
    pub(crate) fn finish_account_removal(
        &mut self,
        subject: &str,
        now_ms: u64,
    ) -> Result<(), Error> {
        if self
            .snapshot
            .per_job
            .disks
            .values()
            .any(|d| d.sub == subject && d.workspace_deletion_pending())
        {
            return Ok(());
        }
        let mut next = self.snapshot.clone();
        let Some(closed) = next.closed.get_mut(subject) else {
            return Ok(());
        };
        closed.removed_ms = Some(now_ms);
        self.save(next)?;
        tracing::info!(subject, "tenant_removed");
        Ok(())
    }
}
