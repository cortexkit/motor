//! Which ck-motor asks the broker, and whether the two still understand each other.
use super::*;
use motor_lease::ClientInfo;

/// Whether requests say which ck-motor sends them. Off until the broker accepts the
/// member: today's broker refuses a request with a member it doesn't know. A
/// ck-motor from before this member can't read a saved request that has it, so one
/// release has to be able to read it before the next one writes it.
const SENT: bool = false;

/// What this ck-motor adds to a new request.
pub(super) fn sent() -> Option<ClientInfo> {
    named(SENT)
}

pub(super) fn named(sent: bool) -> Option<ClientInfo> {
    let version = version(option_env!("CK_BUILD_GIT_SHA"));
    ClientInfo::new(version, Vec::new()).filter(|_| sent)
}

fn version(commit: Option<&str>) -> String {
    let version = env!("CARGO_PKG_VERSION");
    match commit.and_then(|commit| commit.get(..8)) {
        Some(commit) => format!("{version}+{commit}"),
        None => version.into(),
    }
}

/// Reads an answer that arrived whole. JSON of another form comes from a broker that
/// is newer than this ck-motor. What isn't JSON at all comes from something in
/// between, or from a broker with a fault.
pub(super) async fn understood<T: serde::de::DeserializeOwned>(
    path: &str,
    reply: reqwest::Response,
) -> Result<T, Error> {
    let value: serde_json::Value = reply.json().await.map_err(broker_reply_error)?;
    // The error's text can quote the answer, which can hold a token.
    serde_json::from_value(value).map_err(|_| {
        tracing::warn!(path, "this ck-motor doesn't understand the broker's answer");
        Error::ClientTooOld
    })
}

/// The broker says that it serves no ck-motor as old as this one.
pub(super) async fn refused_as_too_old(
    reply: reqwest::Response,
) -> Result<reqwest::Response, Error> {
    if reply.status() != reqwest::StatusCode::UPGRADE_REQUIRED {
        return Ok(reply);
    }
    let body: serde_json::Value = reply.json().await.map_err(broker_reply_error)?;
    if body["error"] == "client_too_old" {
        return Err(Error::ClientTooOld);
    }
    Err(Error::Broker)
}

#[cfg(test)]
mod tests {
    use super::super::test_http::Http;
    use super::*;
    use serde_json::json;

    fn new_request() -> LeaseRequest {
        let key = requester().unwrap();
        lease_body(
            Uuid::nil(),
            &RunRequest::new(
                "/home/test/repo",
                "/home/test/repo",
                "/home/test/repo",
                "true",
            )
            .with_timeout(100),
            ("hash".into(), "hash".into()),
            None,
            None,
            RequesterJwk::from_key(&key.verifying_key()),
            Some(true),
        )
        .unwrap()
    }

    #[test]
    fn requests_name_this_ck_motor_only_once_the_broker_accepts_it() {
        assert!(sent().is_none());
        let key = requester().unwrap();
        for (body, named_body) in [
            (serde_json::to_value(new_request()).unwrap(), {
                let mut body = new_request();
                body.client = named(true);
                serde_json::to_value(body).unwrap()
            }),
            (serde_json::to_value(reattach_body(&key)).unwrap(), {
                let mut body = reattach_body(&key);
                body.client = named(true);
                serde_json::to_value(body).unwrap()
            }),
        ] {
            assert!(body.get("client").is_none(), "{body}");
            assert_eq!(named_body["client"]["can"], json!([]));
            let version = named_body["client"]["version"].as_str().unwrap();
            assert!(version.starts_with(env!("CARGO_PKG_VERSION")), "{version}");
        }
        assert_eq!(
            version(Some("0123456789abcdef")),
            concat!(env!("CARGO_PKG_VERSION"), "+01234567")
        );
    }

    #[test]
    fn a_saved_request_without_a_name_is_repeated_without_one() {
        let saved = serde_json::to_vec(&new_request()).unwrap();
        let read: LeaseRequest = serde_json::from_slice(&saved).unwrap();
        assert_eq!(read.client, None);
        assert_eq!(serde_json::to_vec(&read).unwrap(), saved);
    }

    async fn ask(
        path: &str,
        status: u16,
        body: serde_json::Value,
    ) -> (Result<Lease, Error>, usize) {
        let http = Http::new(move |_, _| (status, body.clone())).await;
        let mut route = HostedJobState::new(&Config::default());
        route.broker_url = http.url.clone();
        route.token_source = BrokerTokenSource::Fake;
        let result = Client::new(route)
            .post_authorized(path, &json!({}), "token".into())
            .await;
        let asked = http.requests.lock().unwrap().len();
        (result, asked)
    }

    #[tokio::test]
    async fn an_answer_that_is_not_understood_says_to_upgrade_and_not_to_sign_in() {
        let too_old = json!({"error": "client_too_old"});
        for (path, status, body) in [
            ("/v1/leases", 201, json!({"lease": "of a new form"})),
            ("/v1/leases", 202, json!({"wait": 5})),
            ("/v1/leases", 426, too_old.clone()),
            ("/v1/leases/x/reattach", 426, too_old.clone()),
            ("/v1/leases/x/release", 426, too_old.clone()),
            ("/v1/leases/x/finish", 426, too_old),
        ] {
            let (result, asked) = ask(path, status, body).await;
            assert_eq!(result.err(), Some(Error::ClientTooOld), "{path} {status}");
            assert_eq!(asked, 1, "{path} {status}");
        }
        // Something else that wants another protocol doesn't know ck-motor's age.
        let (result, _) = ask("/v1/leases", 426, json!({"error": "upgrade"})).await;
        assert_eq!(result.err(), Some(Error::Broker));
        let error = Error::ClientTooOld;
        assert_eq!(
            error.detail(),
            "hosted_client_too_old: this ck-motor is too old for the build servers; run `ck upgrade`"
        );
        assert_eq!(error.reason(), RefusalReason::RequestRejected);
        assert!(!error.replaceable() && !outage::is_outage(error));
    }
}
