//! Uploads that the host cuts while ck-motor keeps running.
use super::restart::CUT_UPLOAD_NOTICE;
use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records, Boat},
    tests::harness::{Behavior, CutProof, Harness, NoSsh, Scratch, CUT_DETAIL},
};
use crate::hosted_salt::tests::motor as test_motor;
use crate::motor::pinned_routing_tests::lease_bodies;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A repository whose upload is far larger than the socket buffers, so cutting
/// it makes the client's write fail.
fn large_repo() -> (Scratch, PathBuf) {
    let (scratch, repo) = committed_repo();
    let mut bytes = vec![0; 16 * 1024 * 1024];
    getrandom::fill(&mut bytes).unwrap();
    std::fs::write(repo.join("incompressible.bin"), bytes).unwrap();
    (scratch, repo)
}

fn open(config: Config, scratch: &Scratch) -> Motor {
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    test_motor(config, &scratch.0.join("state"), ssh).unwrap()
}

async fn next(stream: &mut JobStream) -> StreamRecord {
    tokio::time::timeout(Duration::from_secs(60), stream.records.recv())
        .await
        .expect("timed out waiting for a record")
        .expect("stream closed before terminal")
        .unwrap()
}

/// Every record up to and including the terminal.
async fn collect(stream: &mut JobStream) -> Vec<StreamRecord> {
    let mut records = Vec::new();
    loop {
        records.push(next(stream).await);
        if matches!(records.last(), Some(StreamRecord::Terminal(_))) {
            return records;
        }
    }
}

async fn until_accepted(stream: &mut JobStream) {
    while !matches!(next(stream).await, StreamRecord::Accepted(_)) {}
}

async fn until_rebooking(stream: &mut JobStream) {
    loop {
        match next(stream).await {
            StreamRecord::Progress(p) if p.detail() == Some(CUT_UPLOAD_NOTICE) => return,
            StreamRecord::Terminal(terminal) => {
                panic!("the job ended instead of booking again: {terminal:?}")
            }
            _ => {}
        }
    }
}

fn terminal(records: &[StreamRecord]) -> &TerminalRecord {
    match records.last() {
        Some(StreamRecord::Terminal(terminal)) => terminal,
        other => panic!("expected a terminal, got {other:?}"),
    }
}

fn assert_cut_refusal(terminal: &TerminalRecord) {
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::TransferInterrupted
        },
        "{terminal:?}"
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(terminal.refusal_detail.as_deref(), Some(CUT_DETAIL));
}

/// The caller, `exec.status`, the stored record and the job history must agree.
async fn assert_cancelled(
    motor: &Motor,
    id: Uuid,
    terminal: &TerminalRecord,
    detail: Option<&str>,
) {
    assert_eq!(terminal.outcome, Outcome::Cancelled, "{terminal:?}");
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(terminal.refusal_detail.as_deref(), detail);
    let status = motor.job_status(id).await.unwrap();
    assert_eq!(status.terminal.as_ref(), Some(terminal));
    let stored = motor.hosted_state(id).unwrap();
    assert_eq!(stored.terminal.as_ref(), Some(terminal));
    assert_eq!(stored.hosted_code, None);
}

fn no_capacity(h: &Harness, retry_after: &'static str) {
    h.lease_replies.lock().unwrap().push_back((
        503,
        serde_json::json!({"error":"no_capacity"}),
        retry_after,
    ));
}

