//! How old the broker's signing keys may be on a host.
use super::transport::{fixture_with_control, hello, Fake};
use super::*;
use motor_lease::{Jwks, JwksKey, Purpose, RequesterJwk};
use serde_json::json;
use std::sync::atomic::Ordering;

const HOUR_S: u64 = 60 * 60;

#[test]
fn new_jobs_need_keys_from_the_last_hour_and_attach_does_not() {
    let (runtime, broker, requester, run) = fixture_with_control(Arc::new(Fake::default()));
    runtime.fetch_keys.store(true, Ordering::Relaxed);
    let jwk = RequesterJwk::from_key(&requester.verifying_key());
    let mut attach = run.clone();
    attach.purpose = Purpose::Attach;
    let sign = |c| motor_lease::sign_token(c, "key", &broker).unwrap();
    let (run_token, attach_token) = (sign(&run), sign(&attach));
    let keys = || Jwks {
        keys: vec![JwksKey::from_key("key", &broker.verifying_key())],
    };
    let refused = |token: &str| {
        let refusal = runtime.authenticate(token, &jwk, run.iat).unwrap_err();
        assert_eq!(refusal.check, "signing_keys_stale");
        assert!(matches!(
            refusal.error,
            crate::state::Error::Refused(crate::state::Refusal::Capacity)
        ));
    };
    // Nothing was fetched since the start.
    refused(&run_token);

    runtime.store_keys(Ok(keys()), run.iat - HOUR_S);
    assert_eq!(
        runtime.authenticate(&run_token, &jwk, run.iat).unwrap(),
        run
    );
    runtime.store_keys(Ok(keys()), run.iat - HOUR_S - 1);
    refused(&run_token);
    let attached = runtime.authenticate(&attach_token, &jwk, run.iat).unwrap();
    assert_eq!(attached, attach);
    // A reply without a usable key doesn't make the old ones any fresher.
    runtime.store_keys(Ok(Jwks { keys: vec![] }), run.iat);
    refused(&run_token);
    // A token of a key that this server doesn't know yet isn't the user's fault.
    let newer = motor_lease::sign_token(&run, "newer", &broker).unwrap();
    refused(&newer);
    // Nor does a clock that was set back hide the age.
    runtime.store_keys(Ok(keys()), run.iat + HOUR_S + 1);
    refused(&run_token);

    runtime.store_keys(Ok(keys()), run.iat);
    assert_eq!(
        runtime.authenticate(&run_token, &jwk, run.iat).unwrap(),
        run
    );
    let unknown = runtime.authenticate(&newer, &jwk, run.iat).unwrap_err();
    assert!(matches!(
        unknown.error,
        crate::state::Error::Refused(crate::state::Refusal::Auth)
    ));
}

#[tokio::test]
async fn a_client_is_told_to_ask_another_server_when_the_keys_are_old() {
    let (mut runtime, broker, requester, run) = fixture_with_control(Arc::new(Fake::default()));
    // Nobody listens there, so catching up fails too.
    Arc::get_mut(&mut runtime).unwrap().jwks_url = "http://127.0.0.1:1".into();
    runtime.fetch_keys.store(true, Ordering::Relaxed);
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(crate::server::serve(runtime.clone(), server));
    assert_eq!(
        hello(&mut client, &broker, &requester, &run).await,
        json!({"type":"lease_refused","reason":"capacity"})
    );
    task.await.unwrap().unwrap();
    assert!(runtime.host.lock().unwrap().snapshot.leases.is_empty());
}

#[test]
fn an_outage_of_the_key_service_is_logged_once_and_so_is_its_end() {
    let (runtime, broker, ..) = fixture_with_control(Arc::new(Fake::default()));
    let logs = crate::test_logs::capture(|| {
        runtime.store_keys(Err(anyhow::anyhow!("connection refused")), 100);
        runtime.store_keys(Ok(Jwks { keys: vec![] }), 700);
        for at in [1300, 1900] {
            let keys = vec![JwksKey::from_key("key", &broker.verifying_key())];
            runtime.store_keys(Ok(Jwks { keys }), at);
        }
        runtime.store_keys(Ok(Jwks { keys: vec![] }), 2500);
    });
    let lines: Vec<_> = logs
        .iter()
        .filter(|line| line.contains("signing_keys_fetch"))
        .collect();
    assert_eq!(lines.len(), 3, "{logs:?}");
    assert!(lines[0].contains("signing_keys_fetch_failed"));
    assert!(lines[0].contains("connection refused"));
    assert!(lines[1].contains("signing_keys_fetched_again"));
    assert!(lines[2].contains("the reply holds no usable key"));
}
