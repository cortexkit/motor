//! How long a job may still wait for a server. The clock runs only while the
//! job waits for room. It stands still while an earlier job holds the checkout,
//! while files are sent, and as soon as a server is granted; from then on the
//! server counts, with what is left here as its limit.
//!
//! While the computer sleeps nobody waits, so that time isn't meant to count. The
//! clock of some systems stands still then, that of others goes on. So whoever
//! waits calls [`QueueBudget::tick`] on every round, at most some minutes apart,
//! and a longer gap counts only as [`LONGEST_ROUND`].

use serde::{Deserialize, Serialize};
use tokio::time::{Duration, Instant};

fn whole_ms(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

/// How often the store gets what the job has spent.
const SAVE_EVERY: Duration = Duration::from_secs(3 * 60);

/// Allow time for a request, backoff and connection attempts. A longer gap
/// can include sleep, which we can't measure across a process restart.
const LONGEST_ROUND: Duration = Duration::from_secs(10 * 60);

/// The budget of a job while it is being placed. One of these goes through all
/// bookings of a submission, so none of them starts the wait anew.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QueueBudget {
    limit_ms: u64,
    spent_ms: u64,
    running_since: Option<Instant>,
    /// The wall clock at the last save. A computer that wakes is seen by it at
    /// once.
    saved_at_ms: u64,
    /// Keep a broker's refusal of long polls across rebookings of this run.
    pub(super) short_polls_only: bool,
}

impl QueueBudget {
    /// The clock stands still until [`Self::run`].
    pub(crate) fn new(limit_s: u64, spent_ms: u64) -> Self {
        Self {
            limit_ms: limit_s.saturating_mul(1000),
            spent_ms,
            running_since: None,
            saved_at_ms: 0,
            short_polls_only: false,
        }
    }

    pub(crate) fn run(&mut self) {
        if self.running_since.is_none() {
            self.running_since = Some(Instant::now());
            self.saved_at_ms = crate::storage::now_ms();
        }
    }

    /// Takes a sleep of the computer out of the time spent. Returns what to store
    /// if the last save is some minutes old.
    pub(crate) fn tick(&mut self) -> Option<SavedBudget> {
        let since = self.running_since?;
        if since.elapsed() > LONGEST_ROUND {
            self.spent_ms = self.spent_ms();
            self.running_since = Some(Instant::now());
        } else if since.elapsed() >= SAVE_EVERY {
            // Whole milliseconds, so that the deadline doesn't move.
            let step = whole_ms(since.elapsed());
            self.spent_ms = self.spent_ms.saturating_add(step);
            self.running_since = Some(since + Duration::from_millis(step));
        } else if crate::storage::now_ms().saturating_sub(self.saved_at_ms) < whole_ms(SAVE_EVERY) {
            return None;
        }
        self.saved_at_ms = crate::storage::now_ms();
        Some(self.saved())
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
            self.spent_ms
                .saturating_add(whole_ms(since.elapsed().min(LONGEST_ROUND)))
        })
    }

    /// When the budget runs out if the clock runs from now on.
    pub(crate) fn deadline(&self) -> Instant {
        self.running_since.unwrap_or_else(Instant::now)
            + Duration::from_millis(self.limit_ms.saturating_sub(self.spent_ms))
    }

    /// What `Run` carries as the job's limit on its server, at least one second
    /// there.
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
/// stops, together with what makes it do so, and every few minutes while it runs.
/// A job of an older ck-motor has none, and an older one drops it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedBudget {
    spent_ms: u64,
    /// The wall clock at this save if the queue clock was running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    running_since_ms: Option<u64>,
}

impl SavedBudget {
    pub(crate) fn left_ms(self, limit_s: u64, now_ms: u64) -> u64 {
        // The computer may restart before the first tick after waking. Use
        // the same bound as the live clock, not the whole night since the save.
        let running = self.running_since_ms.map_or(0, |since| {
            now_ms.saturating_sub(since).min(whole_ms(LONGEST_ROUND))
        });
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
    async fn a_night_of_sleep_is_not_waiting_time() {
        const HOUR: u64 = 3600;
        let mut budget = QueueBudget::new(12 * HOUR, 0);
        assert_eq!(budget.tick(), None);
        budget.run();
        // Two hours awake, with a round every 30 seconds.
        let mut saves = 0;
        for _ in 0..240 {
            tokio::time::advance(Duration::from_secs(30)).await;
            saves += u32::from(budget.tick().is_some());
        }
        assert_eq!(saves, 40);
        assert_eq!(budget.left_s(), 10 * HOUR);
        let saved = budget.saved();
        let since = saved.running_since_ms.unwrap();
        assert_eq!(saved.spent_ms, 2 * HOUR * 1000);
        // After a restart only the time since the last save is added.
        assert_eq!(
            saved.left_ms(12 * HOUR, since + 60_000),
            10 * HOUR * 1000 - 60_000
        );

        // A restart before the next tick must give the same answer as a live
        // clock that goes on in a sleeping computer.
        let after_restart = saved.left_ms(12 * HOUR, since + 13 * HOUR * 1000);
        tokio::time::advance(Duration::from_secs(13 * HOUR)).await;
        assert!(budget.tick().is_some());
        assert_eq!(budget.left_s(), 10 * HOUR - 600);
        assert_eq!(after_restart, budget.left_s() * 1000);
        assert_eq!(
            budget.deadline(),
            Instant::now() + Duration::from_secs(10 * HOUR - 600)
        );

        // A clock that stood still. The wall clock shows the night, and the first
        // round afterwards replaces what was stored before it.
        budget.saved_at_ms -= 8 * HOUR * 1000;
        let saved = budget.tick().unwrap();
        assert_eq!(saved.spent_ms, 2 * HOUR * 1000 + 600_000);
        assert_eq!(budget.tick(), None);
    }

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
