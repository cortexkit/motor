//! A job in line while nobody answers: the broker, or the account service whose
//! token the broker wants. Such a job keeps its place. It asks again, less and less
//! often, until its queue-wait limit ends.

use super::*;

/// How a wait for a service that doesn't answer begins. The time since when follows.
pub(crate) const UNREACHABLE_LABEL: &str = "CortexKit (can't be reached";
const FIRST_PAUSE: Duration = Duration::from_secs(1);
/// How a wait for the vault's password begins.
pub(crate) const VAULT_LOCKED_LABEL: &str = "the vault, which is locked";
/// How a wait for a server that this network doesn't reach begins.
pub(crate) const SERVER_UNREACHABLE_LABEL: &str = "the build server, which can't be reached";
/// For how long a server may be away before anybody is told. Most only restart.
const SERVER_PATIENCE: Duration = Duration::from_secs(10);
/// The longest pause between two requests.
const MAX_PAUSE: Duration = Duration::from_secs(30);

/// Since when nobody answers, and the pauses so far.
#[derive(Clone, Copy)]
pub(super) struct Outage {
    since_ms: u64,
    next_pause: Duration,
}

/// Whether `error` says that nobody answered. The broker's own refusals don't.
pub(super) fn is_outage(error: Error) -> bool {
    error == Error::BrokerTransport || error.no_token_yet()
}

fn server_wait_text(endpoint: &str, since: &str, platform: &str) -> String {
    // Keep the hint short enough for an agent's progress record.
    let detail = if super::proxy::macos_local_network(endpoint, platform) {
        "macOS may block CortexKit from the local network (System Settings, Privacy & Security, Local Network)".into()
    } else {
        format!("a firewall may block {endpoint}")
    };
    format!("{SERVER_UNREACHABLE_LABEL} since {since}; {detail}")
}

impl Client {
    /// The broker gave a real answer. Says whether that ended an outage.
    pub(super) fn answered(&self) -> bool {
        self.in_line
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.outage.lock().unwrap().take().is_some()
    }

