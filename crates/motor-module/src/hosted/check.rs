use super::{account::AccountTokens, Error};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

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
                Error::AccountPermanent => "permanent",
                _ => "invalid",
            }
            .into(),
            retry_after_ms: error.retry_after_ms(),
            claims: None,
            broker_status: None,
        }
    }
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
    check_with_probe(tokens, config, async |request| {
        request
            .send()
            .await
            .ok()
            .map(|reply| reply.status().as_u16())
    })
    .await
}

async fn check_with_probe(
    tokens: Option<&Arc<AccountTokens>>,
    config: &crate::Config,
    probe: impl AsyncFn(reqwest::RequestBuilder) -> Option<u16>,
) -> Check {
    let Some(tokens) = tokens else {
        return Check::refusal(Error::AccountNotFound);
    };
    let mut token = match tokens.fresh_bearer().await {
        Ok(token) => token,
        Err(error) => return Check::refusal(error),
    };
    let Some(mut claims) = token_claims(&token) else {
        return Check::refusal(Error::AccountInvalid);
    };
    let url = super::effective_broker_url(config);
    let broker_status = match super::http_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(super::account::BROKER_TIMEOUT)
        .build()
    {
        Ok(client) => {
            let mut status = None;
            for attempt in 0..2 {
                status = probe(
                    client
                        .get(format!("{}/v1/tenant", url.trim_end_matches('/')))
                        .bearer_auth(&token),
                )
                .await;
                if status != Some(401) {
                    break;
                }
                tokens.invalidate(&token).await;
                if attempt == 1 {
                    return Check::refusal(Error::AccountInvalid);
                }
                token = match tokens.bearer().await {
                    Ok(token) => token,
                    Err(error) => return Check::refusal(error),
                };
                claims = match token_claims(&token) {
                    Some(claims) => claims,
                    None => return Check::refusal(Error::AccountInvalid),
                };
            }
            status
        }
        Err(_) => None,
    };
    Check {
        status: "ok".into(),
        retry_after_ms: None,
        claims: Some(claims),
        broker_status,
    }
}

#[cfg(test)]
mod tests;
