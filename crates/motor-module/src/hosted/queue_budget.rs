//! How long a job may still wait for a server. The clock runs only while the
//! job waits for room. It stands still while an earlier job holds the checkout,
//! while files are sent, and as soon as a server is granted; from then on the
//! server counts, with what is left here as its limit.

use serde::{Deserialize, Serialize};
use tokio::time::{Duration, Instant};

fn whole_ms(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

/// The budget of a job while it is being placed. One of these goes through all
/// bookings of a submission, so none of them starts the wait anew.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QueueBudget {
    limit_ms: u64,
    spent_ms: u64,
    running_since: Option<Instant>,
}

impl QueueBudget {
    /// The clock stands still until [`Self::run`].
    pub(crate) fn new(limit_s: u64, spent_ms: u64) -> Self {
        Self {
            limit_ms: limit_s.saturating_mul(1000),
            spent_ms,
            running_since: None,
        }
    }

    pub(crate) fn run(&mut self) {
        self.running_since.get_or_insert_with(Instant::now);
    }

    pub(crate) fn runs(&self) -> bool {
        self.running_since.is_some()
    }

    pub(crate) fn pause(&mut self) {
        self.spent_ms = self.spent_ms();
        self.running_since = None;
    }

    fn spent_ms(&self) -> u64 {
        self.running_since.map_or(self.spent_ms, |since| {
            self.spent_ms.saturating_add(whole_ms(since.elapsed()))
        })
    }

    /// When the budget runs out if the clock runs from now on.
    pub(crate) fn deadline(&self) -> Instant {
        self.running_since.unwrap_or_else(Instant::now)
            + Duration::from_millis(self.limit_ms.saturating_sub(self.spent_ms))
    }

    /// What `Run` carries as the job's limit on its server. Zero still gives the
    /// job the start that a server with room offers it at once.
    pub(crate) fn left_s(&self) -> u64 {
        self.limit_ms.saturating_sub(self.spent_ms()).div_ceil(1000)
    }

    pub(crate) fn is_spent(&self) -> bool {
        self.spent_ms() >= self.limit_ms
    }

    pub(crate) fn saved(&self) -> SavedBudget {
        SavedBudget {
            spent_ms: self.spent_ms(),
            running_since_ms: self.running_since.map(|_| crate::storage::now_ms()),
        }
    }
}

/// The budget as the store keeps it. It is written when the clock starts or
/// stops, together with what makes it do so, and never on a timer. A job of an
/// older ck-motor has none, and an older one drops it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedBudget {
    spent_ms: u64,
    /// Since when the clock runs, by the wall clock, which also counts while
    /// ck-motor is stopped. None while it stands still.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    running_since_ms: Option<u64>,
}

impl SavedBudget {
    pub(crate) fn left_ms(self, limit_s: u64, now_ms: u64) -> u64 {
        let running = self
            .running_since_ms
            .map_or(0, |since| now_ms.saturating_sub(since));
        limit_s
            .saturating_mul(1000)
            .saturating_sub(self.spent_ms.saturating_add(running))
    }

    /// When the job gives up. None while the clock stands still.
    pub(crate) fn gives_up_at_ms(self, limit_s: u64) -> Option<u64> {
        let since = self.running_since_ms?;
        Some(since.saturating_add(self.left_ms(limit_s, since)))
    }

    /// Adds what the job waited on a server that didn't start it.
    pub(crate) fn spend(&mut self, ms: u64) {
        self.spent_ms = self.spent_ms.saturating_add(ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_running_time_is_spent_and_the_saved_form_says_the_same() {
        let mut budget = QueueBudget::new(5, 0);
        let advance = |ms| tokio::time::advance(Duration::from_millis(ms));
        advance(60_000).await;
        assert_eq!((budget.left_s(), budget.is_spent()), (5, false));
        assert_eq!(budget.saved(), SavedBudget::default());
        budget.run();
        let end = budget.deadline();
        advance(1_500).await;
        budget.run();
        assert_eq!(budget.deadline(), end, "a running clock isn't set back");
        assert_eq!(budget.left_s(), 4);
        budget.pause();
        advance(20_000).await;
        assert_eq!(budget.left_s(), 4);
        assert_eq!(
            budget.deadline(),
            Instant::now() + Duration::from_millis(3_500)
        );
        let saved = budget.saved();
        assert_eq!(saved.left_ms(5, u64::MAX), 3_500);
        assert_eq!(saved.gives_up_at_ms(5), None);
        budget.run();
        advance(3_500).await;
        assert_eq!((budget.left_s(), budget.is_spent()), (0, true));

        let running = SavedBudget {
            spent_ms: 1_000,
            running_since_ms: Some(10_000),
        };
        assert_eq!(running.gives_up_at_ms(5), Some(14_000));
        assert_eq!(running.left_ms(5, 12_000), 2_000);
        assert_eq!(running.left_ms(5, 99_000), 0);
        assert_eq!(
            serde_json::to_string(&SavedBudget::default()).unwrap(),
            r#"{"spent_ms":0}"#
        );
    }
}
