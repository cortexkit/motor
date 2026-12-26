//! Fetching the output of a finished job once more, for a caller that asks for
//! it. The server has it for a day. So a lost connection doesn't mean that it is
//! gone, and only the broker or the server may say that.

use super::*;
use crate::hosted::Error;
use tokio::time::Instant;

/// How long a replay that gets nothing new is tried again. `ck motor` waits as
/// long for ck-motor itself.
const PATIENCE: Duration = Duration::from_secs(10 * 60);

/// For the terminal of a caller who waits that long.
pub(crate) const OUT_OF_REACH_NOTICE: &str =
    "the job has ended, but its server can't be reached; trying for up to 10 min to get its output";

/// The same, when the server answers but turns ck-motor away.
pub(crate) const REFUSED_NOTICE: &str =
    "the job has ended, but its server doesn't accept connections for now; trying for up to 10 min to get its output";

/// The job has ended, and its output can't be fetched for now. The text says so.
#[derive(Clone, Debug)]
pub(crate) struct OutputUnavailable(pub(crate) String);

impl std::fmt::Display for OutputUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutputUnavailable {}

impl OutputUnavailable {
    pub(crate) fn of(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }
}

/// How a replay goes on after a failure.
pub(super) enum Next {
    /// Over a new connection, from the last record that arrived.
    Retry,
    /// The same, and the caller has to be told why nothing arrives.
    TellAndRetry(&'static str),
    /// The output is gone.
    Expired,
    /// Not now. The error tells the caller why.
    GiveUp(io::Error),
}

pub(super) struct FinishedReplay {
    cursor: u64,
    /// When the first attempt after the last new record began.
    since: Instant,
    failures: u32,
    /// Whether the caller was told why nothing arrives.
    told: bool,
}

impl FinishedReplay {
    pub(super) fn new(cursor: u64) -> Self {
        Self {
            cursor,
            since: Instant::now(),
            failures: 0,
            told: false,
        }
    }

    /// The owner fetches the output again, possibly for a new caller.
    pub(super) fn rewound(&mut self) {
        self.told = false;
    }

    fn tell(&mut self, next: Next, notice: &'static str) -> Next {
        if matches!(next, Next::Retry) && !self.told {
            self.told = true;
            return Next::TellAndRetry(notice);
        }
        next
    }

    /// The replay reached `cursor` and then lost its connection for `cause`.
    /// `wanted` says whether a caller still waits for it.
    pub(super) fn interrupted(
        &mut self,
        cursor: u64,
        cause: &str,
        wanted: bool,
        job: Option<&TerminalRecord>,
    ) -> Next {
        let cause = format!("the server can't be reached ({cause})");
        let next = self.failed(cursor, &cause, wanted, job);
        // The first new connection often works at once.
        if self.failures > 1 {
            self.tell(next, OUT_OF_REACH_NOTICE)
        } else {
            next
        }
    }

    fn failed(
        &mut self,
        cursor: u64,
        cause: &str,
        wanted: bool,
        job: Option<&TerminalRecord>,
    ) -> Next {
        if cursor != self.cursor {
            self.cursor = cursor;
            self.since = Instant::now();
            self.failures = 0;
        }
        self.failures += 1;
        // The caller subscribes a moment after the first attempt begins.
        let unwanted = !wanted && self.failures > 1;
        if !unwanted && self.since.elapsed() < PATIENCE {
            return Next::Retry;
        }
        Next::GiveUp(give_up(job, cause))
    }

