//! Cache the short-lived account bearer in this process's memory only, with at
//! least 90 seconds left for broker calls. ck-motor already holds this bearer
//! while making a call; refresh tokens stay in the vault, never in this cache.
use super::Error;
use crate::vault::startup;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{future::Future, io, path::PathBuf, pin::Pin, sync::Arc, time::Duration};
use subc_client_rs::{CallOptions, ConsumerIdentity, ConsumerOptions, SubcConsumer};
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::{
    sync::{watch, Mutex},
    time::Instant,
};

pub(super) const BROKER_TIMEOUT: Duration = Duration::from_secs(15);
// Cover the HTTP deadline with room for dispatch between the vault and broker.
const MIN_TTL_MS: u64 = 90_000;
/// How long an answer about the account counts. It is asked for every five minutes.
pub(crate) const ENABLED_VALIDITY: Duration = Duration::from_secs(660);
pub(crate) const AUDIENCE: &str = "cortexkit-runners";
/// For people. The broker refuses the builds of such an account in the same way as
/// those of one that has used up its budget.
pub(crate) const NOT_ENABLED: &str =
    "this account isn't enabled for Remote Builds; another CortexKit account may be";

type Reply<'a> = Pin<Box<dyn Future<Output = io::Result<Value>> + Send + 'a>>;
pub(crate) trait Target: Send + Sync {
    fn request(&self, request: Value) -> Reply<'_>;
}

/// The account-token transport, separate from SSH credentials and saved routes.
/// Its bearer cache is memory-only and shared by callers in this process.
pub struct AccountTokens {
    target: Arc<dyn Target>,
    cached: Mutex<Option<Token>>,
    /// Written while `cached` is locked.
    transient: std::sync::Mutex<LastTransient>,
    identity: watch::Sender<AccountIdentity>,
    /// Which revision of the identity the broker last said isn't enabled, and when.
    not_enabled: std::sync::Mutex<Option<(u64, Instant)>>,
    /// Until when a `not_found` can mean the vault hasn't recognised ck-motor
    /// yet. Cleared by the first token, which proves that it has.
    starting: std::sync::Mutex<Option<Instant>>,
}

/// The transient failures so far, for the callers that waited for the request
/// that failed. A later caller asks again.
#[derive(Clone, Copy, Default)]
struct LastTransient {
    count: u64,
    /// The latest, with the retry delay that the vault named.
    error: Option<Error>,
}

#[derive(Clone, Default)]
pub(crate) struct AccountIdentity {
    pub(crate) revision: u64,
    pub(crate) account: Option<Arc<str>>,
    // A job can clear the identity before the health sampler runs. Preserve
    // the refusal so that the sampler need not ask for a second token.
    pub(super) refusal: Option<Error>,
}
impl AccountTokens {
    pub fn new(connection: PathBuf, module_id: String) -> Self {
        Self::with_startup(
            Arc::new(Vault {
                connection,
                module_id,
            }),
            Some(Instant::now() + startup::WINDOW),
        )
    }
    #[cfg(test)]
    pub(crate) fn with_target(target: Arc<dyn Target>) -> Self {
        Self::with_startup(target, None)
    }
    pub(crate) fn with_startup(target: Arc<dyn Target>, starting: Option<Instant>) -> Self {
        Self {
            target,
            cached: Mutex::new(None),
            transient: std::sync::Mutex::default(),
            identity: watch::Sender::default(),
            not_enabled: std::sync::Mutex::default(),
            starting: std::sync::Mutex::new(starting),
        }
    }
    /// One answer from the cache or the vault. While the vault may not have
    /// recognised ck-motor yet, its refusal is reported as transient, so a
    /// caller that waits out an unreachable account service waits this out too.
    pub(crate) async fn bearer(&self) -> Result<String, Error> {
        self.fetch(false).await.1
    }

    /// The end of the startup window, while a refusal can still be one the
    /// vault takes back.
    pub(crate) fn starting_until(&self) -> Option<Instant> {
        self.starting
            .lock()
            .unwrap()
            .filter(|until| Instant::now() < *until)
    }

