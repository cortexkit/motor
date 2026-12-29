use super::{
    account::{AccountIdentity, AccountTokens},
    Error,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Two values of [`Check::status`] that keep every build from starting although the
/// account gave a token.
pub(crate) const CLIENT_TOO_OLD: &str = "client_too_old";
pub(crate) const CLOCK_IS_BEHIND: &str = "clock_behind";

/// The non-secret claims of the account service's worker token, as the runners
/// contract defines them: the token names its account in `account` (there is
/// no `sub`). `device` and `jti` are left out because nothing here needs them.
#[derive(Serialize, Deserialize)]
pub(crate) struct Claims {
    pub aud: String,
    pub account: String,
    pub iat: u64,
    pub exp: u64,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Check {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claims: Option<Claims>,
    /// HTTP status from the tenant read, if the broker replied. A 2xx confirms
    /// the broker accepted the bearer, not that the account can make leases.
    /// A second 401 is reported as an invalid account instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_status: Option<u16>,
}
impl Check {
    fn refusal(error: Error) -> Self {
        Self {
            status: match error {
                Error::AccountAuthRequired => "auth_required",
                Error::AccountNotFound => "not_found",
                Error::AccountTransient(_) => "transient",
                Error::Vault(crate::hosted_salt::Failure::Locked) => "vault_locked",
                Error::AccountPermanent => "permanent",
                Error::ClientTooOld => CLIENT_TOO_OLD,
                _ => "invalid",
            }
            .into(),
            retry_after_ms: error.retry_after_ms(),
            claims: None,
            broker_status: None,
        }
    }
}

pub(crate) struct Sample {
    pub(crate) check: Check,
    pub(crate) identity: AccountIdentity,
    pub(crate) eligible: Option<bool>,
}

impl Sample {
    fn refused(identity: AccountIdentity, error: Error) -> Self {
        Self {
            check: Check::refusal(error),
            identity,
            eligible: None,
        }
    }
}

#[derive(Deserialize)]
struct Tenant {
    tenant_id: String,
    eligible: Option<bool>,
}

struct Probe {
    status: u16,
    /// The broker serves no ck-motor as old as this one.
    too_old: bool,
    tenant: Option<Tenant>,
}

async fn probe_tenant(request: reqwest::RequestBuilder) -> Option<Probe> {
    let response = request.send().await.ok()?;
    let status = response.status().as_u16();
    let (mut tenant, mut too_old) = (None, false);
    if status == 200 {
        tenant = response.json().await.ok();
    } else {
        too_old = matches!(
            super::client_info::refused_as_too_old(response).await,
            Err(Error::ClientTooOld)
        );
    }
    Some(Probe {
        status,
        too_old,
        tenant,
    })
}

fn token_claims(token: &str) -> Option<Claims> {
    token
        .split('.')
        .nth(1)
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload).ok())
        .and_then(|payload| serde_json::from_slice::<Claims>(&payload).ok())
        .filter(|c| {
            c.aud == "cortexkit-runners"
                && !c.account.is_empty()
                && c.iat < c.exp
                && c.exp > super::now_s()
        })
}

// This check deliberately has no access to job storage or the hosted switch.
// Only the vault mints the bearer; neither it nor broker response text is returned.
pub(crate) async fn check(tokens: Option<&Arc<AccountTokens>>, config: &crate::Config) -> Check {
    check_with_probe(tokens, config, true, false, probe_tenant)
        .await
        .check
}

pub(crate) async fn sample(
    tokens: Option<&Arc<AccountTokens>>,
    config: &crate::Config,
    refresh: bool,
) -> Sample {
    check_with_probe(tokens, config, refresh, true, probe_tenant).await
}

async fn check_with_probe(
    tokens: Option<&Arc<AccountTokens>>,
    config: &crate::Config,
    refresh: bool,
    discard_stale: bool,
    probe: impl AsyncFn(reqwest::RequestBuilder) -> Option<Probe>,
) -> Sample {
    let Some(tokens) = tokens else {
        return Sample::refused(AccountIdentity::default(), Error::AccountNotFound);
    };
    let mut changes = tokens.subscribe_identity();
    let observed = changes.borrow().clone();
    if !refresh && observed.account.is_none() {
        let reason = observed.refusal.unwrap_or(Error::AccountInvalid);
        return Sample::refused(observed, reason);
    }
    let (mut identity, bearer) = tokens.fetch_ready(refresh).await;
    let mut token = match bearer {
        Ok(token) => token,
        Err(error) => return Sample::refused(identity, error),
    };
    let Some(mut claims) = token_claims(&token) else {
        return Sample::refused(identity, Error::AccountInvalid);
    };
    let url = super::effective_broker_url(config);
    let mut reply = None;
    if let Ok(client) = super::http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(super::account::BROKER_TIMEOUT)
        .build()
    {
        for attempt in 0..2 {
            let request = client
                .get(format!("{}/v1/tenant", url.trim_end_matches('/')))
                .bearer_auth(&token);
            reply = tokio::select! {
                biased;
                _ = changes.wait_for(|current| current.revision != identity.revision), if discard_stale => {
                    return Sample::refused(identity, Error::AccountInvalid);
                }
                reply = probe(request) => reply,
            };
            if reply.as_ref().map(|reply| reply.status) != Some(401) {
                break;
            }
            tokens.invalidate(&token).await;
            if attempt == 1 {
                return Sample::refused(identity, Error::AccountInvalid);
            }
            let (current, bearer) = tokens.fetch(false).await;
            identity = current;
            token = match bearer {
                Ok(token) => token,
                Err(error) => return Sample::refused(identity, error),
            };
            claims = match token_claims(&token) {
                Some(claims) => claims,
                None => return Sample::refused(identity, Error::AccountInvalid),
            };
        }
    }
    if reply.as_ref().is_some_and(|reply| reply.too_old) {
        return Sample::refused(identity, Error::ClientTooOld);
    }
    // The account service stamps its token with its own time. With a clock that is
    // more than a minute behind, ck-motor refuses every lease the broker grants.
    let clock_behind = claims.iat > super::now_s().saturating_add(60);
    let eligible = reply
        .as_ref()
        .filter(|reply| reply.status == 200)
        .and_then(|reply| reply.tenant.as_ref())
        .filter(|tenant| {
            identity.account.as_deref().is_some_and(|account| {
                claims.account == account && tenant.tenant_id.strip_prefix("acct:") == Some(account)
            })
        })
        .and_then(|tenant| tenant.eligible);
    Sample {
        check: Check {
            status: if clock_behind { CLOCK_IS_BEHIND } else { "ok" }.into(),
            retry_after_ms: None,
            claims: Some(claims),
            broker_status: reply.map(|reply| reply.status),
        },
        identity,
        eligible,
    }
}

#[cfg(test)]
pub(crate) mod tests;
