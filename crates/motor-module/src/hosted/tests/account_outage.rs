use super::broker_outage::{hold_clock, terminal_and_progress, until};
use super::*;
use crate::hosted::account::tests::{refusal, token, FakeVault};
use crate::hosted::boat_tests::committed_repo;
use tokio::time::{self, Instant};

fn account_motor(h: &Harness, scratch: &Scratch, vault: &Arc<FakeVault>) -> crate::Motor {
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    // Keep the loopback broker fixture and select the account token source for
    // the test request so it exercises the same bearer path as an HTTPS broker.
    motor
        .with_request_config(Config {
            broker_token_source: BrokerTokenSource::CkAccount,
            ..h.config()
        })
        .with_account_tokens(vault.client())
}

fn transient(retry_after_ms: u64) -> serde_json::Value {
    let mut reply = refusal("transient");
    reply["result"]["error"]["retry_after_ms"] = retry_after_ms.into();
    reply
}

#[tokio::test]
async fn account_outage_recovers_and_runs_with_placement_progress() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let vault = FakeVault::new(vec![Ok(transient(3_000)), Ok(token("hosted-test-bearer"))]);
    let motor = account_motor(&h, &scratch, &vault);
    let started = Instant::now();
    let stream = motor
        .run(Harness::request(&repo).with_progress(true))
        .unwrap();
    let id = stream.job_id;
    let (terminal, progress) =
        time::timeout(Duration::from_secs(20), terminal_and_progress(stream))
            .await
            .expect("placement must recover when the account service serves a token");
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert!(progress
        .iter()
        .any(|p| p.phase() == &ProgressPhase::PlacementWait && p.phase_elapsed_ms() >= 2_000));
    assert_eq!(vault.requests.lock().unwrap().len(), 2);
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(motor.hosted_state(id).unwrap().placement_attempts, 1);
}

async fn exhaust_account_outage(queue_wait_s: u64, retry_waits_s: &[u64], expected_wait_s: u64) {
    let _clock = hold_clock();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let vault = FakeVault::new(
        retry_waits_s
            .iter()
            .map(|_| Err(io::Error::other("account service unavailable")))
            .collect(),
    );
    let motor = account_motor(&h, &scratch, &vault);
    let mut request = Harness::request(&repo);
    request.queue_wait_limit_s = Some(queue_wait_s);
    let started = Instant::now();
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(terminal_and_progress(stream));

    for (i, &wait_s) in retry_waits_s.iter().enumerate() {
        until("account retry sleep", || {
            job.is_finished() || logs.text().matches("hosted account retry wait").count() > i
        })
        .await;
        assert!(!job.is_finished(), "the account retry window ended early");
        // Move past the timer's millisecond granularity before observing the
        // next retry; the final wait still ends at the original deadline.
        time::advance(Duration::from_secs(wait_s) + Duration::from_millis(1)).await;
    }
    until("terminal after account retry exhaustion", || {
        job.is_finished()
    })
    .await;
    let (terminal, _) = job.await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(expected_wait_s));
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::Unreachable
        }
    );
    assert_eq!(
        terminal.refusal_detail.as_deref(),
        Some("hosted_account_transient")
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(vault.requests.lock().unwrap().len(), retry_waits_s.len());
    assert!(h.requests.lock().unwrap().is_empty());
    assert_eq!(motor.hosted_state(id).unwrap().placement_attempts, 0);
}

#[tokio::test(start_paused = true)]
async fn account_outage_exhausts_sixty_second_bound() {
    exhaust_account_outage(120, &[1, 2, 4, 8, 8, 8, 8, 8, 8, 5], 60).await;
}

#[tokio::test(start_paused = true)]
async fn account_outage_is_capped_by_queue_budget() {
    exhaust_account_outage(3, &[1, 2], 3).await;
}

