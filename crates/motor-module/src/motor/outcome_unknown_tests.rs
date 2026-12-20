//! An unknown hosted outcome logs why it could not be determined. Cancellation
//! before Run is different: it has a known outcome even without a host terminal.
use super::pinned_routing_tests::{request, until, HeldClock};
use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
    tests::harness::{Behavior, Harness, NoSsh, UNKNOWN_WALL_MS},
    RunDelivery,
};
use crate::hosted_salt::tests::motor as test_motor;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The runner ends a running job as outcome_unknown on a live connection,
/// with no detail, as motor-runner does: no disconnect or reattach happens,
/// so the runner's terminal must itself reach the log, before the lease is
/// settled, and the settlement must not claim that no terminal arrived.
#[tokio::test]
async fn runner_reported_outcome_unknown_logs_its_cause() {
    let h = Harness::new(Behavior::UnknownTerminal).await;
    let (scratch, repo) = committed_repo();
    let config = h.config();
    let motor = Motor::with_connector(
        config,
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap()
    .with_module_secrets(crate::hosted_salt::tests::FakeVault::new(Some(vec![7; 32])));
    let captured = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(captured.clone());
    let args = crate::cli::RunArgs {
        cwd: Some(repo.clone()),
        command: vec!["true".into()],
        timeout: 30,
        ..crate::cli::RunArgs::default()
    };
    let stream = motor
        .run(crate::cli::build_request(&args).unwrap())
        .unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(terminal.outcome, Outcome::OutcomeUnknown);
    let text = captured.text();
    let job = format!("job_id={id}");
    let reported = text
        .lines()
        .find(|line| line.contains(&job) && line.contains("hosted runner reported outcome unknown"))
        .unwrap_or_else(|| panic!("no runner terminal line: {text}"));
    assert!(reported.contains("WARN"), "{reported}");
    assert!(reported.contains("no detail from the runner"), "{reported}");
    assert!(
        reported.contains(&format!("wall_ms={UNKNOWN_WALL_MS}")),
        "{reported}"
    );
    let settled = text
        .lines()
        .find(|line| line.contains(&job) && line.contains("hosted job outcome unknown"))
        .unwrap_or_else(|| panic!("no outcome-unknown line: {text}"));
    assert!(
        settled.contains("terminal recorded without a detail"),
        "{settled}"
    );
}

/// ck-motor ends a hosted job itself when no terminal ever arrived; the log
/// says so rather than leaving only the settlement line.
#[tokio::test]
async fn outcome_unknown_without_a_runner_terminal_logs_that_none_arrived() {
    let scratch = cortexkit_test_support::ScratchDir::new("motor-outcome-unknown-no-terminal");
    let config = Config {
        ..Config::default()
    };
    let motor = Motor::with_connector(
        config.clone(),
        &scratch.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let id = Uuid::now_v7();
    motor
        .storage
        .create(id, 30, None, Some("test".into()), false)
        .unwrap();
    motor
        .storage
        .hosted_route(id, crate::HostedJobState::new(&config))
        .unwrap();
    let captured = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(captured.clone());
    let (tx, mut rx) = mpsc::channel(4);
    motor.finish_hosted(id, false, &tx).await.unwrap();
    let Some(Ok(StreamRecord::Terminal(terminal))) = rx.recv().await else {
        panic!("expected a terminal")
    };
    assert_eq!(terminal.outcome, Outcome::OutcomeUnknown);
    let text = captured.text();
    assert!(
        text.lines()
            .any(|line| line.contains(&format!("job_id={id}"))
                && line.contains("hosted job outcome unknown")
                && line.contains("no terminal received from the hosted runner")),
        "{text}"
    );
}

async fn attached_terminal(motor: &Motor, id: Uuid) -> StreamRecord {
    let attach = motor.attach(AttachRequest::new(id, 0)).unwrap();
    crate::agent_route::agent_stream(attach, 0)
        .await
        .pop()
        .unwrap()
}

fn assert_unknown(record: StreamRecord) {
    let StreamRecord::Terminal(terminal) = record else {
        panic!("expected a terminal; got {record:?}");
    };
    assert_eq!(terminal.outcome, Outcome::OutcomeUnknown);
    assert_eq!(terminal.ran, Some(Ran::Unknown("maybe".into())));
}

async fn attach_after_cancel_timeout(delivery: RunDelivery) -> Vec<StreamRecord> {
    let _clock = HeldClock::new();
    let h = Harness::new(Behavior::HoldHaveAndIgnoreCancel).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let motor_at = || {
        test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap()
    };
    let motor = motor_at();
    let captured = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(captured.clone());
    let run = motor.run(request(&repo)).unwrap();
    let id = run.job_id;

    until("Have on the leased host connection", || {
        h.frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| matches!(frame, Frame::Have { .. }))
    })
    .await;
    let state = motor.hosted_state(id).unwrap();
    assert!(state.placement.is_some());
    assert_eq!(serde_json::to_value(state).unwrap()["run_sent"], false);
    if delivery == RunDelivery::Unknown {
        // A legacy store can lack the Run delivery field altogether.
        motor
            .storage
            .hosted_update(id, |state| state.run_delivery = delivery)
            .unwrap();
    }
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    drop(run);
    h.run_gate.send_replace(true);
    until("Cancel received without a reply", || {
        h.frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| matches!(frame, Frame::Cancel(_)))
    })
    .await;
    tokio::time::advance(Duration::from_secs(5)).await;

    until("unused booking release acknowledged", || {
        motor.hosted_state(id).unwrap().finish_done
            && !motor.hosted_results.lock().unwrap().contains_key(&id)
    })
    .await;
    assert!(captured
        .text()
        .contains("hosted cancellation delivery timed out"));
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert!(!motor.hosted_state(id).unwrap().run_sent());
    assert_eq!(
        h.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.ends_with("/release"))
            .count(),
        1
    );

    let mut terminals = vec![attached_terminal(&motor, id).await];
    if delivery == RunDelivery::Unknown {
        terminals.push(attached_terminal(&motor, id).await);
    }
    motor.close().await;
    if delivery == RunDelivery::Unknown {
        let reopened = motor_at();
        assert_eq!(
            reopened.hosted_state(id).unwrap().run_delivery,
            RunDelivery::Unknown
        );
        terminals.push(attached_terminal(&reopened, id).await);
        reopened.close().await;
    }
    terminals
}

