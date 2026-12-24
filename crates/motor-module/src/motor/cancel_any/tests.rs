use super::*;
use crate::{
    hosted::{
        boat_tests::committed_repo,
        tests::harness::{Behavior, Harness, NoSsh},
    },
    motor::{
        first::tests::{Rig, ID, PREFIX, TWIN},
        pinned_routing_tests::{request, until, HeldClock},
    },
};
use motor_protocol::{RefusalReason, StreamRecord};
use std::sync::{atomic::AtomicUsize, Arc};

fn ended(rig: &Rig, id: Uuid, outcome: Outcome) {
    let terminal =
        TerminalRecord::new(id, outcome, 0, 0, 0).with_refusal_detail("host rack7 said so");
    rig.motor.storage.local_terminal(terminal).unwrap();
}

/// A waiting build has asked the broker for a server. Ending it must give that
/// place back, and its caller must learn who ended it.
#[tokio::test(start_paused = true)]
async fn a_waiting_build_leaves_the_line_and_its_caller_reads_why() {
    let _clock = HeldClock::new();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back((
        503,
        serde_json::json!({"error":"no_capacity"}),
        "30",
    ));
    let (scratch, repo) = committed_repo();
    let motor = Motor::with_connector(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap()
    .with_module_secrets(crate::hosted_salt::tests::FakeVault::new(Some(vec![7; 32])));
    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    until("capacity retry sleep", || {
        logs.text().contains("hosted broker retry wait")
    })
    .await;
    let reply = motor.cancel_any(&id.to_string()[..13]).await.unwrap();
    assert_eq!(reply.job_id, id);
    assert_eq!(
        reply.project.as_deref(),
        repo.file_name().and_then(|name| name.to_str())
    );
    assert_eq!(reply.folder.as_deref(), repo.to_str());
    assert!(
        matches!(
            reply.was,
            Was::Open {
                state: State::Waiting,
                ..
            }
        ),
        "{reply:?}"
    );
    let task = tokio::spawn(crate::agent_route::agent_stream(stream, 0));
    until("the caller's result", || task.is_finished()).await;
    let records = task.await.unwrap();
    let Some(StreamRecord::Terminal(terminal)) = records.last() else {
        panic!("no terminal record")
    };
    assert_eq!(terminal.outcome, Outcome::Cancelled);
    assert_eq!(terminal.refusal_detail.as_deref(), Some(ENDED));
    until("release acknowledged", || {
        motor.hosted_state(id).unwrap().finish_done
    })
    .await;
    let released = h
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|path| path.ends_with("/release"))
        .count();
    assert_eq!(released, 1);
    assert!(motor.builds(&Default::default()).builds.is_empty());
    // Cancelling once more reports the outcome.
    let again = motor.cancel_any(&id.to_string()).await.unwrap();
    assert!(
        matches!(&again.was, Was::Ended(terminal) if terminal.outcome == Outcome::Cancelled),
        "{again:?}"
    );
    assert_eq!(again.project, reply.project);
    motor.close().await;
}

#[tokio::test]
async fn job_ids_are_resolved_as_for_first_and_ended_builds_only_report() {
    let rig = Rig::new().await;
    let refused = |wanted: &'static str| {
        let motor = rig.motor.clone();
        async move { motor.cancel_any(wanted).await.unwrap_err() }
    };
    assert_eq!(refused("01a29e4b").await.code, "invalid_params");
    let unknown = refused(PREFIX).await;
    assert_eq!(unknown.code, "motor_job_not_found");
    assert_eq!(
        unknown.message,
        format!("no build here has a job ID that starts with {PREFIX}")
    );
    let (id, twin) = (rig.waiting(ID), rig.waiting(TWIN));
    let ambiguous = refused(PREFIX).await;
    assert_eq!(ambiguous.code, "motor_job_ambiguous");
    assert_eq!(
        ambiguous.message,
        format!("{PREFIX} fits several builds: {ID}, {TWIN}; give more of the job ID")
    );
    ended(&rig, id, Outcome::Exit { code: 3 });
    let reply = rig.motor.cancel_any(ID).await.unwrap();
    let Was::Ended(terminal) = reply.was else {
        panic!("an ended build was cancelled")
    };
    assert_eq!(terminal.outcome, Outcome::Exit { code: 3 });
    assert_eq!(terminal.refusal_detail, None, "a stored text names servers");
    assert!(!rig.motor.storage.job(id).unwrap().ended_by_other);
    ended(
        &rig,
        twin,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerFull,
        },
    );
    let ambiguous = refused(PREFIX).await;
    assert!(
        ambiguous.message.contains("several ended builds"),
        "{}",
        ambiguous.message
    );
}

#[test]
fn only_a_cancelled_result_is_explained() {
    let id: Uuid = ID.parse().unwrap();
    let job = Job {
        ended_by_other: true,
        ..Job::default()
    };
    let detail = |outcome, killed: Option<Killed>, stored: Option<&str>, job: &Job| {
        let mut terminal = TerminalRecord::new(id, outcome, 0, 0, 0);
        terminal.killed = killed;
        terminal.refusal_detail = stored.map(Into::into);
        explain(&mut terminal, Some(job));
        terminal.refusal_detail
    };
    let killed = Some(Killed::Cancel);
    let signal = Outcome::Signal { signal: 15 };
    assert_eq!(detail(signal, killed.clone(), None, &job).unwrap(), ENDED);
    let waits = Some(crate::hosted::CANCEL_ACKNOWLEDGED);
    assert!(detail(Outcome::OutcomeUnknown, None, waits, &job)
        .unwrap()
        .starts_with(ENDED));
    // It ended on its own before the cancel arrived.
    assert_eq!(detail(Outcome::Exit { code: 0 }, None, None, &job), None);
    // Its own caller cancelled it.
    let own = Job::default();
    assert_eq!(detail(Outcome::Cancelled, killed, None, &own), None);
}
