//! Only a follow-up to a plain capacity refusal may wait on the connection.
//! The initial request, probes, and retries of a lost reply stay short.

use super::{Client, Error, LeaseDeadline, LeaseRequest};
use std::{future::Future, time::Duration};
use tokio::time::{timeout, Instant};

pub(super) const SECONDS: u8 = 80;
pub(super) const REQUEST_LIMIT: Duration = Duration::from_secs(SECONDS as u64 + 10);
const CANCEL_DRAIN: Duration = Duration::from_secs(10);

pub(super) trait Body: serde::Serialize + Sized {
    fn waiting(&self) -> Option<Self>;
}

impl Body for LeaseRequest {
    fn waiting(&self) -> Option<Self> {
        if self.placement_hint.is_some() {
            return None;
        }
        // The wait belongs to this HTTP request, never to the saved booking.
        let mut body = self.clone();
        body.wait_s = Some(SECONDS);
        Some(body)
    }
}

// The replacement probe sends an empty object, not a lease request.
impl Body for serde_json::Value {
    fn waiting(&self) -> Option<Self> {
        None
    }
}

impl LeaseDeadline<'_> {
    pub(super) fn can_hold(&self, now: Instant) -> bool {
        matches!(self, Self::Queue { budget, .. } if budget.runs()
            && !budget.short_polls_only && budget.deadline() >= now + REQUEST_LIMIT)
    }

    pub(super) fn disable_if_unsupported<R>(&mut self, reply: &Option<Result<R, Error>>) -> bool {
        let Self::Queue { budget, .. } = self else {
            return false;
        };
        // Older brokers name the whole body for an unexpected member. Retry
        // without it once; a refusal of the original request is final.
        if matches!(reply, Some(Err(Error::RequestInvalid(Some(field))))
            if matches!(field.as_str(), "body" | "wait_s"))
        {
            budget.short_polls_only = true;
            return true;
        }
        false
    }
}

impl Client {
    /// A release ends a request already held at the broker, but can overtake
    /// one still in transit. Keep reading the reply during the first release.
    pub(super) async fn cancel_held<R>(
        &self,
        limit: &LeaseDeadline<'_>,
        request: impl Future<Output = Result<R, Error>>,
    ) -> Result<R, Error> {
        let LeaseDeadline::Queue { job, storage, .. } = limit else {
            return request.await;
        };
        let booking = storage.runner_id(*job);
        let cleanup =
            Client::new(self.route.clone()).with_account_tokens(self.account_tokens.clone());
        let (release, reply) = tokio::join!(
            biased;
            timeout(CANCEL_DRAIN, cleanup.release_booking(booking)),
            timeout(CANCEL_DRAIN, request),
        );
        let released = match &reply {
            Ok(Err(Error::NoCapacity(_) | Error::WorkspaceBusy(_))) => release.ok(),
            // Save a late grant first: a rented machine needs a finish report
            // instead of a release. Provisioning needs the normal second release.
            Ok(_) => None,
            Err(_) => Some(cleanup.release_booking(booking).await),
        };
        if matches!(
            released,
            Some(Ok(()) | Err(Error::NotGranted | Error::Released | Error::Finished))
        ) {
            // Until this save succeeds, cancel_hosted_before_run will still
            // see an unsettled booking and repeat the idempotent release.
            let _ = storage.hosted_settlement_update(*job, false, |state| {
                if !state.run_sent() && state.runner_id(*job) == booking {
                    state.finish_done = true;
                }
            });
        }
        reply.unwrap_or(Err(Error::Cancelled))
    }
}
