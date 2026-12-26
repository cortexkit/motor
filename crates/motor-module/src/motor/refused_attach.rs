//! A server that refuses every attach to a job. It says `auth` when it has no
//! record of the job any more. But it says the same while it still has an older
//! connection of the job, has no keys yet to check a token with, or has a wrong
//! clock. So the result is given up only when the refusals go on.

use super::*;

/// The refusals that count come at least a quarter of an hour after each other.
/// Many quick ones, or two with a night of sleep between them, are one outage.
const APART_MS: u64 = 15 * 60 * 1000;
const REFUSALS: u32 = 3;
const HORIZON_MS: u64 = 60 * 60 * 1000;

/// For a caller who waits for the result, and in the job's status.
pub(crate) const RESULT_NOT_FETCHED: &str =
    "result not fetched yet: the job's server doesn't accept connections for now; trying again";

/// Whether this tells a terminal why a job's result doesn't come.
pub(crate) fn is_result_notice(detail: &str) -> bool {
    [
        finished_replay::OUT_OF_REACH_NOTICE,
        finished_replay::REFUSED_NOTICE,
        RESULT_NOT_FETCHED,
    ]
    .contains(&detail)
}

#[derive(Default)]
pub(super) struct Refused {
    first_ms: u64,
    last_ms: u64,
    count: u32,
}

impl Refused {
    fn again(&mut self, now: u64) {
        if self.count == 0 {
            self.first_ms = now;
        } else if now.saturating_sub(self.last_ms) < APART_MS {
            return;
        }
        self.last_ms = now;
        self.count += 1;
    }

    fn is_final(&self) -> bool {
        self.count >= REFUSALS && self.last_ms.saturating_sub(self.first_ms) >= HORIZON_MS
    }
}

impl Motor {
    pub(super) fn attach_refused(&self, id: Uuid, now: u64) {
        let mut refused = self.refused_attaches.lock().unwrap();
        // A job that the store forgot is never asked about again.
        refused.retain(|other, _| *other == id || self.storage.job(*other).is_some());
        refused.entry(id).or_default().again(now);
    }

    pub(super) fn attach_accepted(&self, id: Uuid) {
        self.refused_attaches.lock().unwrap().remove(&id);
    }

    pub(super) fn is_refused(&self, id: Uuid) -> bool {
        self.refused_attaches.lock().unwrap().contains_key(&id)
    }

    /// Whether the server really doesn't have the job any more.
    pub(super) fn is_refused_for_good(&self, id: Uuid) -> bool {
        self.refused_attaches
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(Refused::is_final)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_refusals_over_an_hour_are_final() {
        const MINUTE: u64 = 60_000;
        for (minutes, expected) in [
            (vec![0], false),
            (vec![0, 1, 2, 3], false),
            (vec![0, 15, 30, 59], false),
            (vec![0, 15, 30, 45, 60], true),
            // The computer slept for a night.
            (vec![0, 1, 2, 540, 541, 542], false),
            (vec![0, 1, 2, 540, 541, 555], true),
            (vec![0, 540], false),
        ] {
            let mut refused = Refused::default();
            for minute in &minutes {
                refused.again(minute * MINUTE);
            }
            assert_eq!(refused.is_final(), expected, "{minutes:?}");
        }
    }
}
