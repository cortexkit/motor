//! `ck motor cancel --any`: ends a build of this computer that something else
//! started. It finds the job by its ID alone and then sends the same cancel as
//! the job's own caller would.

use super::{
    builds::{self, State},
    first::{ambiguous, job_prefix, not_a_job_id, not_found, Refusal},
    Motor,
};
use crate::storage::Job;
use motor_protocol::{CancelRequest, Killed, Outcome, TerminalRecord, Uuid};
use serde::{Deserialize, Serialize};

/// The operation name. Like the other operator-only operations it is served
/// on direct local routes only and is not listed in the module manifest.
pub(crate) const OPERATION: &str = "hosted.cancel_any";

/// What the caller of such a job reads in its result, so nobody looks for a
/// fault in the build.
pub(crate) const ENDED: &str = "ended with `ck motor cancel --any` on this computer";

pub(crate) use super::first::Request;

#[derive(Debug, Deserialize, Serialize, PartialEq)]
pub(crate) struct Reply {
    pub(crate) job_id: Uuid,
    pub(crate) platform: String,
    pub(crate) project: Option<String>,
    pub(crate) folder: Option<String>,
    pub(crate) was: Was,
}

/// What the build did when the cancel arrived.
#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Was {
    Open {
        state: State,
        since_ms: u64,
    },
    /// Only the outcome: a stored refusal text can name servers.
    Ended(Box<TerminalRecord>),
}

/// Says in `terminal` that `ck motor cancel --any` ended the job. The outcome
/// stays as it is, and a job that ended on its own first gets no such text.
pub(crate) fn explain(terminal: &mut TerminalRecord, job: Option<&Job>) {
    if !job.is_some_and(|job| job.ended_by_other) {
        return;
    }
    if is_cancelled(terminal) {
        terminal.refusal_detail = Some(ENDED.into());
    } else if awaits_result(terminal) {
        // The server took the cancel but never sent the job's result.
        terminal.refusal_detail = Some(format!("{ENDED}; {}", crate::hosted::CANCEL_ACKNOWLEDGED));
    }
}

fn is_cancelled(terminal: &TerminalRecord) -> bool {
    terminal.outcome == Outcome::Cancelled || terminal.killed == Some(Killed::Cancel)
}

fn awaits_result(terminal: &TerminalRecord) -> bool {
    terminal.refusal_detail.as_deref() == Some(crate::hosted::CANCEL_ACKNOWLEDGED)
}

fn outcome_only(id: Uuid, job: &Job) -> TerminalRecord {
    let stored = job
        .local_terminal
        .as_ref()
        .or(job.remote_terminal.as_ref())
        .or_else(|| job.hosted.as_ref()?.terminal.as_ref());
    let outcome = match stored {
        Some(terminal) if awaits_result(terminal) => Outcome::Cancelled,
        Some(terminal) => terminal.outcome.clone(),
        None => Outcome::OutcomeUnknown,
    };
    let mut ended = TerminalRecord::new(id, outcome, 0, 0, 0);
    ended.killed = stored.and_then(|terminal| terminal.killed.clone());
    if let Some(route) = job.hosted_route_ref().filter(|_| job.hides_hosted_names()) {
        crate::agent_route::redact_terminal(&mut ended, route);
    }
    ended
}

impl Motor {
    pub(crate) fn explain_cancel(&self, id: Uuid, terminal: &mut TerminalRecord) {
        explain(terminal, self.storage.job(id).as_ref());
    }

    pub(crate) async fn cancel_any(&self, wanted: &str) -> Result<Reply, Refusal> {
        let prefix = job_prefix(wanted).ok_or_else(not_a_job_id)?;
        let (id, job) = self.named_job(&prefix)?;
        let mut reply = Reply {
            job_id: id,
            platform: builds::platform(&job).into(),
            project: self.storage.project_and_start(id).0,
            folder: builds::folder(&job),
            was: Was::Ended(Box::new(outcome_only(id, &job))),
        };
        if !job.is_open() {
            return Ok(reply);
        }
        let build = self.build(id, &job);
        let failed = |error: std::io::Error| Refusal {
            code: "motor_cancel_failed",
            message: format!("{id} was not cancelled: {error}"),
        };
        self.storage.mark_ended_by_other(id).map_err(failed)?;
        self.cancel(CancelRequest::new(id)).await.map_err(failed)?;
        tracing::info!(job_id = %id, state = ?build.state, "job cancelled by someone else than its caller");
        reply.was = Was::Open {
            state: build.state,
            since_ms: build.since_ms,
        };
        Ok(reply)
    }

    /// The one job `prefix` names. Ended jobs matter only when no other job
    /// matches, to say what became of the job.
    fn named_job(&self, prefix: &str) -> Result<(Uuid, Job), Refusal> {
        let (mut open, mut ended): (Vec<_>, Vec<_>) = self
            .storage
            .jobs_starting_with(prefix)
            .into_iter()
            .partition(|(_, job)| job.is_open());
        let (jobs, what) = if open.is_empty() {
            (&mut ended, "ended builds")
        } else {
            (&mut open, "builds")
        };
        match jobs.len() {
            0 => Err(not_found(prefix)),
            1 => Ok(jobs.remove(0)),
            _ => Err(ambiguous(prefix, what, jobs.iter().map(|(id, _)| *id))),
        }
    }
}

#[cfg(test)]
mod tests;
