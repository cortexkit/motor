use super::*;
use crate::hosted::account::tests::{token, FakeVault};

#[tokio::test]
async fn hosted_account_token_is_shared_for_lease_reattach_and_release() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let mut route = h.route.clone();
    route.token_source = BrokerTokenSource::CkAccount;
    let storage = stored(&scratch, id, route.clone());
    let vault = FakeVault::new(vec![Ok(token("hosted-test-bearer"))]);
    let client = Client::new(route).with_account_tokens(Some(vault.client()));
    let (channel, _) = client
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .unwrap();
    drop(channel);
    drop(client.attach(id, &storage).await.unwrap());
    client.release(id).await.unwrap();
    assert_eq!(vault.requests.lock().unwrap().len(), 1);
    assert_eq!(h.requests.lock().unwrap().len(), 3);
    let job = serde_json::to_string(&storage.job(id)).unwrap();
    assert!(!job.contains("hosted-test-bearer"));
}

#[tokio::test]
async fn hosted_broker_receives_refreshed_vault_bearer_after_invalidation() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let mut route = h.route.clone();
    route.token_source = BrokerTokenSource::CkAccount;
    let storage = stored(&scratch, id, route.clone());
    let vault = FakeVault::new(vec![
        Ok(token("hosted-test-bearer")),
        Ok(token("rotated-fixture")),
        Ok(token("still-invalid-fixture")),
    ]);
    let tokens = vault.client();
    let client = Client::new(route).with_account_tokens(Some(tokens.clone()));
    drop(
        client
            .run(id, &Harness::request(&scratch.0), &storage)
            .await
            .unwrap(),
    );
    tokens.invalidate("hosted-test-bearer").await;
    assert!(matches!(
        client.attach(id, &storage).await,
        Err(Error::AccountInvalid)
    ));
    assert_eq!(vault.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn the_budget_refusal_of_an_account_that_was_never_enabled_says_so() {
    let vault = FakeVault::new(vec![Ok(token("bearer"))]);
    let tokens = vault.client();
    tokens.bearer().await.unwrap();
    let client = Client::new(HostedJobState::new(&Config::default()))
        .with_account_tokens(Some(tokens.clone()));
    let detail = |error: Error| client.refusal_detail(error, error.detail());
    let revision = tokens.identity().revision;
    for enabled in [None, Some(true)] {
        tokens.note_enabled(revision, enabled);
        assert!(detail(Error::Budget).contains("has used up its build budget"));
    }
    tokens.note_enabled(revision, Some(false));
    assert_eq!(
        detail(Error::Budget),
        "hosted_budget_exhausted: this account isn't enabled for Remote Builds; \
         another CortexKit account may be"
    );
    assert!(!detail(Error::NoCredit).contains("enabled"));
    // An answer about the account that was signed in before doesn't count.
    tokens.note_enabled(revision + 1, Some(false));
    assert!(detail(Error::Budget).contains("has used up its build budget"));
}