    /// Whether this job may have a place in line, which an outage must not cost it.
    pub(super) fn is_in_line(&self) -> bool {
        self.in_line.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Tells the job's caller that nobody answers because of `error`, and gives the
    /// pause before the next request.
    pub(super) fn unanswered(&self, error: Error) -> Duration {
        let now_ms = crate::storage::now_ms();
        let mut current = self.outage.lock().unwrap();
        let outage = current.get_or_insert(Outage {
            since_ms: now_ms,
            next_pause: FIRST_PAUSE,
        });
        let pause = outage.next_pause;
        outage.next_pause = (pause * 2).min(MAX_PAUSE);
        let since = wait_hint::utc_since(outage.since_ms, now_ms);
        drop(current);
        let wait = match error {
            Error::Vault(_) => LeaseWait {
                cause: WaitCause::VaultLocked,
                text: format!("{VAULT_LOCKED_LABEL}; run `ck auth unlock` (since {since})"),
            },
            _ => LeaseWait {
                cause: WaitCause::Unreachable,
                text: format!("{UNREACHABLE_LABEL} since {since})"),
            },
        };
        self.progress
            .hosted_rebook_wait(Some(wait), WaitHint::default());
        pause
    }

    /// Tells the job's caller that its server hasn't answered since `since`, once that
    /// takes long. Says whether it did.
    pub(super) fn server_unanswered(&self, endpoint: &str, since: tokio::time::Instant) -> bool {
        let away = since.elapsed();
        if away < SERVER_PATIENCE {
            return false;
        }
        let now_ms = crate::storage::now_ms();
        let since = wait_hint::utc_since(now_ms.saturating_sub(away.as_millis() as u64), now_ms);
        let wait = LeaseWait {
            cause: WaitCause::ServerUnreachable,
            text: server_wait_text(endpoint, &since, std::env::consts::OS),
        };
        self.progress
            .hosted_rebook_wait(Some(wait), WaitHint::default());
        true
    }

    /// Adds since when nobody answers to the detail of a job that ends of it.
    pub(super) fn append_outage(&self, error: Error, detail: &mut String) {
        if let Some(outage) = self.outage.lock().unwrap().filter(|_| is_outage(error)) {
            let since = wait_hint::utc_since(outage.since_ms, crate::storage::now_ms());
            let who = match error {
                // Its own text says enough.
                Error::Vault(_) => return,
                Error::AccountTransient(_) => "the account service ",
                _ => "",
            };
            detail.push_str(&format!("; {who}can't be reached since {since}"));
        }
    }

    /// [`Self::rebook_never_started`] for a job that ck-motor takes up again. A
    /// computer that just started often has no network yet, so the old booking is
    /// released again and again until somebody answers. The caller sets the limit.
    /// `budget` is the running clock of the job's queue-wait limit, if any of it
    /// is left. It is saved when the outage begins, and then every few minutes.
    pub(crate) async fn rebook_when_answered(
        &self,
        id: Uuid,
        storage: &Storage,
        mut budget: Option<&mut QueueBudget>,
    ) -> Result<(), Error> {
        let mut first = true;
        loop {
            let error = match self
                .while_placing(self.rebook_never_started(id, storage))
                .await?
            {
                Err(error) if is_outage(error) => error,
                result => return result,
            };
            self.wait_answers.lock().unwrap().observe(error);
            if let Some(budget) = &mut budget {
                let due = budget.tick();
                if let Some(saved) = due.or_else(|| first.then(|| budget.saved())) {
                    save_budget(storage, id, saved)?;
                }
                first = false;
            }
            let pause = self.unanswered(error);
            tracing::info!(job_id = %id, code = error.code(), pause_s = pause.as_secs(),
                "the previous hosted booking can't be released yet");
            self.while_placing(tokio::time::sleep(pause)).await?;
        }
    }

    /// A bearer for a job in line. While the account service gives none, the clock
    /// of the job's queue-wait limit runs, also if it stood still for a busy
    /// checkout.
    pub(super) async fn bearer_in_line(
        &self,
        limit: &mut LeaseDeadline<'_>,
        pending: Error,
    ) -> Result<String, Error> {
        loop {
            limit.tick()?;
            // While the clock stands still, no limit ends the wait for one answer.
            let deadline = limit
                .at()
                .filter(|_| limit.clock_runs())
                .unwrap_or_else(|| tokio::time::Instant::now() + BROKER_TRANSPORT_BUDGET);
            let fetch = tokio::time::timeout_at(deadline, self.bearer_answer(false));
            let error = match self.while_placing(fetch).await? {
                Ok(Err(error)) if error.no_token_yet() => error,
                Ok(result) => return result,
                Err(_) if limit.clock_runs() => return Err(self.wait_expired(pending)),
                Err(_) => Error::AccountTransient(None),
            };
            limit.set_clock(true, true)?;
            let deadline = limit.at().unwrap_or(deadline);
            let pause = self.unanswered(error);
            let pause = error.retry_after_ms().map_or(pause, |ms| {
                Duration::from_millis(ms).clamp(FIRST_PAUSE, MAX_PAUSE)
            });
            #[cfg(test)]
            tracing::info!("hosted account retry wait");
            let retry_at = (tokio::time::Instant::now() + pause).min(deadline);
            self.while_placing(tokio::time::sleep_until(retry_at))
                .await?;
            limit.tick()?;
            if tokio::time::Instant::now() >= limit.at().unwrap_or(deadline) {
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_wait_names_local_network_permission_only_for_macos_local_addresses() {
        let since = "12:34:56 UTC";
        let prefix = format!("the build server, which can't be reached since {since}");
        assert_eq!(
            server_wait_text("builder.local:8443", since, "macos"),
            format!(
                "{prefix}; macOS may block CortexKit from the local network \
                     (System Settings, Privacy & Security, Local Network)"
            )
        );
        for (endpoint, platform) in [
            ("10.0.0.1:8443", "windows"),
            ("builder.example:8443", "macos"),
        ] {
            assert_eq!(
                server_wait_text(endpoint, since, platform),
                format!("{prefix}; a firewall may block {endpoint}")
            );
        }
    }
}
