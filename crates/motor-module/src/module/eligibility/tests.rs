use super::*;
use crate::{
    hosted::{
        account::tests::{expire_cached_token, refusal, FakeVault},
        check::tests::account_token,
        test_http::Http,
    },
    hosted_salt::tests::FakeVault as SaltVault,
    module::Handler,
};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::sync::Semaphore;

#[test]
fn eligibility_expires_after_the_valid_until_timestamp() {
    let status = Eligibility {
        eligible: Some(true),
        checked_at_ms: 1000,
        account_ref: Some("0123456789abcdef".into()),
        revision: 1,
    };
    assert_eq!(
        status.reply(1, 661_000),
        json!({
            "checked_at_ms": 1000,
            "valid_until_ms": 661_000,
            "eligible": true,
            "account_ref": "0123456789abcdef",
        })
    );
    assert_eq!(status.reply(1, 661_001)["eligible"], Value::Null);
    let replaced = status.reply(2, 1000);
    assert_eq!(replaced["eligible"], Value::Null);
    assert_eq!(replaced["account_ref"], Value::Null);
}

async fn until(mut condition: impl FnMut() -> bool) {
    time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("condition did not become true");
}

#[tokio::test]
async fn account_change_rechecks_immediately_and_discards_the_in_flight_reply() {
    let first_read = Arc::new(Semaphore::new(0));
    let release_first = Arc::new(Semaphore::new(0));
    let first_released = Arc::new(Semaphore::new(0));
    let count = Arc::new(AtomicUsize::new(0));
    let http = Http::with_concurrent_reply({
        let (first_read, release_first, first_released, count) = (
            first_read.clone(),
            release_first.clone(),
            first_released.clone(),
            count.clone(),
        );
        move |path, _| {
            assert_eq!(path, "/v1/tenant");
            let request = count.fetch_add(1, Ordering::SeqCst);
            let (first_read, release_first, first_released) = (
                first_read.clone(),
                release_first.clone(),
                first_released.clone(),
            );
            async move {
                let body = match request {
                    0 => {
                        first_read.add_permits(1);
                        release_first.acquire().await.unwrap().forget();
                        first_released.add_permits(1);
                        json!({"tenant_id":"acct:old-account", "eligible":true})
                    }
                    1 => json!({"tenant_id":"acct:new-account", "eligible":false}),
                    _ => panic!("unexpected tenant recheck"),
                };
                (200, serde_json::to_vec(&body).unwrap())
            }
        }
    })
    .await;
    let vault = FakeVault::new(vec![
        Ok(account_token("old-account")),
        Ok(account_token("new-account")),
        Ok(refusal("auth_required")),
    ]);
    let tokens = vault.client();
    let config = Config {
        runner_instance: "test".into(),
        broker_url: Some(http.url.clone()),
        broker_token_source: crate::BrokerTokenSource::Fake,
        ..Default::default()
    };
    let root = cortexkit_test_support::ScratchDir::new("motor-eligibility-change");
    let motor = Motor::open(config.clone(), &root)
        .unwrap()
        .with_module_secrets(SaltVault::new(Some(vec![7; 32])));
    let handler = Handler::new(config)
        .with_motor(motor)
        .with_account_tokens(tokens.clone());
    handler.start_health_sampler();
    time::timeout(Duration::from_secs(5), first_read.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let old = tokens.bearer().await.unwrap();
    // A job can receive a new vault account while a health probe is in flight.
    // Keep the first broker response blocked until the new check publishes.
    expire_cached_token(&tokens).await;
    let new = tokens.bearer().await.unwrap();
    assert_ne!(old, new);
    until(|| handler.eligibility.lock().unwrap().eligible == Some(false)).await;
    assert!(tokens.not_enabled());
    release_first.add_permits(1);
    time::timeout(Duration::from_secs(5), first_released.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let result = handler.eligibility_reply().unwrap();
    let subc_client_rs::HandlerOutcome::Response(bytes) = result else {
        panic!("expected a reply");
    };
    let reply: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["eligible"], false);
    assert_eq!(reply["account_ref"], "8cda8fbec646034d");
    assert!(!String::from_utf8_lossy(&bytes).contains("new-account"));
    assert_eq!(count.load(Ordering::SeqCst), 2);

    expire_cached_token(&tokens).await;
    assert!(matches!(
        tokens.bearer().await,
        Err(crate::hosted::Error::AccountAuthRequired)
    ));
    // That answer was about another account.
    assert!(!tokens.not_enabled());
    until(|| handler.eligibility.lock().unwrap().account_ref.is_none()).await;
    assert_eq!(handler.eligibility.lock().unwrap().eligible, None);
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "no tenant request without login"
    );
    handler.shutdown().await;
}