    /// `fetch` for callers without a retry of their own: during the startup
    /// window it asks again until the vault gives a definite answer.
    pub(super) async fn fetch_ready(
        &self,
        refresh: bool,
    ) -> (AccountIdentity, Result<String, Error>) {
        let mut backoff = startup::Backoff::default();
        loop {
            let answer = self.fetch(refresh).await;
            let (Some(error), Some(until)) = (
                answer.1.as_ref().err().filter(|error| error.no_token_yet()),
                self.starting_until(),
            ) else {
                return answer;
            };
            tokio::time::sleep_until(backoff.next(error.retry_after_ms(), until)).await;
        }
    }

    /// What the broker says about the account with this revision of the identity.
    pub(crate) fn note_enabled(&self, revision: u64, enabled: Option<bool>) {
        *self.not_enabled.lock().unwrap() =
            (enabled == Some(false)).then(|| (revision, Instant::now()));
    }

    /// Whether the broker said lately that the account of now has no Remote Builds:
    /// none were ever allowed, or the account is closed or being deleted.
    pub(crate) fn not_enabled(&self) -> bool {
        self.not_enabled
            .lock()
            .unwrap()
            .is_some_and(|(revision, at)| {
                revision == self.identity.borrow().revision && at.elapsed() < ENABLED_VALIDITY
            })
    }

    pub(crate) fn subscribe_identity(&self) -> watch::Receiver<AccountIdentity> {
        self.identity.subscribe()
    }

    pub(crate) fn identity(&self) -> watch::Ref<'_, AccountIdentity> {
        self.identity.borrow()
    }

    // The operator health check refreshes even a cached bearer, so a revoked
    // grant can't look healthy until that bearer expires.
    pub(super) async fn fetch(&self, refresh: bool) -> (AccountIdentity, Result<String, Error>) {
        let failures_before = self.transient.lock().unwrap().count;
        // Hold the lock through refresh so concurrent callers share one fetch.
        let mut cached = self.cached.lock().await;
        if let Some(token) = cached.as_ref().filter(|token| !refresh && token.fresh()) {
            return (self.identity.borrow().clone(), Ok(token.jwt.clone()));
        }
        // They share its transient failure too. Otherwise each of many waiting
        // jobs would ask a vault that isn't ready, one after the other. A health
        // check wants an answer of its own.
        let transient = *self.transient.lock().unwrap();
        if !refresh && transient.count > failures_before {
            let error = transient.error.unwrap_or(Error::AccountTransient(None));
            return (self.identity.borrow().clone(), Err(error));
        }
        *cached = None;
        let token = self
            .target
            .request(json!({
                "method": "credential.account_token",
                "params": {"audience": AUDIENCE, "min_ttl_ms": MIN_TTL_MS}
            }))
            .await
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied => {
                    Error::AccountInvalid
                }
                _ => Error::AccountTransient(None),
            })
            .and_then(decode);
        let bearer = match token {
            Ok(token) => {
                *self.starting.lock().unwrap() = None;
                self.observe_account(Ok(&token.account));
                let bearer = token.jwt.clone();
                *cached = Some(token);
                Ok(bearer)
            }
            // Each request opens its own connection, so asking again reaches the
            // vault as whatever the daemon has recognised ck-motor as by then.
            Err(Error::AccountNotFound) if self.starting_until().is_some() => {
                tracing::info!("the vault has not recognised ck-motor yet");
                Err(Error::AccountTransient(None))
            }
            Err(error) => {
                if matches!(error, Error::AccountNotFound | Error::AccountAuthRequired) {
                    self.observe_account(Err(error));
                }
                Err(error)
            }
        };
        if let Some(error) = bearer.as_ref().err().filter(|error| error.no_token_yet()) {
            let mut transient = self.transient.lock().unwrap();
            transient.count += 1;
            transient.error = Some(*error);
        }
        (self.identity.borrow().clone(), bearer)
    }

    fn observe_account(&self, observation: Result<&str, Error>) {
        let account = observation.ok();
        let refusal = observation.err();
        self.identity.send_if_modified(|identity| {
            if identity.account.as_deref() == account && identity.refusal == refusal {
                return false;
            }
            identity.account = account.map(Arc::from);
            identity.refusal = refusal;
            // A -> B -> A must still invalidate a reply from the first A.
            identity.revision += 1;
            true
        });
    }
    pub(super) async fn invalidate(&self, bearer: &str) {
        let mut cached = self.cached.lock().await;
        // A delayed 401 must not discard a different caller's refreshed bearer.
        if cached.as_ref().is_some_and(|token| token.jwt == bearer) {
            *cached = None;
        }
    }
}

