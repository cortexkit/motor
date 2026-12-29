//! `ck motor first`: puts one waiting build before the other waiting builds of
//! its project. The broker keeps the order; this side finds the job and
//! explains refusals from what the store knows about it.

use super::{wait_cause::WaitCause, Motor};
use crate::{hosted::first::FirstError, storage::Job};
use motor_protocol::Uuid;
use serde::{Deserialize, Serialize};

/// The operation name. Like the other operator-only operations it is served
/// on direct local routes only and is not listed in the module manifest.
pub(crate) const OPERATION: &str = "hosted.first";

/// The shortest job ID prefix the command accepts: the UUIDv7 timestamp
/// `xxxxxxxx-xxxx`. A shorter prefix would match every job of a period.
pub(crate) const MIN_PREFIX: usize = 13;

#[derive(Deserialize, Serialize)]
pub(crate) struct Request {
    /// A full job ID or the start of one.
    pub(crate) job_id: String,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) job_id: Uuid,
    /// How many other builds of the project wait behind this one.
    pub(crate) ahead_of: u64,
}

/// A refusal as one plain sentence for the operator.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

fn refusal(code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal {
        code,
        message: message.into(),
    }
}

/// `text` as the start of a canonical job ID, or `None` when it can't be one.
pub(crate) fn job_prefix(text: &str) -> Option<String> {
    let valid = (MIN_PREFIX..=36).contains(&text.len())
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        });
    valid.then(|| text.to_ascii_lowercase())
}

pub(super) fn not_a_job_id() -> Refusal {
    refusal(
        "invalid_params",
        format!("a job ID or at least its first {MIN_PREFIX} characters is needed"),
    )
}

pub(super) fn not_found(prefix: &str) -> Refusal {
    refusal(
        "motor_job_not_found",
        format!("no build here has a job ID that starts with {prefix}"),
    )
}

pub(super) fn ambiguous(prefix: &str, what: &str, ids: impl Iterator<Item = Uuid>) -> Refusal {
    let ids: Vec<_> = ids.map(|id| id.to_string()).collect();
    refusal(
        "motor_job_ambiguous",
        format!(
            "{prefix} fits several {what}: {}; give more of the job ID",
            ids.join(", ")
        ),
    )
}

/// The key the job's lease requests carry, or why the job doesn't wait for a
/// server. The broker keeps a line for each platform.
fn queue_key(id: Uuid, job: &Job) -> Result<String, Refusal> {
    let not_waiting =
        |state: String| Err(refusal("motor_job_not_waiting", format!("{id} {state}")));
    let route = job.hosted_route_ref();
    if job.local_terminal.is_some()
        || job.remote_terminal.is_some()
        || route.is_some_and(|route| route.terminal.is_some())
    {
        return not_waiting("is no longer waiting: it has already finished".into());
    }
    let Some(route) = route else {
        return not_waiting("doesn't wait for a server from the broker".into());
    };
    if job.pending_cancel {
        return not_waiting("is no longer waiting: it is being cancelled".into());
    }
    if route.started_at_ms.is_some() {
        return not_waiting("is no longer waiting: it is already running".into());
    }
    if route.run_sent() || route.placement.is_some() {
        return not_waiting("is no longer waiting: it already has a server".into());
    }
    // A lease request saved by an older version has no queue key. The broker
    // then queues it under the lease's own job ID.
    route
        .lease_queue_key
        .clone()
        .or_else(|| Some(route.lease_request.as_ref()?.job_id.clone()))
        .map_or_else(
            || not_waiting("hasn't asked for a server yet; try again in a few seconds".into()),
            Ok,
        )
}