/// A handler that has just started, whose vault refuses it `refusals` times.
async fn starting_handler(
    http: &Http,
    refusals: usize,
) -> (Handler, Arc<FakeVault>, cortexkit_test_support::ScratchDir) {
    let mut replies: Vec<_> = (0..refusals).map(|_| Ok(refusal("not_found"))).collect();
    replies.push(Ok(account_token("account")));
    let vault = FakeVault::new(replies);
    let config = Config {
        runner_instance: "test".into(),
        broker_url: Some(http.url.clone()),
        broker_token_source: crate::BrokerTokenSource::Fake,
        ..Default::default()
    };
    let root = cortexkit_test_support::ScratchDir::new("motor-eligibility-startup");
    let motor = Motor::open(config.clone(), &root)
        .unwrap()
        .with_module_secrets(SaltVault::starting(Some(vec![7; 32]), 1));
    let handler = Handler::new(config)
        .with_motor(motor)
        .with_account_tokens(vault.starting_client());
    handler.start_health_sampler();
    (handler, vault, root)
}

fn eligibility_answer(handler: &Handler) -> Value {
    let subc_client_rs::HandlerOutcome::Response(bytes) = handler.eligibility_reply().unwrap()
    else {
        panic!("expected a reply");
    };
    serde_json::from_slice(&bytes).unwrap()
}

async fn health_text(handler: &Handler) -> String {
    use subc_client_rs::ModuleHandler;
    let report = handler.health().await;
    format!("{} {}", report.detail.unwrap(), report.metrics.unwrap())
}

#[tokio::test(start_paused = true)]
async fn a_starting_module_answers_with_the_real_account_once_the_vault_recognises_it() {
    use crate::motor::pinned_routing_tests::{until, HeldClock};
    let _clock = HeldClock::new();
    let http = Http::new(|_, _| (200, json!({"tenant_id":"acct:account", "eligible":true}))).await;
    let (handler, vault, _root) = starting_handler(&http, 1).await;
    until("the refused request", || {
        vault.requests.lock().unwrap().len() == 1
    })
    .await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    let waiting = eligibility_answer(&handler);
    assert_eq!(waiting["eligible"], Value::Null);
    assert_eq!(waiting["checked_at_ms"], 0, "nothing was checked yet");
    let text = health_text(&handler).await;
    assert!(!text.contains("sign in with ck"), "{text}");
    assert!(!text.contains("not signed in"), "{text}");

    time::advance(Duration::from_secs(1)).await;
    until("the tenant read", || {
        http.requests.lock().unwrap().len() == 1
    })
    .await;
    // The placement key's vault connection is refused once as well.
    let started = std::time::Instant::now();
    while handler.eligibility.lock().unwrap().checked_at_ms == 0 {
        assert!(started.elapsed() < Duration::from_secs(10));
        time::advance(Duration::from_millis(100)).await;
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(5)))
            .await
            .unwrap();
    }
    let answer = eligibility_answer(&handler);
    assert_eq!(answer["eligible"], true);
    assert!(answer["account_ref"].is_string(), "{answer}");
    let text = health_text(&handler).await;
    assert!(text.contains("sign-in: signed in"), "{text}");
    handler.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_vault_that_never_recognises_the_module_gives_the_refusal_after_the_window() {
    use crate::motor::pinned_routing_tests::{until, HeldClock};
    let _clock = HeldClock::new();
    let http = Http::new(|_, _| panic!("no broker request without a token")).await;
    let (handler, vault, _root) = starting_handler(&http, 7).await;
    for (asked, wait) in [1, 2, 4, 8, 8, 7].into_iter().enumerate() {
        until("a refused request", || {
            vault.requests.lock().unwrap().len() == asked + 1
        })
        .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        let text = health_text(&handler).await;
        assert!(!text.contains("not signed in"), "{text}");
        time::advance(Duration::from_secs(wait)).await;
    }
    until("the published refusal", || {
        handler.eligibility.lock().unwrap().checked_at_ms != 0
    })
    .await;
    assert_eq!(eligibility_answer(&handler)["eligible"], Value::Null);
    let text = health_text(&handler).await;
    assert!(text.contains("Remote Builds lacks permission"), "{text}");
    assert!(!text.contains("sign in with ck"), "{text}");
    handler.shutdown().await;
}
