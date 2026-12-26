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
    // ck-motor asks again after this answer. After "auth" it would give up the
    // result of a job whose time is over.
    refused(&motor_lease::sign_token(&attach, "newer", &broker).unwrap());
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

#[test]
fn the_broker_hears_that_a_host_without_current_keys_takes_no_jobs() {
    let (runtime, broker, ..) = fixture_with_control(Arc::new(Fake::default()));
    runtime.fetch_keys.store(true, Ordering::Relaxed);
    let mut heartbeats = crate::broker::Heartbeats::new(runtime.clone());
    let mut healthy_at = |now_s: u64| {
        heartbeats.step(now_s * 1000).unwrap();
        let host = runtime.host.lock().unwrap();
        let body = &host.snapshot.outbox.last().unwrap().body;
        serde_json::from_slice::<serde_json::Value>(body).unwrap()["healthy"] == true
    };
    assert!(!healthy_at(NOW));
    let keys = vec![JwksKey::from_key("key", &broker.verifying_key())];
    runtime.store_keys(Ok(Jwks { keys }), NOW + 1);
    // It doesn't wait for the next regular heartbeat.
    assert!(healthy_at(NOW + 1));
    assert!(healthy_at(NOW + 1 + HOUR_S));
    assert!(!healthy_at(NOW + 2 + HOUR_S));
}

#[test]
fn a_failed_fetch_is_repeated_soon_and_then_less_often() {
    let (runtime, broker, ..) = fixture_with_control(Arc::new(Fake::default()));
    assert_eq!(runtime.key_fetch_pause_s(), 600);
    for pause_s in [2, 4, 8, 16, 32, 60, 60] {
        runtime.store_keys(Err(anyhow::anyhow!("connection refused")), NOW);
        assert_eq!(runtime.key_fetch_pause_s(), pause_s);
    }
    let keys = vec![JwksKey::from_key("key", &broker.verifying_key())];
    runtime.store_keys(Ok(Jwks { keys }), NOW);
    assert_eq!(runtime.key_fetch_pause_s(), 600);
}

#[test]
fn a_host_that_started_without_keys_gets_them_seconds_later() {
    use std::io::{Read, Write};
    let (mut runtime, broker, requester, run) = fixture_with_control(Arc::new(Fake::default()));
    let service = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = service.local_addr().unwrap();
    Arc::get_mut(&mut runtime).unwrap().jwks_url = format!("http://{address}/jwks.json");
    runtime.fetch_keys.store(true, Ordering::Relaxed);
    let keys = vec![JwksKey::from_key("key", &broker.verifying_key())];
    let keys = serde_json::to_string(&Jwks { keys }).unwrap();
    std::thread::spawn(move || {
        for reply in ["503 Unavailable\r\ncontent-length: 0\r\n\r\n".to_owned(), {
            let length = keys.len();
            format!("200 OK\r\ncontent-length: {length}\r\n\r\n{keys}")
        }] {
            let (mut socket, _) = service.accept().unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).unwrap() > 0);
            write!(socket, "HTTP/1.1 {reply}").unwrap();
        }
    });
    // As at the start of the program: once by itself, then in the background.
    runtime.refresh_keys(0);
    let jwk = RequesterJwk::from_key(&requester.verifying_key());
    let token = motor_lease::sign_token(&run, "key", &broker).unwrap();
    let accepted = || runtime.authenticate(&token, &jwk, run.iat).is_ok();
    assert!(!accepted());
    runtime.keep_keys_fresh();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !accepted() {
        assert!(std::time::Instant::now() < deadline, "no second fetch");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
