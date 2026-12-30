use super::{mpsc, AttachArgs, CallError, Duration, Instant, SubmitError, Write, EXIT_UNKNOWN};
use subc_client_rs::{ConsumerError, NotSentCause};

const WAIT: Duration = Duration::from_secs(10 * 60);
const ATTEMPT: Duration = Duration::from_secs(15);

pub(super) struct Wait {
    pub(super) deadline: Instant,
    pub(super) announced: bool,
    /// The person pressed Ctrl-C while ck-motor was about to answer, so the job is
    /// to be cancelled as soon as it does.
    pub(super) cancel: bool,
}

impl Wait {
    pub(super) fn new() -> Self {
        Self {
            deadline: Instant::now() + WAIT,
            announced: false,
            cancel: false,
        }
    }

    /// [`Self::retry`] for `ck motor attach`, which has taken over Ctrl-C. While
    /// the first attempt is under way, ck-motor is probably there. Ctrl-C then
    /// cancels the job once it has answered. If it is away, or at a second Ctrl-C,
    /// the wait ends with `None`: no cancel can be sent, and the person may only
    /// want the terminal back.
    pub(super) async fn reach<T, F, Fut>(
        &mut self,
        mut call: F,
        err: &mut dyn Write,
        interrupts: &mut mpsc::Receiver<()>,
    ) -> Option<Result<T, SubmitError>>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, SubmitError>>,
    {
        {
            let first = tokio::time::timeout(ATTEMPT, call());
            let mut first = std::pin::pin!(first);
            loop {
                tokio::select! {
                    result = &mut first => match result {
                        Ok(Err(SubmitError::CapabilityUnavailable(_))) | Err(_) => break,
                        Ok(result) => return Some(result),
                    },
                    Some(()) = interrupts.recv() => {
                        if self.cancel {
                            return None;
                        }
                        self.cancel = true;
                        let _ = writeln!(
                            err,
                            "ck motor attach: cancelling as soon as ck-motor answers (interrupt again to stop waiting)"
                        );
                    }
                }
            }
        }
        if self.cancel {
            return None;
        }
        or_interrupted(interrupts, self.retry(call, "attach", err)).await
    }

    pub(super) async fn retry<T, F, Fut>(
        &mut self,
        mut call: F,
        name: &str,
        err: &mut dyn Write,
    ) -> Result<T, SubmitError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, SubmitError>>,
    {
        let mut delay = Duration::from_millis(100);
        loop {
            let now = Instant::now();
            if now >= self.deadline {
                return Err(SubmitError::Unknown(
                    "timed out waiting for ck-motor".into(),
                ));
            }
            // Attach only subscribes to an existing job, so a timed-out attempt
            // cannot start a second run. Leave time for another connection attempt.
            match tokio::time::timeout_at(self.deadline.min(now + ATTEMPT), call()).await {
                Ok(Err(SubmitError::CapabilityUnavailable(_))) | Err(_) => {}
                Ok(result) => return result,
            }
            if !self.announced {
                let _ = writeln!(
                    err,
                    "ck motor {name}: waiting for ck-motor (up to 10 min); the job goes on"
                );
                self.announced = true;
            }
            tokio::time::sleep_until(self.deadline.min(Instant::now() + delay)).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        }
    }
}

/// What `wait` gives, or `None` if the person presses Ctrl-C first. `ck motor
/// attach` has taken over the signal, so each of its waits has to listen for it.
pub(super) async fn or_interrupted<T>(
    interrupts: &mut mpsc::Receiver<()>,
    wait: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        Some(()) = interrupts.recv() => None,
        result = wait => Some(result),
    }
}

/// Ends an attach before it reached ck-motor. A cancel couldn't be sent, and
/// the person may only want the terminal back.
pub(super) fn interrupted(args: &AttachArgs, err: &mut dyn Write) -> u8 {
    let _ = writeln!(
        err,
        "ck motor attach: stopped waiting for ck-motor; no cancel was sent, so the job goes on"
    );
    super::reattach_hint(
        Some(args.job_id),
        args.secret_file.as_deref(),
        "attach",
        err,
    );
    EXIT_UNKNOWN
}

pub(super) fn unavailable_code(code: &str) -> bool {
    code == "capability_unprovided" || subc_client_rs::is_retryable_route_open_code(code)
}

pub(super) fn transient_call_error(error: &CallError) -> bool {
    if error
        .code()
        .is_some_and(crate::storage::StoreDamage::is_refusal_code)
    {
        return false;
    }
    matches!(
        error,
        CallError::OutcomeUnknown(_) | CallError::StaleRouteHandle(_)
    ) || error.is_route_dead()
        || error.close_reason().is_some()
        || error.code().is_some_and(unavailable_code)
        || matches!(
            error.not_sent_cause(),
            Some(
                NotSentCause::RouteOpenAbandoned
                    | NotSentCause::BeforeQueue
                    | NotSentCause::WriterCapacity
                    | NotSentCause::WriterRejected
            )
        )
}

pub(super) fn daemon_connect_error(error: ConsumerError) -> SubmitError {
    use std::io::ErrorKind;
    let message = format!("connect to the CortexKit service: {error}");
    if matches!(&error, ConsumerError::Discovery { .. })
        || matches!(&error, ConsumerError::Connect { source, .. }
        if matches!(source.kind(), ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted | ErrorKind::TimedOut | ErrorKind::NotConnected
            | ErrorKind::NotFound | ErrorKind::AddrNotAvailable))
    {
        SubmitError::CapabilityUnavailable(message)
    } else {
        SubmitError::Unknown(message)
    }
}
