use super::*;
use crate::hosted::{
    boat_tests::committed_repo,
    tests::harness::{Behavior, Harness, NoSsh, SETTLED_EXIT_CODE},
};
use crate::hosted_salt::tests::motor as test_motor;
use motor_lease::LeaseRequest;
use std::sync::atomic::{AtomicUsize, Ordering};

fn request(repo: &Path) -> RunRequest {
    Harness::request(repo).with_platform(Platform::Macos)
}

fn lease_requests(harness: &Harness) -> Vec<LeaseRequest> {
    harness
        .lease_bodies
        .lock()
        .unwrap()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect()
}

async fn next(stream: &mut JobStream) -> StreamRecord {
    tokio::time::timeout(Duration::from_secs(30), stream.records.recv())
        .await
        .expect("timed out waiting for a record")
        .expect("stream closed before terminal")
        .unwrap()
}

async fn terminal(mut stream: JobStream) -> TerminalRecord {
    loop {
        if let StreamRecord::Terminal(record) = next(&mut stream).await {
            assert_eq!(stream.job_id, record.job_id);
            return record;
        }
    }
}

#[tokio::test]
async fn macos_broker_rounds_up_lease_claims_and_run_weight() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut config = h.config();
    config.memory_sizes = true;
    config.network_routing = true;
    config.linux_jobs_online_by_default = true;
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    for (weight, memory, timeout) in [
        (None, None, 10),
        (Some(2), Some(4096), 600),
        (Some(4), Some(6144), 21600),
    ] {
        let mut req = request(&repo).with_timeout(timeout).with_progress(true);
        req.weight_hint = weight;
        req.memory_mib = memory;
        let mut stream = motor.run(req).unwrap();
        let id = stream.job_id;
        assert!(
            matches!(next(&mut stream).await, StreamRecord::Progress(p) if p.job_id() == Some(id))
        );
        loop {
            match next(&mut stream).await {
                StreamRecord::Accepted(a) => {
                    assert_eq!(a.platform, Some(Platform::Macos));
                    assert_eq!(a.network, None);
                    break;
                }
                StreamRecord::Progress(_) => {}
                other => panic!("expected macOS acceptance, got {other:?}"),
            }
        }
        assert_eq!(terminal(stream).await.outcome, Outcome::Exit { code: 23 });
        let bookings = lease_requests(&h);
        let booking = bookings.last().unwrap();
        assert_eq!(booking.job_id, id.to_string());
        assert_eq!(booking.platform, "macos-arm64");
        assert_eq!(booking.vcpus, 4);
        assert_eq!(booking.mem_mib, Some(6144));
        assert_eq!(booking.timeout_s, timeout);
        assert_eq!(booking.allow_spill, Some(false));
        assert!(!booking.net);
        let claims = h.run_claims.lock().unwrap();
        assert_eq!(claims.len(), bookings.len());
        let claim = claims.last().unwrap();
        assert_eq!(claim.jti, booking.job_id);
        assert_eq!(claim.platform, booking.platform);
        assert_eq!(claim.vcpus, 4);
        assert_eq!(claim.mem_mib, 6144);
        let frames = h.frames.lock().unwrap();
        assert!(frames.iter().any(|frame| matches!(frame, Frame::Run(run)
            if run.job_id == id && run.platform == Some(Platform::Macos) && run.weight_hint == Some(4))));
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 3);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test]
async fn macos_broker_refuses_invalid_size_timeout_and_path_before_contact() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut config = h.config();
    config.memory_sizes = true;
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    let mut too_many_cpus = request(&repo);
    too_many_cpus.weight_hint = Some(5);
    let mut no_timeout = request(&repo);
    no_timeout.timeout = None;
    let mut forbidden_path = request(&repo);
    forbidden_path.cwd = "/outside-hosted-roots".into();
    for (req, field, limit) in [
        (too_many_cpus, "vcpus", "4"),
        (request(&repo).with_memory_mib(6145), "memory_mib", "6144"),
        (no_timeout, "timeout_s", "10..=21600"),
        (request(&repo).with_timeout(9), "timeout_s", "10..=21600"),
        (
            request(&repo).with_timeout(21601),
            "timeout_s",
            "10..=21600",
        ),
        (forbidden_path, "cwd", "hosted_path_outside_roots"),
    ] {
        let record = terminal(motor.run(req).unwrap()).await;
        assert_eq!(
            record.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        );
        assert_eq!(record.ran, Some(motor_protocol::Ran::None));
        let detail = record.refusal_detail().unwrap();
        assert!(detail.contains(field) && detail.contains(limit), "{detail}");
    }
    assert!(lease_requests(&h).is_empty());
    assert!(h.frames.lock().unwrap().is_empty());
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test]
async fn macos_broker_platform_refusal_keeps_reason_and_sizes_without_fallback() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back((
        400,
        serde_json::json!({"error":"platform_unsupported", "reason":"account_not_listed",
            "max_vcpus":2, "max_mem_mib":4096}),
        "",
    ));
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let refused = terminal(motor.run(request(&repo)).unwrap()).await;
    assert_eq!(
        refused.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::PlatformUnsupported
        }
    );
    assert_eq!(refused.ran, Some(motor_protocol::Ran::None));
    let detail = refused.refusal_detail().unwrap();
    for field in [
        "hosted_platform_unsupported",
        "account_not_listed",
        "max_vcpus=2",
        "max_mem_mib=4096",
    ] {
        assert!(detail.contains(field), "{detail}");
    }
    let bookings = lease_requests(&h);
    assert_eq!(
        bookings.len(),
        1,
        "the broker's limits must not trigger a smaller retry"
    );
    assert_eq!(bookings[0].allow_spill, Some(false));
    assert!(
        h.frames.lock().unwrap().is_empty(),
        "a refused lease must not upload"
    );
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test]
async fn windows_broker_rounds_up_lease_claims_and_run_weight() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut config = h.config();
    config.memory_sizes = true;
    config.network_routing = true;
    config.linux_jobs_online_by_default = true;
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    for (weight, memory, expected_mib) in [
        (None, None, 8192),
        (Some(2), Some(4096), 8192),
        (Some(4), Some(8192), 8192),
        (None, Some(8193), 16384),
        (Some(4), Some(16384), 16384),
    ] {
        let mut req = Harness::request(&repo).with_platform(Platform::Windows);
        req.weight_hint = weight;
        req.memory_mib = memory;
        let mut stream = motor.run(req).unwrap();
        let id = stream.job_id;
        assert!(matches!(next(&mut stream).await, StreamRecord::Accepted(a)
            if a.job_id == id && a.platform == Some(Platform::Windows) && a.network.is_none()));
        assert_eq!(terminal(stream).await.outcome, Outcome::Exit { code: 23 });

        let bookings = lease_requests(&h);
        let booking = bookings.last().unwrap();
        assert_eq!(booking.job_id, id.to_string());
        assert_eq!(booking.platform, "windows-x64");
        assert_eq!(booking.vcpus, 4);
        assert_eq!(booking.mem_mib, Some(expected_mib));
        assert_eq!(booking.allow_spill, Some(false));
        assert!(booking.placement.is_none());
        assert!(!booking.net);
        let claims = h.run_claims.lock().unwrap();
        let claim = claims.last().unwrap();
        assert_eq!(claim.jti, booking.job_id);
        assert_eq!(claim.platform, booking.platform);
        assert_eq!(claim.vcpus, 4);
        assert_eq!(claim.mem_mib, expected_mib);
        let frames = h.frames.lock().unwrap();
        assert!(frames.iter().any(|frame| matches!(frame, Frame::Run(run)
            if run.job_id == id && run.platform == Some(Platform::Windows) && run.weight_hint == Some(4))));
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 5);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test]
async fn windows_broker_refuses_oversized_jobs_before_contact() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut config = h.config();
    config.memory_sizes = true;
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    let request = Harness::request(&repo).with_platform(Platform::Windows);
    for (request, expected) in [
        (request.clone().with_weight_hint(5), &["vcpus", "4"][..]),
        (
            request.with_memory_mib(16385),
            &["memory_mib", "8192", "16384"][..],
        ),
    ] {
        let refused = terminal(motor.run(request).unwrap()).await;
        assert_eq!(
            refused.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        );
        assert_eq!(refused.ran, Some(Ran::None));
        let detail = refused.refusal_detail().unwrap();
        for field in expected {
            assert!(detail.contains(field), "missing {field}: {detail}");
        }
    }
    assert!(lease_requests(&h).is_empty());
    assert!(h.frames.lock().unwrap().is_empty());
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test]
async fn windows_broker_refusals_keep_reason_and_sizes_without_fallback() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut config = h.config();
    config.memory_sizes = true;
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    for (status, broker_error, broker_reason, reason, limits) in [
        (
            400,
            "platform_unsupported",
            "account_not_listed",
            RefusalReason::PlatformUnsupported,
            &["max_vcpus=4", "max_mem_mib=8192"][..],
        ),
        (
            422,
            "no_host_fits",
            "memory_ceiling",
            RefusalReason::RequestRejected,
            &["4 vCPUs", "8 GiB memory"][..],
        ),
    ] {
        let before = lease_requests(&h).len();
        h.lease_replies.lock().unwrap().push_back((
            status,
            serde_json::json!({
                "error": broker_error,
                "reason": broker_reason,
                "max_vcpus": 4,
                "max_mem_mib": 8192,
            }),
            "",
        ));
        let request = Harness::request(&repo)
            .with_platform(Platform::Windows)
            .with_memory_mib(16384);
        let refused = terminal(motor.run(request).unwrap()).await;
        assert_eq!(refused.outcome, Outcome::RefusedBeforeStart { reason });
        assert_eq!(refused.ran, Some(Ran::None));
        let detail = refused.refusal_detail().unwrap();
        assert!(
            detail.contains(broker_error) && detail.contains(broker_reason),
            "{detail}"
        );
        for limit in limits {
            assert!(detail.contains(limit), "missing {limit}: {detail}");
        }
        let bookings = lease_requests(&h);
        assert_eq!(
            bookings.len(),
            before + 1,
            "must not retry a smaller request"
        );
        assert_eq!(bookings[before].platform, "windows-x64");
        assert_eq!(bookings[before].mem_mib, Some(16384));
        assert_eq!(bookings[before].allow_spill, Some(false));
        assert!(bookings[before].placement.is_none());
    }
    assert!(
        h.frames.lock().unwrap().is_empty(),
        "a refused lease must not upload"
    );
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

