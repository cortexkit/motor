use super::*;
use crate::hosted::account::tests::{refusal, token, FakeVault};

fn probe_jwt() -> String {
    let payload = motor_lease::base64url(
        &serde_json::to_vec(&serde_json::json!({
            "aud": "cortexkit-runners", "account": "account", "iat": 1, "exp": u64::MAX,
        }))
        .unwrap(),
    );
    format!("secret-header.{payload}.secret-signature")
}

#[tokio::test]
async fn hosted_check_maps_vault_refusals_exactly_without_private_text() {
    for (class, expected) in [
        ("auth_required", "auth_required"),
        ("not_found", "not_found"),
        ("transient", "transient"),
        ("permanent", "permanent"),
        ("future", "invalid"),
    ] {
        let vault = FakeVault::new(vec![Ok(refusal(class))]);
        let result = check(Some(&vault.client()), &crate::Config::default()).await;
        assert_eq!(result.status, expected);
        assert_eq!(
            result.retry_after_ms,
            (class == "transient").then_some(4321)
        );
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("private-vault-code"));
    }
}

#[tokio::test]
async fn hosted_check_returns_only_nonsecret_claims_with_switch_off() {
    let logs = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(logs.clone());
    tracing::warn!("hosted check log capture active");
    // The worker token's claim set from the runners contract: account, device,
    // iat, exp, aud and jti.
    let payload = motor_lease::base64url(serde_json::to_vec(&serde_json::json!({"aud":"cortexkit-runners", "account":"01JTESTACCT00000000000000N", "device":"not-for-output-device", "jti":"not-for-output-jti", "iat":1,"exp":u64::MAX,"secret":"not-for-output"})).unwrap().as_slice());
    let jwt = format!("secret-header.{payload}.secret-signature");
    let vault = FakeVault::new(vec![Ok(token(&jwt))]);
    let result = check_with_probe(
        Some(&vault.client()),
        &crate::Config::default(),
        async |_| Some(200),
    )
    .await;
    assert_eq!(result.status, "ok");
    let output = serde_json::to_string(&result).unwrap();
    for secret in [
        &jwt,
        "secret-header",
        "secret-signature",
        "not-for-output",
        "not-for-output-device",
        "not-for-output-jti",
        &payload,
    ] {
        assert!(!output.contains(secret));
        assert!(!logs.text().contains(secret));
    }
    assert!(output.contains("01JTESTACCT00000000000000N"));
    assert!(logs.text().contains("hosted check log capture active"));
}

#[tokio::test]
async fn hosted_check_probes_the_default_broker_used_by_jobs() {
    let config = crate::Config::default();
    assert!(config.broker_url.is_none());
    let jwt = probe_jwt();
    let vault = FakeVault::new(vec![Ok(token(&jwt))]);
    let expected = format!("{}/v1/tenant", motor_lease::ISSUER);
    let result = check_with_probe(Some(&vault.client()), &config, async |request| {
        let request = request.build().unwrap();
        assert_eq!(request.url().as_str(), expected);
        assert_eq!(request.method(), reqwest::Method::GET);
        assert_eq!(request.headers()["authorization"], format!("Bearer {jwt}"));
        assert!(request.body().is_none());
        Some(200)
    })
    .await;
    assert_eq!(result.broker_status, Some(200));
}

#[tokio::test]
async fn hosted_check_reads_tenant_status_without_parsing_the_body() {
    let http = crate::hosted::test_http::Http::with_reply_bytes(|path, body| {
        assert_eq!(path, "/v1/tenant");
        assert!(body.is_null());
        (200, b"private-broker-text".to_vec())
    })
    .await;
    let jwt = probe_jwt();
    let vault = FakeVault::new(vec![Ok(token(&jwt))]);
    let config = crate::Config {
        runner_instance: "test".into(),
        broker_url: Some(http.url.clone()),
        broker_token_source: crate::BrokerTokenSource::Fake,
        ..crate::Config::default()
    };
    let result = check(Some(&vault.client()), &config).await;
    assert_eq!(result.status, "ok");
    assert_eq!(result.broker_status, Some(200));
    let output = serde_json::to_string(&result).unwrap();
    assert!(!output.contains("private-broker-text"));
    assert!(!output.contains(&jwt));
    assert_eq!(http.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn hosted_check_reports_broker_unavailability_without_refreshing() {
    for status in [Some(503), None] {
        let vault = FakeVault::new(vec![Ok(token(&probe_jwt()))]);
        let result = check_with_probe(
            Some(&vault.client()),
            &crate::Config::default(),
            async |_| status,
        )
        .await;
        assert_eq!(result.status, "ok");
        assert_eq!(result.broker_status, status);
        assert!(result.claims.is_some());
        assert_eq!(vault.requests.lock().unwrap().len(), 1);
    }
}