    /// The connection wasn't opened because of `error`. `gone` says whether the
    /// server has refused ck-motor for so long that it can't have the job.
    pub(super) fn not_opened(
        &mut self,
        cursor: u64,
        error: Error,
        gone: bool,
        wanted: bool,
        job: Option<&TerminalRecord>,
    ) -> Next {
        match error {
            // The broker or the server no longer has the job, or doesn't let
            // anyone attach to it any more.
            Error::Finished
            | Error::Released
            | Error::NotGranted
            | Error::ReattachUnknown
            | Error::SandboxLost
            | Error::BrokerRefused => Next::Expired,
            Error::AttachAuth if gone => Next::Expired,
            Error::AttachAuth
            | Error::HostFull
            | Error::Capacity
            | Error::StorageFull
            | Error::InternalFailure => {
                let cause = format!(
                    "the server doesn't accept connections for now ({})",
                    error.code()
                );
                let next = self.failed(cursor, &cause, wanted, job);
                // A server that hasn't noticed a lost connection yet refuses the
                // next one for some seconds.
                if self.failures > 2 {
                    self.tell(next, REFUSED_NOTICE)
                } else {
                    next
                }
            }
            Error::BrokerTransport
            | Error::Broker
            | Error::Connect
            | Error::AccountTransient(_)
            | Error::Provisioning(_)
            | Error::NoCapacity(_) => {
                let cause = format!("the server can't be reached ({})", error.code());
                let next = self.failed(cursor, &cause, wanted, job);
                self.tell(next, OUT_OF_REACH_NOTICE)
            }
            // Asking again gives the same answer, for example without an account.
            error => Next::GiveUp(give_up(job, &error.detail())),
        }
    }
}

/// How the job ended, if that is known.
fn known_ending(job: Option<&TerminalRecord>) -> Option<String> {
    Some(match &job?.outcome {
        Outcome::Exit { code } => format!("the job ended with exit code {code}"),
        Outcome::WindowsExit { code } => format!("the job ended with exit code {code}"),
        Outcome::Signal { signal } => format!("the job was ended by signal {signal}"),
        Outcome::Cancelled => "the job was cancelled".into(),
        _ => return None,
    })
}

/// For a caller whose job has ended, but whose output nobody keeps any more.
pub(super) fn output_gone(job: Option<&TerminalRecord>) -> Option<String> {
    let ended = known_ending(job)?;
    Some(format!("{ended}, but its output isn't kept any more"))
}

fn give_up(job: Option<&TerminalRecord>, cause: &str) -> io::Error {
    let ended = known_ending(job).unwrap_or_else(|| "the job has ended".into());
    io::Error::other(OutputUnavailable(format!(
        "{ended}, but its output can't be fetched now: {cause}. \
         The output may still be there; attach again later"
    )))
}

impl Motor {
    pub(super) fn replay_interrupted(
        &self,
        id: Uuid,
        replay: &mut FinishedReplay,
        cursor: u64,
        cause: &str,
        owner: Option<&hosted_result::Owner>,
    ) -> Next {
        let wanted = owner.is_none_or(|owner| owner.has_subscribers());
        let ended = self.hosted_state(id).and_then(|state| state.terminal);
        replay.interrupted(cursor, cause, wanted, ended.as_ref())
    }

    /// Sends `notice` if the job belongs to somebody's terminal, as every direct
    /// job does. An agent gets progress only if it asked for it, and an attach
    /// doesn't record whether it did.
    pub(super) async fn tell_terminal(
        &self,
        id: Uuid,
        notice: &str,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        let direct = self
            .storage
            .job(id)
            .is_some_and(|job| job.direct_secret_hash.is_some());
        if !direct {
            return Ok(());
        }
        let notice = Progress::new(ProgressPhase::Connect, 0, Some(notice.into()))
            .expect("the notice is valid progress")
            .with_job_id(id);
        emit(tx, StreamRecord::Progress(notice)).await
    }

    /// Carries out `next`. `None` means that the replay is tried again.
    pub(super) async fn end_replay(
        &self,
        id: Uuid,
        next: Next,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> Option<io::Result<bool>> {
        match next {
            Next::Retry => None,
            Next::TellAndRetry(notice) => self.tell_terminal(id, notice, tx).await.err().map(Err),
            Next::Expired => Some(self.hosted_history_expired(id, tx).await.map(|_| false)),
            Next::GiveUp(error) => Some(Err(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_server_that_turns_the_replay_away_is_asked_for_ten_minutes() {
        for error in [Error::AttachAuth, Error::HostFull, Error::Capacity] {
            let mut replay = FinishedReplay::new(1);
            let mut told = 0;
            let mut ask = |gone| replay.not_opened(1, error, gone, true, None);
            for _ in 0..19 {
                match ask(false) {
                    Next::Retry => {}
                    Next::TellAndRetry(notice) => {
                        assert_eq!(notice, REFUSED_NOTICE);
                        told += 1;
                    }
                    _ => panic!("{error:?} ended the replay"),
                }
                tokio::time::advance(Duration::from_secs(30)).await;
            }
            assert_eq!(told, 1);
            tokio::time::advance(Duration::from_secs(30)).await;
            let Next::GiveUp(end) = ask(false) else {
                panic!("{error:?} never ended");
            };
            assert!(OutputUnavailable::of(&end).is_some());
            assert!(end.to_string().contains("doesn't accept connections"));
            // Only `auth` can mean that the server doesn't have the job.
            assert_eq!(
                matches!(ask(true), Next::Expired),
                error == Error::AttachAuth
            );
        }
    }
}
