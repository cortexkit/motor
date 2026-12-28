//! Asks the broker to place one waiting job before its project's other
//! waiting builds.

use super::{Client, Error};
use serde_json::{json, Value};

const PATH: &str = "/v1/leases/first";

/// Why the broker did not put the job first. The job keeps its place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FirstError {
    /// The broker has no waiting lease request with this queue key: the job
    /// was placed, its request expired, or it waits for its own checkout.
    NotWaiting,
    /// The account does not have the feature.
    NotAllowed,
    /// The broker does not know this route.
    BrokerTooOld,
    Unreachable,
    /// The account's sign-in failed, so the broker got no usable request.
    SignIn(Error),
    /// Any answer the contract does not describe, by its HTTP status.
    Unexpected(u16),
}

impl Client {
    /// `queue_key` is the key in the job's own lease requests, which the broker
    /// calls `job_id` on this route. Returns how many other builds of the
    /// project wait on the same platform. Repeating the call changes nothing,
    /// so a lost answer is safe to retry.
    pub(crate) async fn put_first(&self, queue_key: &str) -> Result<u64, FirstError> {
        let bearer = self.bearer().await.map_err(FirstError::SignIn)?;
        let reply = self
            .post_with_refresh(PATH, &json!({"job_id": queue_key}), bearer, false)
            .await
            .map_err(|error| match error {
                Error::Broker | Error::BrokerTransport => FirstError::Unreachable,
                error => FirstError::SignIn(error),
            })?;
        let status = reply.status().as_u16();
        let body = match reply.json::<Value>().await {
            Err(error) if super::broker_reply_lost(&error) => return Err(FirstError::Unreachable),
            body => body.unwrap_or_default(),
        };
        match (status, body["error"].as_str()) {
            (200, _) if body["result"] == "first" => body["ahead_of"]
                .as_u64()
                .ok_or(FirstError::Unexpected(status)),
            (404, Some("not_waiting")) => Err(FirstError::NotWaiting),
            // A broker with this route names the reason for every 404.
            (404, _) => Err(FirstError::BrokerTooOld),
            (403, Some("queue_first_not_allowed")) => Err(FirstError::NotAllowed),
            (401, _) => Err(FirstError::SignIn(Error::Auth)),
            _ => Err(FirstError::Unexpected(status)),
        }
    }
}
