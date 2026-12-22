//! Closed customer accounts: the broker lists them, the host stops admitting
//! their jobs, and once their last job has drained it has the VM helper
//! remove the shared tenant or delete the account's per-job checkout disks.
//!
//! The broker's heartbeat reply lists erasure orders and other closed
//! subjects (`acct:<ULID>` or `org:<ULID>`) in `closed_subjects`. An older
//! broker may omit the member. Closure is permanent, even after the broker
//! stops listing a subject. The sender only confirms erasure for subjects in
//! its last reply.
//! In shared-tenant mode only the provisioning bindings map subjects to
//! tenants. In per-job mode the host checks its checkout disks and executions.
use crate::{
    config::HostSettings,
    state::{Error, Host, LeaseState},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// How long after a closed tenant's last job ended the host waits before
/// removing it: the runner keeps a finished job's record and output this long
/// (motor-runner's `RETENTION_MS`), so a client can still fetch its result.
pub const RUNNER_RETENTION_MS: u64 = 24 * 60 * 60 * 1000;
/// A removal still pending this long after the account closed is logged once
/// as an overdue error, and every failed attempt after it as an error too.
/// The public privacy page promises the tenant disk is deleted within 30 days
/// of closure; the helper deletes quarantined data 7 days after removal, so
/// removal must happen well before day 23.
pub const REMOVAL_OVERDUE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// The first retry of a failed removal waits this long; each further failure
/// doubles the wait up to `REMOVAL_RETRY_MAX_MS`.
pub const REMOVAL_RETRY_MS: u64 = 60 * 1000;
pub const REMOVAL_RETRY_MAX_MS: u64 = 6 * 60 * 60 * 1000;

/// A closure reported by the broker, for a shared tenant or a per-job account.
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
    /// The helper's quarantine folder for the removed data.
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

/// A subject contains a colon, which cannot occur in a provisioned tenant name.
pub(crate) fn account_closure_key(key: &str) -> bool {
    motor_lease::valid_erasure_subject(key)
}

impl Host {
    /// Records closures durably and returns the newly closed tenants or
    /// per-job subjects. Provider-managed sandbox hosts ignore the list.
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
            if per_job {
                continue;
            }
            for tenant in self.tenants.values().filter(|t| &t.sub == subject) {
                if next.closed.contains_key(&tenant.tenant) {
                    continue;
                }
                next.closed.insert(
                    tenant.tenant.clone(),
                    ClosedTenant {
                        sub: subject.clone(),
                        since_ms: now_ms,
                        ..ClosedTenant::default()
                    },
                );
                changed = true;
                tracing::warn!(tenant = tenant.tenant, "tenant_account_closed");
                closed.push(tenant.tenant.clone());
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
        // A shared-tenant host cannot verify the helper's purge or reconstruct
        // its historical inventory. Its operator must record disk wipes instead.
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
        // Per-job warm entries all come from checkout disks. Use the full
        // ledger rather than the capped warm list sent to the broker.
        for disk in self
            .snapshot
            .per_job
            .disks
            .values()
            .filter(|d| d.workspace_deletion_pending())
        {
            candidates.remove(disk.sub.as_str());
        }
        for lease in self
            .snapshot
            .leases
            .values()
            .filter(|l| l.state != LeaseState::Ended)
        {
            candidates.remove(lease.claims.sub.as_str());
        }
        for e in self.snapshot.per_job.executions.values() {
            if !e.ended || !self.is_removed(&e.claims.sub) {
                candidates.remove(e.claims.sub.as_str());
            }
        }
        // A host can retain shared-tenant quarantine records after switching modes.
        for (key, tenant) in &self.snapshot.closed {
            if !account_closure_key(key) {
                candidates.remove(tenant.sub.as_str());
            }
        }
        for tenant in self.tenants.values() {
            candidates.remove(tenant.sub.as_str());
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
    /// Also logs, once, removals still pending after `REMOVAL_OVERDUE_MS`.
    pub fn removals_due(&mut self, now_ms: u64) -> Result<Vec<String>, Error> {
        let mut overdue = Vec::new();
        let mut due = Vec::new();
        let mut waits_on = BTreeMap::new();
        let per_job = matches!(self.settings, HostSettings::PerJob(_));
        for (tenant, closed) in self.snapshot.closed.open() {
            if per_job != account_closure_key(tenant) {
                continue;
            }
            if now_ms.saturating_sub(closed.since_ms) >= REMOVAL_OVERDUE_MS
                && !closed.overdue_logged
            {
                overdue.push(tenant.clone());
            }
            // An account waits a day after its last job. As long as the job
            // found before still holds it back, look at no other lease: this
            // runs on every tick, and the host keeps thousands of them.
            if per_job {
                let waiting = self
                    .removal_waits_on
                    .get(tenant)
                    .filter(|job| self.results_kept(job, tenant, now_ms));
                if let Some(job) = waiting {
                    waits_on.insert(tenant.clone(), job.clone());
                    continue;
                }
            }
            if now_ms >= closed.retry_at_ms
                && if per_job {
                    self.account_removal_ready(tenant, now_ms)
                } else {
                    self.removal_ready(tenant, now_ms)
                }
            {
                due.push(tenant.clone());
            } else if per_job {
                if let Some(job) = self
                    .snapshot
                    .leases
                    .keys()
                    .find(|job| self.results_kept(job, tenant, now_ms))
                {
                    waits_on.insert(tenant.clone(), job.clone());
                }
            }
        }
        self.removal_waits_on = waits_on;
        if !overdue.is_empty() {
            let mut next = self.snapshot.clone();
            for tenant in &overdue {
                let closed = next.closed.get_mut(tenant).expect("closed tenant");
                if per_job {
                    tracing::error!(subject = tenant, since_ms = closed.since_ms,
                        attempts = closed.attempts,
                        "tenant_removal_overdue: a closed account's checkout or replay removal is still pending");
                } else {
                    tracing::error!(
                        tenant,
                        since_ms = closed.since_ms,
                        attempts = closed.attempts,
                        "tenant_removal_overdue: a closed account's tenant disk is still on this host"
                    );
                }
                closed.overdue_logged = true;
            }
            self.save(next)?;
        }
        Ok(due)
    }

    /// Whether this job of `subject` ended so recently that its results must
    /// stay attachable, which alone rules out removing the account.
    fn results_kept(&self, job: &str, subject: &str, now_ms: u64) -> bool {
        self.snapshot.leases.get(job).is_some_and(|lease| {
            lease.claims.sub == subject
                && lease
                    .ended_at_ms
                    .is_some_and(|end| now_ms.saturating_sub(end) < RUNNER_RETENTION_MS)
        })
    }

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
        {
            return false;
        }
        let mut last_end = None;
        for lease in self
            .snapshot
            .leases
            .values()
            .filter(|l| l.claims.sub == subject)
        {
            if lease.state != LeaseState::Ended {
                return false;
            }
            last_end = last_end.max(lease.ended_at_ms);
        }
        let disks = || {
            self.snapshot
                .per_job
                .disks
                .values()
                .filter(|d| d.sub == subject)
        };
        // Keep results attachable for a day; use disk recency when no lease end survives.
        let anchor = last_end.or_else(|| {
            disks()
                .filter_map(|d| d.storage.as_ref().map(|s| s.last_used_ms))
                .max()
        });
        anchor.is_none_or(|end| now_ms.saturating_sub(end) >= RUNNER_RETENTION_MS)
            && (disks().any(|d| d.workspace_deletion_pending() && d.workspace_deletion_idle())
                || !disks().any(|d| d.workspace_deletion_pending()))
    }

    /// The removal conditions other than backoff; rechecked under the
    /// tenant's operation lock just before the helper is asked.
    pub fn removal_ready(&self, tenant: &str, now_ms: u64) -> bool {
        if !self.is_closed(tenant) || self.is_removed(tenant) || self.is_suspending(tenant) {
            return false;
        }
        let leases: Vec<_> = self
            .snapshot
            .leases
            .values()
            .filter(|l| l.tenant == tenant)
            .collect();
        let open = leases.iter().any(|l| l.state != LeaseState::Ended);
        let last_end = leases.iter().filter_map(|l| l.ended_at_ms).max();
        let drained = last_end.is_none_or(|end| now_ms.saturating_sub(end) >= RUNNER_RETENTION_MS);
        !open && drained && !self.tenant_busy(tenant)
    }
    /// Records a failed removal attempt and when to retry it.
    pub fn removal_failed(&mut self, tenant: &str, now_ms: u64, error: &str) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let Some(closed) = next.closed.get_mut(tenant) else {
            return Ok(());
        };
        closed.attempts = closed.attempts.saturating_add(1);
        let wait = REMOVAL_RETRY_MS
            .saturating_mul(1 << closed.attempts.saturating_sub(1).min(20))
            .min(REMOVAL_RETRY_MAX_MS);
        closed.retry_at_ms = now_ms.saturating_add(wait);
        let overdue = now_ms.saturating_sub(closed.since_ms) >= REMOVAL_OVERDUE_MS;
        if account_closure_key(tenant) {
            if overdue {
                tracing::error!(subject = tenant, attempts = closed.attempts, error, retry_in_ms = wait,
                    "tenant_removal_failed_overdue: a closed account's checkout or replay removal is still pending");
            } else {
                tracing::warn!(
                    subject = tenant,
                    attempts = closed.attempts,
                    error,
                    retry_in_ms = wait,
                    "tenant_removal_failed"
                );
            }
        } else if overdue {
            tracing::error!(tenant, attempts = closed.attempts, error, retry_in_ms = wait,
                "tenant_removal_failed_overdue: a closed account's tenant disk is still on this host");
        } else {
            tracing::warn!(
                tenant,
                attempts = closed.attempts,
                error,
                retry_in_ms = wait,
                "tenant_removal_failed"
            );
        }
        self.save(next)
    }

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
    /// Records a completed removal and forgets the tenant: its binding is
    /// gone, so no token can be admitted for it again.
    pub fn tenant_removed(
        &mut self,
        tenant: &str,
        quarantine: &str,
        now_ms: u64,
    ) -> Result<(), Error> {
        let mut next = self.snapshot.clone();
        let Some(closed) = next.closed.get_mut(tenant) else {
            return Ok(());
        };
        closed.removed_ms = Some(now_ms);
        closed.quarantine = Some(quarantine.to_owned());
        next.vms.remove(tenant);
        self.save(next)?;
        self.tenants.retain(|_, t| t.tenant != tenant);
        self.guest_unready(tenant);
        tracing::info!(tenant, quarantine, "tenant_removed");
        Ok(())
    }
}