#[tokio::test(start_paused = true)]
async fn account_auth_required_does_not_wait_or_retry() {
    let _clock = hold_clock();
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let vault = FakeVault::new(vec![Ok(refusal("auth_required"))]);
    let motor = account_motor(&h, &scratch, &vault);
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let job = tokio::spawn(terminal_and_progress(stream));
    until("terminal without advancing the clock", || job.is_finished()).await;
    let (terminal, _) = job.await.unwrap();
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerAuthenticationFailed
        }
    );
    assert_eq!(
        terminal.refusal_detail.as_deref(),
        Some("hosted_account_auth_required: a person must run `ck account login`")
    );
    assert_eq!(vault.requests.lock().unwrap().len(), 1);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn account_outage_cancel_interrupts_backoff() {
    let _clock = hold_clock();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let vault = FakeVault::new(vec![Ok(transient(3_000))]);
    let motor = account_motor(&h, &scratch, &vault);
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(terminal_and_progress(stream));
    until("account retry sleep", || {
        logs.text().contains("hosted account retry wait")
    })
    .await;
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    until("cancelled terminal without advancing the clock", || {
        job.is_finished()
    })
    .await;
    let (terminal, _) = job.await.unwrap();
    assert_eq!(terminal.outcome, Outcome::Cancelled);
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(vault.requests.lock().unwrap().len(), 1);
    assert!(h.requests.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn account_outage_after_broker_wait_retries_the_bearer() {
    let _clock = hold_clock();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let sent = AtomicUsize::new(0);
    let http = super::super::test_http::Http::new(move |_, _| {
        if sent.fetch_add(1, Ordering::SeqCst) == 0 {
            (
                202,
                serde_json::json!({"status": "provisioning", "retry_after_ms": 1_000}),
            )
        } else {
            (200, serde_json::json!({"granted": true}))
        }
    })
    .await;
    let config = Config {
        broker_url: Some(http.url.clone()),
        broker_token_source: BrokerTokenSource::CkAccount,
        ..Config::default()
    };
    let vault = FakeVault::new(vec![Ok(transient(250)), Ok(token("hosted-test-bearer"))]);
    let client =
        Client::new(HostedJobState::new(&config)).with_account_tokens(Some(vault.client()));
    let post = tokio::spawn(async move {
        client
            .post_ready_authorized::<_, serde_json::Value>(
                "/v1/leases",
                &serde_json::json!({"job": "fixture"}),
                "initial-bearer".into(),
                LeaseDeadline::Fixed(Instant::now() + Duration::from_secs(30)),
                Error::Broker,
            )
            .await
    });
    until("broker retry sleep", || {
        logs.text().contains("hosted broker retry wait")
    })
    .await;
    time::advance(Duration::from_millis(
        MIN_PROVISIONING_RETRY_MS.max(1_000) + 1,
    ))
    .await;
    until("account retry sleep", || {
        logs.text().contains("hosted account retry wait")
    })
    .await;
    assert_eq!(http.requests.lock().unwrap().len(), 1);
    time::advance(Duration::from_millis(251)).await;
    until("broker response after bearer recovery", || {
        post.is_finished()
    })
    .await;
    assert_eq!(
        post.await.unwrap(),
        Ok(serde_json::json!({"granted": true}))
    );
    assert_eq!(vault.requests.lock().unwrap().len(), 2);
    assert_eq!(
        *http.requests.lock().unwrap(),
        vec![("/v1/leases".into(), serde_json::json!({"job": "fixture"})); 2]
    );
}

#[tokio::test]
async fn a_resumed_job_that_gets_no_token_names_the_account_service_at_the_end() {
    let h = Harness::new(Behavior::Normal).await;
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let storage = stored(&scratch, id, h.route.clone());
    let (channel, _) = Client::new(h.route.clone())
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .unwrap();
    drop(channel);
    // ck-motor starts again and has to release that booking first.
    let route = HostedJobState {
        token_source: BrokerTokenSource::CkAccount,
        ..storage.job(id).unwrap().hosted.unwrap()
    };
    let vault = FakeVault::new(
        (0..64)
            .map(|_| Err(io::Error::other("account service unavailable")))
            .collect(),
    );
    let client = Client::new(route).with_account_tokens(Some(vault.client()));
    let limit = Duration::from_millis(500);
    assert!(
        time::timeout(limit, client.rebook_when_answered(id, &storage, None))
            .await
            .is_err(),
        "the queue-wait limit has to end the wait"
    );
    let detail = client.queue_wait_expiry_detail(None).unwrap();
    assert!(
        detail.starts_with("hosted_account_transient; queue wait expired"),
        "{detail}"
    );
    assert!(
        detail.contains("; the account service can't be reached since "),
        "{detail}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_job_in_line_waits_for_the_vaults_password_and_says_so() {
    let _clock = hold_clock();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back((
        503,
        serde_json::json!({"error":"no_capacity"}),
        "1",
    ));
    let (scratch, repo) = committed_repo();
    let locked = || {
        let error = serde_json::json!({"class":"transient", "code":"vault_locked"});
        Ok(serde_json::json!({"result": {"error": error}}))
    };
    let vault = FakeVault::new(vec![
        Ok(token("hosted-test-bearer")),
        locked(),
        Ok(token("hosted-test-bearer")),
    ]);
    let tokens = vault.client();
    let motor = account_motor(&h, &scratch, &vault).with_account_tokens(tokens.clone());
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(terminal_and_progress(stream));
    until("the broker's first answer", || {
        logs.text().contains("hosted broker retry wait")
    })
    .await;
    // The vault restarted, and its password is missing now.
    crate::hosted::account::tests::expire_cached_token(&tokens).await;
    time::advance(Duration::from_millis(1_001)).await;
    until("a wait for the vault", || {
        logs.text().contains("hosted account retry wait")
    })
    .await;
    let waiting = motor.job_status(id).await.unwrap().waiting_on.unwrap();
    assert!(
        waiting.starts_with("the vault, which is locked; run `ck auth unlock` (since "),
        "{waiting}"
    );
    time::advance(Duration::from_millis(1_001)).await;
    until("the job's end after the password", || job.is_finished()).await;
    let (terminal, _) = job.await.unwrap();
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
}