#[tokio::test(start_paused = true)]
async fn attach_after_cancel_timeout_before_run_reports_cancelled() {
    let record = attach_after_cancel_timeout(RunDelivery::Unsent)
        .await
        .pop()
        .unwrap();
    let StreamRecord::Terminal(terminal) = &record else {
        panic!("expected a terminal; got {record:?}");
    };
    assert_eq!(terminal.outcome, Outcome::Cancelled);
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(terminal.wall_ms, 0);
    assert_eq!(
        terminal.refusal_detail.as_deref(),
        Some("cancelled before the Run was sent")
    );
    println!("{}", serde_json::to_string(&record).unwrap());
}

#[tokio::test(start_paused = true)]
async fn attach_after_cancel_timeout_with_missing_run_marker_is_unknown() {
    let terminals = attach_after_cancel_timeout(RunDelivery::Unknown).await;
    assert_eq!(terminals.len(), 3);
    for terminal in terminals {
        assert_unknown(terminal);
    }
}

#[tokio::test]
async fn attach_after_cancel_with_run_sent_and_no_host_terminal_is_unknown() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let motor_at = || {
        test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap()
    };
    let motor = motor_at();
    let run = motor.run(request(&repo)).unwrap();
    let id = run.job_id;
    until("Run received on the leased host connection", || {
        h.runs.load(Ordering::SeqCst) == 1
    })
    .await;
    let state = motor.hosted_state(id).unwrap();
    assert_eq!(serde_json::to_value(state).unwrap()["run_sent"], true);
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    drop(run);
    motor.close().await;

    // Let the broker forget the booking without a terminal from the host.
    crate::hosted::Client::new(h.route.clone())
        .release(id)
        .await
        .unwrap();
    let motor = motor_at();
    assert_unknown(attached_terminal(&motor, id).await);
    motor.close().await;
}