fn assert_same_hosted_job(h: &Harness, id: Uuid) {
    assert_eq!(
        lease_requests(h).len(),
        1,
        "reattach must not request another Run lease"
    );
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert!(h
        .requests
        .lock()
        .unwrap()
        .contains(&format!("/v1/leases/{id}/reattach")));
    let frames = h.frames.lock().unwrap();
    assert!(frames.iter().all(|frame| match frame {
        Frame::Run(run) => run.job_id == id,
        Frame::Attach(attach) => attach.job_id == id,
        Frame::Cancel(cancel) => cancel.job_id == id,
        _ => true,
    }));
}

#[tokio::test]
async fn macos_broker_reattaches_after_a_dropped_connection() {
    assert_reattach_after_drop(Platform::Macos).await;
}

#[tokio::test]
async fn windows_broker_reattaches_after_a_dropped_connection() {
    assert_reattach_after_drop(Platform::Windows).await;
}

async fn assert_reattach_after_drop(platform: Platform) {
    let h = Harness::new(Behavior::SettleThenDrop).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let stream = motor
        .run(Harness::request(&repo).with_platform(platform))
        .unwrap();
    let id = stream.job_id;
    assert_eq!(
        terminal(stream).await.outcome,
        Outcome::Exit {
            code: SETTLED_EXIT_CODE
        }
    );
    assert_same_hosted_job(&h, id);
    assert!(h
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, Frame::Attach(attach) if attach.from_seq > 0)));
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test]
async fn macos_broker_resumes_the_admitted_job_after_module_restart() {
    assert_resume_after_restart(Platform::Macos).await;
}

