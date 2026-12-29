//! The vault refuses a module it hasn't recognised yet, which is what it does
//! to every module in the first seconds after a start.
use super::broker_outage::{hold_clock, terminal_and_progress, until};
use super::*;
use crate::hosted::account::tests::{refusal, token, FakeVault};
use crate::hosted::boat_tests::committed_repo;
use crate::hosted_salt::tests::FakeVault as SaltVault;
use tokio::time;

fn starting_motor(
    h: &Harness,
    scratch: &Scratch,
    salt: Arc<SaltVault>,
    vault: &Arc<FakeVault>,
) -> crate::Motor {
    crate::Motor::with_connector(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap()
    .with_module_secrets(salt)
    .with_request_config(Config {
        broker_token_source: BrokerTokenSource::CkAccount,
        ..h.config()
    })
    .with_account_tokens(vault.starting_client())
}

const KEY_WAIT: &str = "the vault has not recognised ck-motor yet";
const TOKEN_WAIT: &str = "hosted account retry wait";

/// Runs one job, letting each wait in turn pass, and returns its terminal.
async fn run(motor: &crate::Motor, repo: &Path, waits: &[(&str, u64)]) -> TerminalRecord {
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let mut request = Harness::request(repo);
    request.queue_wait_limit_s = Some(120);
    let job = tokio::spawn(terminal_and_progress(motor.run(request).unwrap()));
    for (i, (wait, seconds)) in waits.iter().enumerate() {
        let seen = waits[..i].iter().filter(|(other, _)| other == wait).count();
        until(wait, || {
            job.is_finished() || logs.text().matches(wait).count() > seen
        })
        .await;
        assert!(!job.is_finished(), "the job ended before {wait} {seen}");
        time::advance(Duration::from_secs(*seconds) + Duration::from_millis(1)).await;
    }
    until("the terminal without more time", || job.is_finished()).await;
    job.await.unwrap().0
}

#[tokio::test(start_paused = true)]
async fn a_run_waits_until_the_vault_recognises_the_module() {
    let _clock = hold_clock();
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let vault = FakeVault::new(vec![
        Ok(refusal("not_found")),
        Ok(token("hosted-test-bearer")),
    ]);
    let salt = SaltVault::starting(Some(vec![7; 32]), 1);
    let motor = starting_motor(&h, &scratch, salt, &vault);
    let terminal = run(&motor, &repo, &[(KEY_WAIT, 1), (TOKEN_WAIT, 1)]).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
    assert_eq!(vault.requests.lock().unwrap().len(), 2);
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_run_is_refused_when_the_vault_still_refuses_after_the_window() {
    let _clock = hold_clock();
    let refused = Outcome::RefusedBeforeStart {
        reason: RefusalReason::RunnerAuthenticationFailed,
    };
    let h = Harness::new(Behavior::CompleteRun).await;

    let (scratch, repo) = committed_repo();
    let vault = FakeVault::new((0..7).map(|_| Ok(refusal("not_found"))).collect());
    let salt = SaltVault::new(Some(vec![7; 32]));
    let motor = starting_motor(&h, &scratch, salt, &vault);
    let waits = [1, 2, 4, 8, 8, 8].map(|seconds| (TOKEN_WAIT, seconds));
    let terminal = run(&motor, &repo, &waits).await;
    assert_eq!(terminal.outcome, refused);
    assert_eq!(terminal.refusal_detail(), Some("hosted_account_not_found: Remote Builds doesn't have permission to use your CortexKit account. Check the Remote Builds installation."));

    let (scratch, repo) = committed_repo();
    let vault = FakeVault::new(vec![]);
    let salt = SaltVault::starting(Some(vec![7; 32]), usize::MAX);
    let motor = starting_motor(&h, &scratch, salt, &vault);
    let waits = [1, 2, 4, 8, 8, 7].map(|seconds| (KEY_WAIT, seconds));
    let terminal = run(&motor, &repo, &waits).await;
    assert_eq!(terminal.outcome, refused);
    assert_eq!(
        terminal.refusal_detail(),
        Some("hosted_vault_not_attested: the vault didn't accept ck-motor as its own module")
    );
    assert!(h.requests.lock().unwrap().is_empty());
}
