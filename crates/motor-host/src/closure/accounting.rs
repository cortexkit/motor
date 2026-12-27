use super::account_closure_key;
use crate::billing::finalize_ready_job;
use crate::config::HostSettings;
use crate::state::settlement::{defer_usage, finalize_usage, Winner};
use crate::state::{jobs::WorkspaceDisk, Host, LeaseState, Record, Snapshot, Table};
use std::collections::BTreeSet;

enum Scope<'a> {
    Changed,
    Completed(&'a BTreeSet<String>),
    Startup,
}

impl Host {
    pub(crate) fn scrub_accounting_at_start(&self, next: &mut Snapshot) {
        if self.owns_account_removal() && !next.closed.is_empty() {
            scrub(next, Scope::Startup);
        }
    }

    pub(crate) fn scrub_accounting_at_save(&self, next: &mut Snapshot) {
        if !self.owns_account_removal() || next.closed.is_empty() {
            return;
        }
        let completed: BTreeSet<_> = next
            .closed
            .changed_keys()
            .filter(|sub| {
                removed_at(next, sub).is_some() && removed_at(&self.snapshot, sub).is_none()
            })
            .cloned()
            .collect();
        if !completed.is_empty() {
            scrub(next, Scope::Completed(&completed));
        }
        // A late terminal writer or an exit receipt can still save job records
        // after removal. Never journal their result or checkout identity again.
        scrub(next, Scope::Changed);
    }

    fn owns_account_removal(&self) -> bool {
        !self.provider_managed && matches!(self.settings, HostSettings::PerJob(_))
    }
}

fn removed_at(snapshot: &Snapshot, sub: &str) -> Option<u64> {
    snapshot
        .closed
        .get(sub)?
        .removed_ms
        .filter(|_| account_closure_key(sub))
}

fn finished_subject<'a>(next: &'a Snapshot, job: &str) -> Option<&'a str> {
    let lease = next.leases.get(job);
    let execution = next.per_job.executions.get(job);
    if lease.is_some_and(|l| l.state != LeaseState::Ended) || execution.is_some_and(|e| !e.ended) {
        return None;
    }
    match (lease, execution) {
        (Some(l), Some(e)) if l.claims.sub != e.claims.sub => None,
        (Some(l), _) => Some(&l.claims.sub),
        (_, Some(e)) => Some(&e.claims.sub),
        _ => None,
    }
}

pub(super) fn retains_job_output(next: &Snapshot, job: &str) -> bool {
    next.billing
        .get(job)
        .is_some_and(|b| b.terminal.is_some() || b.synthesized_output.is_some())
}

pub(super) fn retains_disk_identity(disk: &WorkspaceDisk) -> bool {
    disk.repository_key.is_some()
        || !disk.workspace_key_hash.is_empty()
        || !disk.have.is_empty()
        || disk.forked_from.is_some()
}

impl Scope<'_> {
    fn removed_at(&self, next: &Snapshot, sub: &str) -> Option<u64> {
        if matches!(self, Self::Completed(subjects) if !subjects.contains(sub)) {
            return None;
        }
        removed_at(next, sub)
    }

    fn select<V>(
        &self,
        table: &Table<V>,
        select: impl Fn(&str, &V) -> Option<u64>,
    ) -> Vec<(String, u64)> {
        let pick = |(key, value): (&String, &V)| {
            let removed_ms = select(key, value)?;
            Some((key.clone(), removed_ms))
        };
        match self {
            Self::Changed => table
                .changed_keys()
                .filter_map(|key| pick((key, table.get(key)?)))
                .collect(),
            Self::Completed(_) | Self::Startup => table.iter().filter_map(pick).collect(),
        }
    }
}

fn scrub(next: &mut Snapshot, scope: Scope<'_>) {
    let jobs = scope.select(&next.billing, |job, b| {
        if b.terminal.is_none() && b.synthesized_output.is_none() {
            return None;
        }
        scope.removed_at(next, finished_subject(next, job)?)
    });
    for (job, removed_ms) in jobs {
        freeze_terminal_usage(next, &job, removed_ms);
        let b = next.billing.get_mut(&job).expect("selected billing record");
        b.terminal = None;
        b.synthesized_output = None;
    }

    let leases = scope.select(&next.leases, |job, l| {
        l.claims.workspace_key_hash.as_ref()?;
        scope.removed_at(next, finished_subject(next, job)?)
    });
    for (job, _) in leases {
        next.leases.get_mut(&job).unwrap().claims.workspace_key_hash = None;
    }

    let executions = scope.select(&next.per_job.executions, |job, e| {
        e.claims.workspace_key_hash.as_ref()?;
        scope.removed_at(next, finished_subject(next, job)?)
    });
    for (job, _) in executions {
        next.per_job
            .executions
            .get_mut(&job)
            .unwrap()
            .claims
            .workspace_key_hash = None;
    }

    let tombstones = scope.select(&next.per_job.disks, |_, d| {
        if d.workspace_deletion_pending() || d.is_open() || !retains_disk_identity(d) {
            return None;
        }
        scope.removed_at(next, &d.sub)
    });
    for (id, _) in tombstones {
        let disk = next.per_job.disks.get_mut(&id).unwrap();
        disk.repository_key = None;
        disk.workspace_key_hash.clear();
        disk.have.clear();
        disk.forked_from = None;
    }
}

fn freeze_terminal_usage(next: &mut Snapshot, job: &str, removed_ms: u64) {
    let b = &next.billing[job];
    let execution = next.per_job.executions.get(job);
    let evidence = execution.and_then(|e| e.evidence.as_ref());
    if b.terminal.is_none()
        || b.usage.is_some()
        || evidence.is_some_and(|e| e.usage_inputs.is_some())
        || next.zero_usage.contains_key(job)
    {
        // Typed usage, frozen inputs and no-start reports can all outlive
        // the terminal without losing anything needed to report usage.
        return;
    }
    let Some(lease) = next.leases.get(job) else {
        return;
    };
    let observed_end = lease.ended_at_ms.unwrap_or(removed_ms);
    let guest_won = !b.host_settled
        && evidence.is_none_or(|e| e.winner.is_none())
        && b.terminal.as_ref().is_some_and(|t| {
            t["type"] == "terminal"
                && t["job_id"] == job
                && t["outcome"]["type"]
                    .as_str()
                    .is_some_and(|kind| kind != "outcome_unknown")
        });
    let wait_for_receipt = execution.is_some();
    let hosted = next.billing.get_mut(job).unwrap().hosted_terminal.take();
    finalize_ready_job(next, job, observed_end);
    if let Some(hosted) = hosted {
        next.billing.get_mut(job).unwrap().hosted_terminal = Some(hosted);
    }
    if wait_for_receipt {
        // Older rows can contain only the guest terminal. Freeze its selected
        // outcome so that a later exit receipt adds egress without replacing it.
        defer_usage(next, job);
        if guest_won {
            next.per_job
                .executions
                .get_mut(job)
                .unwrap()
                .evidence
                .as_mut()
                .unwrap()
                .winner = Some(Winner::Guest);
        }
        finalize_usage(next, job);
    }
}
