use super::{CallError, Duration, Instant, SubmitError, Write};
use subc_client_rs::{ConsumerError, NotSentCause};

const WAIT: Duration = Duration::from_secs(10 * 60);
const ATTEMPT: Duration = Duration::from_secs(15);

pub(super) struct Wait {
    pub(super) deadline: Instant,
    pub(super) announced: bool,
}

impl Wait {
    pub(super) fn new() -> Self {
        Self {
            deadline: Instant::now() + WAIT,
            announced: false,
        }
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

pub(super) fn unavailable_code(code: &str) -> bool {
    code == "capability_unprovided" || subc_client_rs::is_retryable_route_open_code(code)
}

pub(super) fn transient_call_error(error: &CallError) -> bool {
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
    let message = format!("connect to the subc daemon: {error}");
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