#[tokio::test]
async fn cut_upload_is_rebooked_in_place_and_accepted_once() {
    for platform in [Platform::Linux, Platform::Macos, Platform::Windows] {
        let h = Harness::new(Behavior::CutUploads(1, CutProof::NotStarted)).await;
        h.run_gate.send_replace(false);
        let (scratch, repo) = large_repo();
        let motor = open(h.config(), &scratch);
        let mut stream = motor
            .run(
                Harness::request(&repo)
                    .with_platform(platform)
                    .with_progress(true),
            )
            .unwrap();
        let id = stream.job_id;
        until_accepted(&mut stream).await;
        no_capacity(&h, "2");
        h.run_gate.send_replace(true);
        until_rebooking(&mut stream).await;
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.state, "queued");
        assert_eq!(status.waiting_on.as_deref(), Some(CUT_UPLOAD_NOTICE));
        assert!(CUT_UPLOAD_NOTICE.len() <= 120);

        let records = collect(&mut stream).await;
        assert_eq!(terminal(&records).outcome, Outcome::Exit { code: 0 });
        assert_eq!(terminal(&records).job_id, id);
        assert!(
            !records
                .iter()
                .any(|record| matches!(record, StreamRecord::Accepted(_))),
            "a second acceptance reached the caller: {records:?}"
        );
        let leases = lease_bodies(&h);
        assert_eq!(leases.len(), 3, "one booking was asked for twice");
        assert_eq!(leases[1]["job_id"], leases[2]["job_id"]);
        assert_ne!(leases[1]["job_id"], leases[0]["job_id"]);
        for lease in &leases {
            assert_eq!(lease["queue_key"], id.to_string());
        }
        assert_eq!(h.runs.load(Ordering::SeqCst), 2);
        let release = format!(
            "/v1/leases/{}/release",
            leases[0]["job_id"].as_str().unwrap()
        );
        super::pinned_routing_tests::until("release the cut booking", || {
            h.requests.lock().unwrap().contains(&release)
        })
        .await;
        drop(stream);
        motor.close().await;
    }
}

#[tokio::test]
async fn keyed_cut_upload_keeps_the_replacement_admission_refusal() {
    let h = Harness::new(Behavior::CutUploads(
        1,
        CutProof::NotStartedThenRefused("request_rejected"),
    ))
    .await;
    let (scratch, repo) = large_repo();
    let motor = open(h.config(), &scratch);
    let request = Harness::request(&repo).with_submission_key("caller:cut-0001");
    let mut stream = motor
        .submit_agent(request, None, "reserved:aft")
        .await
        .unwrap();
    let id = stream.job_id;
    until_accepted(&mut stream).await;
    let records = collect(&mut stream).await;
    let refusal = terminal(&records);
    assert_eq!(h.runs.load(Ordering::SeqCst), 2);
    assert_eq!(refusal.job_id, id);
    assert_eq!(
        refusal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RequestRejected,
        }
    );
    assert_eq!(refusal.ran, Some(Ran::None));
    let job = motor.storage.job(id).unwrap();
    assert!(job.hosted_complete());
    assert_eq!(job.local_terminal.as_ref(), Some(refusal));
    assert_eq!(job.hosted_route().unwrap().terminal.as_ref(), Some(refusal));
    assert!(job.submission.unwrap().accepted.is_some());
    drop(stream);
    motor.close().await;
}

#[tokio::test]
async fn unkeyed_cut_upload_is_not_rebooked_again_after_drain_refusal() {
    let h = Harness::new(Behavior::CutUploads(
        1,
        CutProof::NotStartedThenRefused("runner_draining"),
    ))
    .await;
    let (scratch, repo) = large_repo();
    let motor = open(h.config(), &scratch);
    let mut stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    until_accepted(&mut stream).await;
    let records = collect(&mut stream).await;
    let refusal = terminal(&records);
    assert_eq!(refusal.job_id, id);
    assert_eq!(
        refusal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerDraining
        }
    );
    assert_eq!(refusal.ran, Some(Ran::None));
    assert!(motor.storage.job(id).unwrap().submission.is_none());
    assert_eq!(lease_bodies(&h).len(), 2);
    assert_eq!(h.runs.load(Ordering::SeqCst), 2);
    drop(stream);
    motor.close().await;
}

#[tokio::test]
async fn third_cut_upload_delivers_the_runners_refusal() {
    let h = Harness::new(Behavior::CutUploads(3, CutProof::NotStarted)).await;
    let (scratch, repo) = large_repo();
    let motor = open(h.config(), &scratch);
    let mut stream = motor
        .run(Harness::request(&repo).with_progress(true))
        .unwrap();
    let id = stream.job_id;
    let records = collect(&mut stream).await;
    assert_cut_refusal(terminal(&records));
    let accepted = |record: &&StreamRecord| matches!(record, StreamRecord::Accepted(_));
    assert_eq!(records.iter().filter(accepted).count(), 1);
    assert_eq!(lease_bodies(&h).len(), 3);
    assert_eq!(h.runs.load(Ordering::SeqCst), 3);
    let status = motor.job_status(id).await.unwrap();
    assert_eq!(status.terminal.as_ref(), Some(terminal(&records)));
    drop(stream);
    motor.close().await;
}

