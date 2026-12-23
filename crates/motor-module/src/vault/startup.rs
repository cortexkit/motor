//! Waiting for the vault to recognise ck-motor after a start.
//!
//! The daemon accepts ck-motor's connection before it has recognised it as a
//! first-party module, and the vault answers a caller it doesn't recognise with
//! `not_found`, the same answer as for something that isn't there. Recognition
//! takes a second or two, and up to about 20 seconds until everything is back.
//! A refusal in that time says nothing about the account or its permissions.
use std::time::Duration;
use tokio::time::Instant;

/// How long after the start a vault refusal can still mean "not ready yet".
pub(crate) const WINDOW: Duration = Duration::from_secs(30);

/// How long is left until `until`, a startup window's end.
pub(crate) fn left(until: Option<Instant>) -> Duration {
    until.map_or(Duration::ZERO, |until| {
        until.saturating_duration_since(Instant::now())
    })
}

/// When to ask the vault again: after the delay it named, or else after one
/// second, doubling up to eight.
pub(crate) struct Backoff(Duration);

impl Default for Backoff {
    fn default() -> Self {
        Self(Duration::from_secs(1))
    }
}

impl Backoff {
    /// The next time to ask, at most `limit`.
    pub(crate) fn next(&mut self, hint_ms: Option<u64>, limit: Instant) -> Instant {
        let delay = hint_ms.map(Duration::from_millis).unwrap_or_else(|| {
            let delay = self.0;
            self.0 = (self.0 * 2).min(Duration::from_secs(8));
            delay
        });
        Instant::now()
            .checked_add(delay)
            .unwrap_or(limit)
            .min(limit)
    }
}