fn broker_refusal(id: Uuid, error: FirstError) -> Refusal {
    match error {
        FirstError::NotWaiting => refusal(
            "motor_job_not_waiting",
            // The broker also answers this while a Boat machine starts for the
            // job. That start can fail, and then the job waits again.
            format!("{id} isn't in the line right now: a server may just be starting for it; if it still waits in a few minutes, try again"),
        ),
        FirstError::NotAllowed => refusal(
            "motor_first_not_allowed",
            "this account may not put one of its builds first",
        ),
        FirstError::BrokerTooOld => refusal(
            "motor_first_broker_too_old",
            "the build broker is too old to put a build first",
        ),
        FirstError::Unreachable => refusal(
            "motor_first_broker_unreachable",
            "the build broker can't be reached; try again",
        ),
        FirstError::SignIn(crate::hosted::Error::AccountAuthRequired) => refusal(
            "motor_first_sign_in",
            "the build broker needs a signed-in account; run `ck account login`",
        ),
        FirstError::SignIn(crate::hosted::Error::AccountNotFound) => refusal(
            "motor_first_sign_in",
            crate::causes::ACCOUNT_PERMISSION_MESSAGE,
        ),
        FirstError::SignIn(error) => refusal(
            "motor_first_sign_in",
            format!("signing in to the build broker failed ({})", error.code()),
        ),
        FirstError::Unexpected(status) => refusal(
            "motor_first_broker_refused",
            format!("the build broker gave an unexpected answer (HTTP {status})"),
        ),
    }
}

impl Motor {
    pub(crate) async fn put_first(&self, wanted: &str) -> Result<Reply, Refusal> {
        let prefix = job_prefix(wanted).ok_or_else(not_a_job_id)?;
        let (id, queue_key) = self.waiting_job(&prefix)?;
        let route = self
            .hosted_state(id)
            .ok_or_else(|| broker_refusal(id, FirstError::NotWaiting))?;
        match self.hosted_client(route).put_first(&queue_key).await {
            Ok(ahead_of) => {
                tracing::info!(job_id = %id, ahead_of, "job goes first in its project");
                // The broker keeps the order; the mark is only for `ck motor list`.
                if let Err(error) = self.storage.mark_went_first(id) {
                    tracing::warn!(job_id = %id, %error, "could not store that the job goes first");
                }
                Ok(Reply {
                    job_id: id,
                    ahead_of,
                })
            }
            Err(error) => {
                tracing::info!(job_id = %id, ?error, "job was not put first");
                Err(if error == FirstError::NotWaiting {
                    self.left_the_queue(id)
                } else {
                    broker_refusal(id, error)
                })
            }
        }
    }

    /// The one waiting job `prefix` names. Jobs that no longer wait matter only
    /// when no waiting job matches, to say what became of the job.
    fn waiting_job(&self, prefix: &str) -> Result<(Uuid, String), Refusal> {
        let (mut waiting, mut others) = (Vec::new(), Vec::new());
        for (id, job) in self.storage.jobs_starting_with(prefix) {
            match queue_key(id, &job) {
                Ok(key) => waiting.push((id, key)),
                Err(refusal) => others.push((id, refusal)),
            }
        }
        match (waiting.len(), others.len()) {
            (1, _) => Ok(waiting.remove(0)),
            (0, 1) => Err(others.remove(0).1),
            (0, 0) => Err(not_found(prefix)),
            (0, _) => Err(refusal(
                "motor_job_not_waiting",
                format!("no build whose job ID starts with {prefix} is waiting for a server"),
            )),
            _ => Err(ambiguous(
                prefix,
                "waiting builds",
                waiting.iter().map(|(id, _)| *id),
            )),
        }
    }

    /// Why the broker doesn't list a job that the store showed as waiting.
    fn left_the_queue(&self, id: Uuid) -> Refusal {
        // The job may have been placed or ended while the broker was asked.
        if let Some(Err(refusal)) = self.storage.job(id).map(|job| queue_key(id, &job)) {
            return refusal;
        }
        // While the job's own checkout is busy, the broker doesn't queue it
        // for a server at all, so there is no place to change yet.
        let busy_checkout = self
            .health_progress
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|(_, reporter)| reporter.hosted_lease_wait())
            .is_some_and(|wait| wait.cause == WaitCause::Checkout);
        if busy_checkout {
            return refusal(
                "motor_job_not_waiting",
                format!("{id} waits for its own checkout, not for a server; it can go first once another build of that checkout ends"),
            );
        }
        broker_refusal(id, FirstError::NotWaiting)
    }
}

#[cfg(test)]
pub(super) mod tests;
