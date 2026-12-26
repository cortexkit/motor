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
    TellAndRetry,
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
    /// Whether the server may still hold an older connection of this replay.
    attached: bool,
    refusals: u32,
    /// Whether the caller was told that the server can't be reached.
    told: bool,
}

impl FinishedReplay {
    pub(super) fn new(cursor: u64) -> Self {
        Self {
            cursor,
            since: Instant::now(),
            failures: 0,
            attached: false,
            refusals: 0,
            told: false,
        }
    }

    /// The owner fetches the output again, possibly for a new caller.
    pub(super) fn rewound(&mut self) {
        self.attached = true;
        self.told = false;
    }

    fn tell(&mut self, next: Next) -> Next {
        if matches!(next, Next::Retry) && !self.told {
            self.told = true;
            return Next::TellAndRetry;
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
        self.attached = true;
        let next = self.failed(cursor, cause, wanted, job);
        // The first new connection often works at once.
        if self.failures > 1 {
            self.tell(next)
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
        Next::GiveUp(give_up(
            job,
            &format!("the server can't be reached ({cause})"),
        ))
    }

    /// The connection wasn't opened because of `error`.
    pub(super) fn not_opened(
        &mut self,
        cursor: u64,
        error: Error,
        wanted: bool,
        job: Option<&TerminalRecord>,
    ) -> Next {
        // A server that hasn't noticed the lost connection yet can refuse a new one.
        if error == Error::AttachAuth && self.attached && self.refusals < 2 {
            self.refusals += 1;
            return self.failed(cursor, error.code(), wanted, job);
        }
        match error {
            // The broker or the server no longer has the job, or doesn't let
            // anyone attach to it any more.
            Error::Finished
            | Error::Released
            | Error::NotGranted
            | Error::ReattachUnknown
            | Error::AttachAuth
            | Error::SandboxLost
            | Error::BrokerRefused => Next::Expired,
            Error::BrokerTransport
            | Error::Broker
            | Error::Connect
            | Error::AccountTransient(_)
            | Error::Provisioning(_)
            | Error::HostFull
            | Error::Capacity
            | Error::NoCapacity(_)
            | Error::StorageFull
            | Error::InternalFailure => {
                let next = self.failed(cursor, error.code(), wanted, job);
                self.tell(next)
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

    /// Carries out `next`. `None` means that the replay is tried again.
    pub(super) async fn end_replay(
        &self,
        id: Uuid,
        next: Next,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> Option<io::Result<bool>> {
        match next {
            Next::Retry => None,
            Next::TellAndRetry => {
                // Agents get progress only if they ask for it, and this caller's
                // attach can't say. A direct job belongs to somebody's terminal.
                let direct = self
                    .storage
                    .job(id)
                    .is_some_and(|job| job.direct_secret_hash.is_some());
                if !direct {
                    return None;
                }
                let notice =
                    Progress::new(ProgressPhase::Connect, 0, Some(OUT_OF_REACH_NOTICE.into()))
                        .expect("the notice is valid progress")
                        .with_job_id(id);
                emit(tx, StreamRecord::Progress(notice))
                    .await
                    .err()
                    .map(Err)
            }
            Next::Expired => Some(self.hosted_history_expired(id, tx).await.map(|_| false)),
            Next::GiveUp(error) => Some(Err(error)),
        }
    }
}