#[tokio::test]
async fn cancel_during_a_cut_upload_never_books_again() {
    for proof in [CutProof::NotStarted, CutProof::NotStartedDespiteCancel] {
        let h = Harness::new(Behavior::CutUploads(9, proof)).await;
        h.run_gate.send_replace(false);
        let (scratch, repo) = large_repo();
        let motor = open(h.config(), &scratch);
        let mut stream = motor.run(Harness::request(&repo)).unwrap();
        until_accepted(&mut stream).await;
        let id = stream.job_id;
        stream.cancel().unwrap();
        let records = collect(&mut stream).await;
        // The host may name the cut upload instead of the cancel that ended it.
        let detail = (proof == CutProof::NotStartedDespiteCancel).then_some(CUT_DETAIL);
        assert_cancelled(&motor, id, terminal(&records), detail).await;
        assert_eq!(lease_bodies(&h).len(), 1);
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        drop(stream);
        motor.close().await;
    }
}

#[tokio::test]
async fn cancel_while_waiting_to_book_again_ends_cancelled() {
    let h = Harness::new(Behavior::CutUploads(9, CutProof::NotStarted)).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = large_repo();
    let motor = open(h.config(), &scratch);
    let mut stream = motor
        .run(Harness::request(&repo).with_progress(true))
        .unwrap();
    until_accepted(&mut stream).await;
    no_capacity(&h, "30");
    h.run_gate.send_replace(true);
    until_rebooking(&mut stream).await;
    stream.cancel().unwrap();
    let records = collect(&mut stream).await;
    assert_eq!(terminal(&records).outcome, Outcome::Cancelled);
    assert_eq!(terminal(&records).ran, Some(Ran::None));
    assert!(lease_bodies(&h).len() <= 2);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    drop(stream);
    motor.close().await;
}

