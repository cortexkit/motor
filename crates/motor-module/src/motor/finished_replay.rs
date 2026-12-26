//! Fetching the output of a finished job once more, for a caller that asks for
//! it. The server has it for a day. So a lost connection doesn't mean that it is
//! gone, and only the broker or the server may say that.

use super::*;
use crate::hosted::Error;
use tokio::time::Instant;

/// How long a replay that gets nothing new is tried again. `ck motor` waits as
/// long for ck-motor itself.
const PATIENCE: Duration = Duration::from_secs(10 * 60);

/// How a replay goes on after a failure.
pub(super) enum Next {
    /// Over a new connection, from the last record that arrived.
    Retry,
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
}

impl FinishedReplay {
    pub(super) fn new(cursor: u64) -> Self {
        Self {
            cursor,
            since: Instant::now(),
            failures: 0,
            attached: false,
            refusals: 0,
        }
    }

    /// This replay had a connection before, or its owner fetches the output again.
    pub(super) fn attached(&mut self) {
        self.attached = true;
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
        self.attached();
        self.failed(cursor, cause, wanted, job)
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
            | Error::InternalFailure => self.failed(cursor, error.code(), wanted, job),
            // Asking again gives the same answer, for example without an account.
            error => Next::GiveUp(give_up(job, &error.detail())),
        }
    }
}

fn give_up(job: Option<&TerminalRecord>, cause: &str) -> io::Error {
    let ended = match job.map(|terminal| &terminal.outcome) {
        Some(Outcome::Exit { code }) => format!("the job ended with exit code {code}"),
        Some(Outcome::WindowsExit { code }) => format!("the job ended with exit code {code}"),
        Some(Outcome::Signal { signal }) => format!("the job was ended by signal {signal}"),
        Some(Outcome::Cancelled) => "the job was cancelled".into(),
        _ => "the job has ended".into(),
    };
    io::Error::other(format!(
        "{ended}, but its output can't be fetched now: {cause}. \
         The output may still be there; attach again later"
    ))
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
            Next::Expired => Some(self.hosted_history_expired(id, tx).await.map(|_| false)),
            Next::GiveUp(error) => Some(Err(error)),
        }
    }
}