struct Vault {
    connection: PathBuf,
    module_id: String,
}
impl Target for Vault {
    fn request(&self, request: Value) -> Reply<'_> {
        // The SDK binds supervised connections to their module claim and supplies
        // the environment nonce on legacy launches. A manual route identity would
        // conflict with a claim-bound connection, which may have no nonce at all.
        Box::pin(self.request_with_identity(request, None))
    }
}
impl Vault {
    #[cfg(test)]
    async fn request_with_nonce(&self, request: Value, nonce: &str) -> io::Result<Value> {
        self.request_with_identity(
            request,
            Some(ConsumerIdentity {
                module_id: self.module_id.clone(),
                launch_nonce: nonce.to_owned(),
            }),
        )
        .await
    }
    async fn request_with_identity(
        &self,
        request: Value,
        consumer_identity: Option<ConsumerIdentity>,
    ) -> io::Result<Value> {
        let consumer = SubcConsumer::connect(
            &self.connection,
            ConsumerOptions {
                handshake_timeout: Duration::from_secs(2),
                ..ConsumerOptions::default()
            },
        )
        .await
        .map_err(|_| io::Error::other("account route unavailable"))?;
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: crate::vault::MODULE_ID.into(),
                },
                BindIdentity::new(&self.module_id, "motor-account-token"),
                serde_json::to_vec(&request).expect("serializable account request"),
                CallOptions {
                    timeout: Duration::from_secs(10),
                    consumer_identity,
                    ..CallOptions::default()
                },
            )
            .await;
        consumer.close().await;
        // Transport errors can contain remote text: never copy it to a job or log.
        let bytes = reply.map_err(|_| io::Error::other("account request unavailable"))?;
        serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "account reply unreadable"))
    }
}

#[derive(Deserialize)]
struct Token {
    jwt: String,
    expires_at_ms: u64,
    audience: String,
    account: String,
}
impl Token {
    fn fresh(&self) -> bool {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        u128::from(self.expires_at_ms) >= now_ms + u128::from(MIN_TTL_MS)
    }
}
fn decode(reply: Value) -> Result<Token, Error> {
    let result = reply.get("result").ok_or(Error::AccountInvalid)?;
    if let Some(error) = result.get("error") {
        if !error.get("code").is_some_and(Value::is_string) {
            return Err(Error::AccountInvalid);
        }
        // The class says only whether to retry. An unknown caller and one without
        // the permission are both refused with this code, as `permanent`.
        if error["code"] == "not_found" {
            return Err(Error::AccountNotFound);
        }
        if error["code"] == crate::hosted_salt::VAULT_LOCKED {
            return Err(Error::Vault(crate::hosted_salt::Failure::Locked));
        }
        return Err(match error.get("class").and_then(Value::as_str) {
            Some("auth_required") => Error::AccountAuthRequired,
            Some("permanent") => Error::AccountPermanent,
            Some("transient") => Error::AccountTransient(match error.get("retry_after_ms") {
                None | Some(Value::Null) => None,
                Some(delay) => Some(delay.as_u64().ok_or(Error::AccountInvalid)?),
            }),
            _ => Error::AccountInvalid,
        });
    }
    let token: Token = serde_json::from_value(result.clone()).map_err(|_| Error::AccountInvalid)?;
    if token.audience != AUDIENCE
        || token.account.is_empty()
        || token.jwt.is_empty()
        || token
            .jwt
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
        || !token.fresh()
    {
        return Err(Error::AccountInvalid);
    }
    Ok(token)
}

#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
pub(crate) mod wire_tests;