#[tokio::test]
async fn windows_broker_resumes_the_admitted_job_after_module_restart() {
    assert_resume_after_restart(Platform::Windows).await;
}

async fn assert_resume_after_restart(platform: Platform) {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let root = scratch.0.join("state");
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &root, ssh.clone()).unwrap();
    let mut stream = motor
        .run(Harness::request(&repo).with_platform(platform))
        .unwrap();
    let id = stream.job_id;
    assert!(matches!(next(&mut stream).await, StreamRecord::Accepted(a) if a.job_id == id));
    drop(stream);
    motor.close().await;
    assert!(!h
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|path| path.ends_with("/reattach")));
    let restarted = test_motor(h.config(), &root, ssh.clone()).unwrap();
    restarted.resume_finishes().await;
    let stream = restarted.attach(AttachRequest::new(id, 0)).unwrap();
    assert_eq!(terminal(stream).await.outcome, Outcome::Exit { code: 23 });
    h.run_gate.send_replace(true);
    assert_same_hosted_job(&h, id);
    assert!(h
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, Frame::Attach(_))));
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    restarted.close().await;
}

#[tokio::test]
async fn macos_broker_cancel_reattaches_to_the_detached_job() {
    assert_detached_cancel_reattaches(Platform::Macos).await;
}

#[tokio::test]
async fn windows_broker_cancel_reattaches_to_the_detached_job() {
    assert_detached_cancel_reattaches(Platform::Windows).await;
}

async fn assert_detached_cancel_reattaches(platform: Platform) {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let root = scratch.0.join("state");
    let motor = test_motor(h.config(), &root, ssh.clone()).unwrap();
    let mut stream = motor
        .run(Harness::request(&repo).with_platform(platform))
        .unwrap();
    let id = stream.job_id;
    assert!(matches!(next(&mut stream).await, StreamRecord::Accepted(a) if a.job_id == id));
    drop(stream);
    motor.close().await;

    // A live owner can cancel over its existing relay. Reopen without starting
    // a follower so cancellation has to find the broker's original job.
    let motor = test_motor(h.config(), &root, ssh.clone()).unwrap();
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    super::pinned_routing_tests::until("host acknowledgement of cancellation", || {
        !motor.pending(id)
    })
    .await;
    assert_same_hosted_job(&h, id);
    assert!(h
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, Frame::Cancel(_))));
    h.run_gate.send_replace(true);
    terminal(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}