#[tokio::test]
async fn cut_upload_without_proof_is_not_resubmitted() {
    let h = Harness::new(Behavior::CutUploads(9, CutProof::Unstated)).await;
    let (scratch, repo) = large_repo();
    let motor = open(h.config(), &scratch);
    let mut stream = motor.run(Harness::request(&repo)).unwrap();
    let records = collect(&mut stream).await;
    assert_eq!(terminal(&records).ran, None);
    assert_eq!(lease_bodies(&h).len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    drop(stream);
    motor.close().await;

    let h = Harness::new(Behavior::CutUploads(9, CutProof::Silent)).await;
    let (scratch, repo) = large_repo();
    let motor = open(h.config(), &scratch);
    let stream = motor.run(Harness::request(&repo)).unwrap();
    super::pinned_routing_tests::until("repeated attaches to the same job", || {
        let frames = h.frames.lock().unwrap();
        let attach = |frame: &&Frame| matches!(frame, Frame::Attach(_));
        frames.iter().filter(attach).count() >= 3
    })
    .await;
    assert_eq!(lease_bodies(&h).len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    drop(stream);
    motor.close().await;
}

#[tokio::test]
async fn cut_upload_delivers_the_refusal_when_the_queue_budget_runs_out() {
    let h = Harness::new(Behavior::CutUploads(1, CutProof::NotStarted)).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = large_repo();
    let motor = open(h.config(), &scratch);
    let mut request = Harness::request(&repo).with_progress(true);
    request.queue_wait_limit_s = Some(8);
    let mut stream = motor.run(request).unwrap();
    until_accepted(&mut stream).await;
    no_capacity(&h, "30");
    h.run_gate.send_replace(true);
    let records = collect(&mut stream).await;
    assert_cut_refusal(terminal(&records));
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    drop(stream);
    motor.close().await;
}

#[tokio::test]
async fn cut_upload_count_survives_a_restart() {
    let h = Harness::new(Behavior::CutUploads(9, CutProof::NotStarted)).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = large_repo();
    let before = open(h.config(), &scratch);
    let mut stream = before
        .run(Harness::request(&repo).with_progress(true))
        .unwrap();
    let id = stream.job_id;
    until_accepted(&mut stream).await;
    no_capacity(&h, "30");
    h.run_gate.send_replace(true);
    until_rebooking(&mut stream).await;
    super::pinned_routing_tests::until("the second booking", || lease_bodies(&h).len() == 2).await;
    let rebooks = |motor: &Motor| motor.hosted_state(id).unwrap().upload_rebooks;
    assert_eq!(rebooks(&before), Some(1));
    drop(stream);
    before.close().await;

    let after = open(h.config(), &scratch);
    assert_eq!(rebooks(&after), Some(1));
    after.resume_finishes().await;
    let mut stream = after.attach(AttachRequest::new(id, 0)).unwrap();
    let records = collect(&mut stream).await;
    assert_cut_refusal(terminal(&records));
    assert_eq!(rebooks(&after), Some(2));
    assert_eq!(h.runs.load(Ordering::SeqCst), 3);
    drop(stream);
    after.close().await;
}

#[tokio::test]
async fn cut_boat_upload_finishes_the_old_booking_before_the_new_lease() {
    let boat = Boat::new(0, false).await;
    boat.cut_uploads.store(1, Ordering::SeqCst);
    let (scratch, repo) = large_repo();
    let motor = open(boat.config.clone(), &scratch);
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    let (output, terminal) = records(stream).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
    assert_eq!(output, b"same output\n");
    let calls = boat.requests.lock().unwrap().clone();
    let finish = format!("/v1/leases/{id}/finish");
    let finishes: Vec<_> = calls.iter().filter(|(path, _)| *path == finish).collect();
    assert_eq!(finishes.len(), 1);
    assert_eq!(
        finishes[0].1,
        serde_json::json!({"outcome":"lost","run_ms":0})
    );
    let position = |wanted: &str, nth: usize| {
        calls
            .iter()
            .enumerate()
            .filter(|(_, (path, _))| path == wanted)
            .nth(nth)
            .unwrap()
            .0
    };
    assert!(position(&finish, 0) < position("/v1/leases", 1));
    let rebooked = &calls[position("/v1/leases", 1)].1;
    assert_eq!(rebooked["queue_key"], id.to_string());
    assert_ne!(rebooked["job_id"], id.to_string());
    assert_eq!(boat.runs.load(Ordering::SeqCst), 2);
    motor.close().await;
}

#[tokio::test]
async fn cancel_during_a_boat_upload_reports_cancelled_to_the_caller_and_the_broker() {
    let boat = Boat::new(0, false).await;
    boat.cut_uploads.store(1, Ordering::SeqCst);
    // The host never reads the bundle, so the cancel arrives mid-upload.
    boat.upload_gate.send_replace(false);
    let (scratch, repo) = large_repo();
    let motor = open(boat.config.clone(), &scratch);
    let mut stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    until_accepted(&mut stream).await;
    stream.cancel().unwrap();
    let records = collect(&mut stream).await;
    assert_cancelled(&motor, id, terminal(&records), Some(CUT_DETAIL)).await;
    drop(stream);
    motor.close().await;

    let history = crate::storage::history::tests::records(&scratch.0.join("state"));
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(
        history[0]["outcome"],
        serde_json::json!({"type":"cancelled"})
    );
    let calls = boat.requests.lock().unwrap().clone();
    let finishes: Vec<_> = calls
        .iter()
        .filter(|(path, _)| path.ends_with("/finish"))
        .collect();
    assert_eq!(finishes.len(), 1);
    assert_eq!(finishes[0].0, format!("/v1/leases/{id}/finish"));
    assert_eq!(
        finishes[0].1,
        serde_json::json!({"outcome":"cancelled","run_ms":0})
    );
    let leases = calls.iter().filter(|(path, _)| path == "/v1/leases");
    assert_eq!(leases.count(), 1);
    assert_eq!(boat.runs.load(Ordering::SeqCst), 1);
}
