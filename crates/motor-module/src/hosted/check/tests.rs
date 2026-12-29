use super::*;
use crate::hosted::account::tests::{refusal, token, FakeVault};

pub(crate) fn probe_jwt(account: &str) -> String {
    let payload = motor_lease::base64url(
        &serde_json::to_vec(&serde_json::json!({
            "aud": "cortexkit-runners", "account": account, "iat": 1, "exp": u64::MAX,
        }))
        .unwrap(),
    );
    format!("secret-header.{payload}.secret-signature")
}

pub(crate) fn account_token(account: &str) -> serde_json::Value {
    let mut reply = token(&probe_jwt(account));
    reply["result"]["account"] = serde_json::json!(account);
    reply
}

fn status_only(status: u16) -> Probe {
    Probe {
        status,
        too_old: false,
        tenant: None,
    }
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
async fn identity_change_keeps_the_reason_the_account_disappeared() {
    for (first, second) in [
        ("auth_required", "not_found"),
        ("not_found", "auth_required"),
    ] {
        let vault = FakeVault::new(vec![
            Ok(account_token("account")),
            Ok(refusal(first)),
            Ok(refusal(second)),
        ]);
        let tokens = vault.client();
        assert!(tokens.fetch(true).await.1.is_ok());
        for expected in [first, second] {
            assert!(tokens.fetch(true).await.1.is_err());
            let result = sample(Some(&tokens), &crate::Config::default(), false).await;
            assert_eq!(result.check.status, expected);
            assert!(result.eligible.is_none());
            assert!(result.check.claims.is_none());
        }
        assert_eq!(vault.requests.lock().unwrap().len(), 3);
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
        true,
        false,
        async |_| Some(status_only(200)),
    )
    .await
    .check;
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
    let jwt = probe_jwt("account");
    let vault = FakeVault::new(vec![Ok(token(&jwt))]);
    let expected = format!("{}/v1/tenant", motor_lease::ISSUER);
    let result = check_with_probe(
        Some(&vault.client()),
        &config,
        true,
        false,
        async |request| {
            let request = request.build().unwrap();
            assert_eq!(request.url().as_str(), expected);
            assert_eq!(request.method(), reqwest::Method::GET);
            assert_eq!(request.headers()["authorization"], format!("Bearer {jwt}"));
            assert!(request.body().is_none());
            Some(status_only(200))
        },
    )
    .await
    .check;
    assert_eq!(result.broker_status, Some(200));
}

#[tokio::test]
async fn hosted_check_keeps_tenant_status_when_the_body_is_unreadable() {
    let http = crate::hosted::test_http::Http::with_reply_bytes(|path, body| {
        assert_eq!(path, "/v1/tenant");
        assert!(body.is_null());
        (200, b"private-broker-text".to_vec())
    })
    .await;
    let jwt = probe_jwt("account");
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
        let vault = FakeVault::new(vec![Ok(account_token("account"))]);
        let result = check_with_probe(
            Some(&vault.client()),
            &crate::Config::default(),
            true,
            false,
            async |_| status.map(status_only),
        )
        .await
        .check;
        assert_eq!(result.status, "ok");
        assert_eq!(result.broker_status, status);
        assert!(result.claims.is_some());
        assert_eq!(vault.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn eligibility_uses_only_a_200_boolean_for_the_bearer_tenant() {
    use crate::hosted::test_http::Http;
    use serde_json::json;

    for (status, body, expected) in [
        (
            200,
            json!({"tenant_id":"acct:account", "eligible":true, "extra":123}),
            Some(true),
        ),
        (
            200,
            json!({"tenant_id":"acct:account", "eligible":false}),
            Some(false),
        ),
        (200, json!({"tenant_id":"acct:account"}), None),
        (
            200,
            json!({"tenant_id":"acct:other", "eligible":true}),
            None,
        ),
        (
            201,
            json!({"tenant_id":"acct:account", "eligible":true}),
            None,
        ),
        (
            401,
            json!({"tenant_id":"acct:account", "eligible":true}),
            None,
        ),
    ] {
        let http = Http::new(move |path, _| {
            assert_eq!(path, "/v1/tenant");
            (status, body.clone())
        })
        .await;
        let vault = FakeVault::new(vec![
            Ok(account_token("account")),
            Ok(account_token("account")),
        ]);
        let config = crate::Config {
            runner_instance: "test".into(),
            broker_url: Some(http.url.clone()),
            broker_token_source: crate::BrokerTokenSource::Fake,
            ..Default::default()
        };
        let result = sample(Some(&vault.client()), &config, true).await;
        assert_eq!(result.eligible, expected, "HTTP {status}");
        assert_eq!(
            http.requests.lock().unwrap().len(),
            if status == 401 { 2 } else { 1 }
        );
    }
}

/// The broker's recorded `GET /v1/tenant` replies for one account before and
/// after closure (same positive allowance), as published with its contract.
#[tokio::test]
async fn eligibility_reads_the_broker_recorded_tenant_replies() {
    use crate::hosted::test_http::Http;
    use serde_json::json;

    const ACCOUNT: &str = "01JS0000000000000000000001";
    let open = json!({"tenant_id": "acct:01JS0000000000000000000001", "eligible": true,
        "allowance": 25000, "reserved_vcpu_ms": 0, "settled_vcpu_ms": 0, "running_jobs": []});
    let closed = json!({"tenant_id": "acct:01JS0000000000000000000001", "eligible": false,
        "allowance": 25000, "reserved_vcpu_ms": 0, "settled_vcpu_ms": 0, "running_jobs": []});
    for (body, token_account, expected) in [
        (open.clone(), ACCOUNT, Some(true)),
        (closed.clone(), ACCOUNT, Some(false)),
        (open, "01JS0000000000000000000002", None),
        (closed, "01JS0000000000000000000002", None),
    ] {
        let http = Http::new(move |path, _| {
            assert_eq!(path, "/v1/tenant");
            (200, body.clone())
        })
        .await;
        let vault = FakeVault::new(vec![Ok(account_token(token_account))]);
        let config = crate::Config {
            runner_instance: "test".into(),
            broker_url: Some(http.url.clone()),
            broker_token_source: crate::BrokerTokenSource::Fake,
            ..Default::default()
        };
        let result = sample(Some(&vault.client()), &config, true).await;
        assert_eq!(result.eligible, expected, "token account {token_account}");
    }
}

#[tokio::test]
async fn the_check_knows_a_clock_that_is_behind_and_a_ck_motor_that_is_too_old() {
    use crate::hosted::{now_s, test_http::Http};
    let ask = async |iat: u64, status: u16, body: serde_json::Value| {
        let http = Http::new(move |_, _| (status, body.clone())).await;
        let config = crate::Config {
            broker_url: Some(http.url.clone()),
            ..Default::default()
        };
        let claims = serde_json::json!({
            "aud": "cortexkit-runners", "account": "account", "iat": iat, "exp": u64::MAX,
        });
        let jwt = format!(
            "h.{}.s",
            motor_lease::base64url(claims.to_string().as_bytes())
        );
        let mut reply = token(&jwt);
        reply["result"]["account"] = "account".into();
        let vault = FakeVault::new(vec![Ok(reply)]);
        sample(Some(&vault.client()), &config, true).await
    };
    let tenant = || serde_json::json!({"tenant_id": "acct:account", "eligible": true});
    for (iat, expected) in [(now_s(), "ok"), (now_s() + 300, CLOCK_IS_BEHIND)] {
        let sample = ask(iat, 200, tenant()).await;
        assert_eq!(sample.check.status, expected);
        // The settings for Remote Builds don't disappear because of the clock.
        assert_eq!(sample.eligible, Some(true));
    }
    let too_old = serde_json::json!({"error": "client_too_old"});
    assert_eq!(
        ask(now_s(), 426, too_old).await.check.status,
        CLIENT_TOO_OLD
    );
    let other = serde_json::json!({"error": "upgrade"});
    assert_eq!(ask(now_s(), 426, other).await.check.status, "ok");
}
