use super::pinned_routing_tests::{terminal_without_more_time, until, HeldClock};
use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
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
async fn broker_placement_hides_native_host_names_but_preserves_linux() {
    const HOST: &str = "named-test-host";
    const VM: &str = "test-vm";
    const PRINCIPAL: &str = "reserved:aft";

    let h = Harness::with_host(Behavior::CompleteRun, HOST).await;
    let (scratch, repo) = committed_repo();
    let root = scratch.0.join("state");
    let open = || test_motor(h.config(), &root, Arc::new(NoSsh(AtomicUsize::new(0)))).unwrap();
    let mut motor = open();
    for (platform, key, host, status_label, usage_label) in [
        (
            Platform::Linux,
            "placement-linux",
            Some(HOST),
            "first_party/named-test-host",
            HOST,
        ),
        (
            Platform::Macos,
            "placement-mac",
            None,
            "first_party",
            "first_party",
        ),
        (
            Platform::Windows,
            "placement-win",
            None,
            "first_party",
            "first_party",
        ),
    ] {
        let request = Harness::request(&repo)
            .with_platform(platform.clone())
            .with_progress(true)
            .with_submission_key(key);
        let stream = motor
            .submit_agent(request.clone(), None, PRINCIPAL)
            .await
            .unwrap();
        let id = stream.job_id;
        let records = crate::agent_route::agent_stream(stream, 0).await;
        let accepted = records
            .iter()
            .find_map(|r| match r {
                StreamRecord::Accepted(accepted) => Some(accepted),
                _ => None,
            })
            .expect("initial acceptance");
        let placement = cortexkit_exec_remote_types::Placement::new("first_party");
        let expected = host.map_or_else(
            || placement.clone(),
            |host| placement.clone().with_host(host),
        );
        assert_eq!(
            accepted.placement,
            Some(expected.clone()),
            "{platform:?} Accepted"
        );
        let Some(StreamRecord::Terminal(terminal)) = records.last() else {
            panic!("expected a terminal record");
        };
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
        assert_eq!(
            terminal.hosted(),
            Some(
                &cortexkit_exec_remote_types::HostedUsage::new(usage_label)
                    .with_billed_vcpu_ms(6001)
            )
        );
        let (state, hide_names) = motor.caller_hosted_state(id).unwrap();
        assert_eq!(state.placement.as_ref().unwrap().host, HOST);
        assert_eq!(state.placement.as_ref().unwrap().vm.as_deref(), Some(VM));
        let sidecar = crate::module::direct_hosted_value(&state, hide_names).unwrap();
        if host.is_none() {
            let json = serde_json::to_string(&records).unwrap();
            assert!(!json.contains(HOST) && !json.contains(VM), "{json}");
            let json = serde_json::to_string(&sidecar).unwrap();
            assert!(!json.contains(HOST) && !json.contains(VM), "{json}");
            assert_eq!(sidecar["billed_vcpu_ms"], 6001);
            // Model an acceptance saved by an older client before replaying the key.
            motor
                .storage
                .submission_accepted(
                    id,
                    accepted.clone().with_placement(placement.with_host(HOST)),
                )
                .unwrap();
        } else {
            // A Linux job shows its server. The record has only what the terminal
            // reads: the stored route also has the job's result and its lease.
            let stored = serde_json::to_value(&state).unwrap();
            assert_eq!(sidecar["placement"]["host"], HOST);
            assert_eq!(sidecar["placement"]["vm"], VM);
            assert_eq!(sidecar["billed_vcpu_ms"], 6001);
            for (member, value) in sidecar.as_object().unwrap() {
                let stored = stored.get(member).unwrap_or(&serde_json::Value::Null);
                assert_eq!(value, stored, "{member}");
                assert!(
                    [
                        "run_sent",
                        "placement",
                        "workspace_slot",
                        "max_runtime_s",
                        "billed_vcpu_ms",
                        "billing"
                    ]
                    .contains(&member.as_str()),
                    "{member} isn't for the terminal"
                );
            }
        }

        motor.close().await;
        motor = open();
        let subc_client_rs::HandlerOutcome::Response(bytes) =
            crate::module::status_reply(&motor, &serde_json::json!({"job_id": id}))
                .await
                .unwrap()
        else {
            panic!("expected status response");
        };
        let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["placement"], status_label);
        assert_eq!(status["terminal"]["hosted"]["placement"], usage_label);
        let replay = motor.submit_agent(request, None, PRINCIPAL).await.unwrap();
        assert_eq!(replay.job_id, id);
        let replay = crate::agent_route::agent_stream(replay, 0).await;
        assert!(
            matches!(&replay[0], StreamRecord::Accepted(a) if a.attached && a.placement == Some(expected))
        );
        if host.is_none() {
            let status = String::from_utf8(bytes).unwrap();
            assert!(!status.contains(HOST) && !status.contains(VM), "{status}");
            let replay = serde_json::to_string(&replay).unwrap();
            assert!(!replay.contains(HOST) && !replay.contains(VM), "{replay}");
        }
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 3);
    motor.close().await;
}

#[tokio::test]
async fn released_macos_admission_refusal_survives_reopen_without_reattach() {
    let h = Harness::new(Behavior::RefuseRun(
        "runner_draining",
        Some("runner is draining for maintenance"),
        Some(5000),
    ))
    .await;
    h.release_reply_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let root = scratch.0.join("state");
    let open = || test_motor(h.config(), &root, Arc::new(NoSsh(AtomicUsize::new(0)))).unwrap();
    let motor = open();
    let stream = motor
        .run_direct_hosted(request(&repo), None, Default::default())
        .unwrap();
    let id = stream.job_id;
    let release = format!("/v1/leases/{id}/release");
    until("the broker release request", || {
        h.requests.lock().unwrap().contains(&release)
    })
    .await;
    let job = motor.storage.job(id).unwrap();
    assert!(job.local_terminal.is_none());
    let hosted = job.hosted_route().unwrap();
    assert!(hosted.run_sent());
    assert!(!hosted.finish_done);
    assert!(hosted.terminal.is_none());

    let mut stopped = motor.hosted_result_stopped_for_test(id);
    h.release_reply_gate.send_replace(true);
    let refusal = terminal(stream).await;
    assert_eq!(
        refusal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerDraining,
        }
    );
    assert_eq!(refusal.ran, Some(Ran::None));
    assert_eq!(refusal.retry_after_ms, Some(5000));
    assert_eq!(
        refusal.refusal_detail.as_deref(),
        Some("runner is draining for maintenance")
    );

    let check_stored = |motor: &Motor| {
        let job = motor.storage.job(id).unwrap();
        assert_eq!(job.local_terminal.as_ref(), Some(&refusal));
        assert!(job.hosted_complete());
        let hosted = job.hosted_route().unwrap();
        assert!(hosted.run_sent());
        assert!(hosted.finish_done);
        assert_eq!(hosted.terminal.as_ref(), Some(&refusal));
        assert_eq!(hosted.billing, crate::BillingStatus::Unavailable);
        assert_eq!(hosted.billed_vcpu_ms, None);
    };
    check_stored(&motor);
    stopped.wait_for(|done| *done).await.unwrap();
    motor.close().await;

    let motor = open();
    check_stored(&motor);
    let status = motor.job_status(id).await.unwrap();
    assert_eq!(status.state, "terminal");
    assert_eq!(status.terminal.as_ref(), Some(&refusal));
    let attached = motor.attach(AttachRequest::new(id, 0)).unwrap();
    assert_eq!(terminal(attached).await, refusal);
    motor.close().await;
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.requests.lock().unwrap().as_slice(),
        ["/v1/leases", &release]
    );
}

#[tokio::test]
async fn unconfirmed_release_does_not_publish_macos_admission_refusal_as_hosted_result() {
    for (http, code, finish_done) in [
        (409, "job_released", true),
        (503, "internal_failure", false),
    ] {
        let h = Harness::new(Behavior::RefuseRun("runner_draining", None, Some(5000))).await;
        h.release_replies
            .lock()
            .unwrap()
            .push_back((http, serde_json::json!({"error": code}), ""));
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        let id = Uuid::now_v7();
        motor.storage.create(id, 30, None, None, false).unwrap();
        let mut route = h.route.clone();
        route.hosted_test = true;
        motor.storage.hosted_route(id, route).unwrap();
        let path = repo.to_str().unwrap();
        let snapshots = Arc::new(
            Snapshots::build(&motor.config, path, path, &[], &scratch.0, id, None).unwrap(),
        );
        let (tx, mut rx) = mpsc::channel(32);
        let (_wake, wake) = watch::channel(false);
        // Drive Run without the background task that could reattach and change the stored result.
        assert!(!motor
            .run_snapshot(
                id,
                (request(&repo), crate::ReturnOptions::default()),
                Vec::new(),
                30,
                snapshots,
                &tx,
                wake,
            )
            .await
            .unwrap());
        let StreamRecord::Terminal(refusal) = rx.try_recv().unwrap().unwrap() else {
            panic!("expected a local runner refusal for release status {http}");
        };
        assert_eq!(
            refusal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerDraining,
            }
        );
        let job = motor.storage.job(id).unwrap();
        assert_eq!(job.local_terminal.as_ref(), Some(&refusal));
        assert!(!job.hosted_complete());
        let hosted = job.hosted_route().unwrap();
        assert!(hosted.run_sent());
        assert_eq!(hosted.finish_done, finish_done);
        assert!(hosted.terminal.is_none());
        motor.close().await;
    }
}

#[tokio::test]
async fn admission_refusal_keeps_the_result_recorded_before_the_release_shortcut_or_error() {
    for in_flight in [false, true] {
        let h = Harness::new(Behavior::RefuseFirstRun("runner_draining")).await;
        h.run_gate.send_replace(in_flight);
        h.release_reply_gate.send_replace(false);
        h.release_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error": "internal_failure"}),
            "",
        ));
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        let stream = motor
            .run_direct_hosted(request(&repo), None, Default::default())
            .unwrap();
        let id = stream.job_id;
        let release = format!("/v1/leases/{id}/release");
        if in_flight {
            until("the pending release request", || {
                h.requests.lock().unwrap().contains(&release)
            })
            .await;
        } else {
            until("the held Run reply", || h.runs.load(Ordering::SeqCst) == 1).await;
        }

        let result = TerminalRecord::new(id, Outcome::Exit { code: 23 }, 0, 0, 0);
        motor
            .storage
            .hosted_terminal_with_sequence(id, result.clone(), Some(0))
            .unwrap();
        motor
            .storage
            .hosted_update(id, |route| {
                route.finish_done = !in_flight;
                route.billing = crate::BillingStatus::Unavailable;
            })
            .unwrap();
        h.run_gate.send_replace(true);
        h.release_reply_gate.send_replace(true);

        assert_eq!(
            terminal(stream).await,
            result,
            "release pending: {in_flight}"
        );
        let job = motor.storage.job(id).unwrap();
        assert!(job.local_terminal.is_none());
        let route = job.hosted_route().unwrap();
        assert_eq!(route.terminal.as_ref(), Some(&result));
        assert_eq!(route.hosted_code, None);
        motor.close().await;
        let mut expected = vec!["/v1/leases"];
        if in_flight {
            expected.push(&release);
        }
        assert_eq!(h.requests.lock().unwrap().as_slice(), expected);
    }
}

#[tokio::test]
async fn native_runner_refusal_redacts_both_names_from_stream_and_status() {
    let h = Harness::with_host(
        Behavior::RefuseRun(
            "runner_draining",
            Some("maintenance on named-test-host/test-vm"),
            Some(25),
        ),
        "named-test-host",
    )
    .await;
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let stream = motor
        .run_direct_hosted(request(&repo), None, Default::default())
        .unwrap();
    let id = stream.job_id;
    let records = crate::agent_route::agent_stream(stream, 0).await;
    let Some(StreamRecord::Terminal(terminal)) = records.last() else {
        panic!("expected a terminal record");
    };
    assert_eq!(
        terminal.refusal_detail.as_deref(),
        Some("maintenance on ***/***")
    );
    assert_eq!(terminal.retry_after_ms, Some(25));
    let stored = motor.storage.job(id).unwrap().local_terminal.unwrap();
    assert_eq!(
        stored.refusal_detail.as_deref(),
        Some("maintenance on named-test-host/test-vm")
    );
    let subc_client_rs::HandlerOutcome::Response(bytes) =
        crate::module::status_reply(&motor, &serde_json::json!({"job_id": id}))
            .await
            .unwrap()
    else {
        panic!("expected status response");
    };
    let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        status["terminal"]["refusal_detail"],
        "maintenance on ***/***"
    );
    motor.close().await;
}

#[tokio::test]
async fn macos_runner_full_rebooks_the_same_submission_before_upload() {
    let h = Harness::new(Behavior::RefuseFirstRun("runner_full")).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let mut stream = motor.run(request(&repo).with_progress(true)).unwrap();
    let id = stream.job_id;
    let mut accepted = 0;
    let mut full_wait = false;
    loop {
        match next(&mut stream).await {
            StreamRecord::Accepted(record) => {
                assert_eq!(record.job_id, id);
                accepted += 1;
            }
            StreamRecord::Progress(record) => {
                full_wait |= record
                    .detail()
                    .is_some_and(|text| text.contains("the server is full"));
            }
            StreamRecord::Terminal(record) => {
                assert_eq!(record.outcome, Outcome::Exit { code: 23 });
                assert_eq!(record.job_id, id);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(accepted, 1);
    assert!(full_wait, "progress must name the full server");
    assert_rebooked(&h, id);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    drop(stream);
    motor.close().await;
}

fn draining(job_id: Uuid) -> motor_protocol::Refusal {
    motor_protocol::Refusal {
        job_id: Some(job_id),
        transfer_id: None,
        reason: RefusalReason::RunnerDraining,
        disk_full: None,
        detail: Some("runner is draining for maintenance".into()),
        retry_after_ms: Some(5_000),
    }
}

#[tokio::test(start_paused = true)]
async fn registered_runner_draining_rebooks_with_original_queue_and_capture() {
    let _clock = HeldClock::new();
    for platform in [Platform::Linux, Platform::Macos, Platform::Windows] {
        let h = Harness::new(Behavior::RefuseFirstAdmission(draining)).await;
        h.run_gate.send_replace(false);
        h.release_reply_gate.send_replace(false);
        let (scratch, repo) = committed_repo();
        let input = repo.join("source");
        std::fs::write(&input, "original submission\n").unwrap();
        let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
        let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
        let req = Harness::request(&repo)
            .with_platform(platform.clone())
            .with_queue_wait_limit_s(20)
            .with_submission_key("maintenance-rebook");
        let stream = motor.submit_agent(req, None, "test:drain").await.unwrap();
        let id = stream.job_id;
        let result = tokio::spawn(crate::agent_route::agent_stream(stream, 0));
        until("the first Run", || h.runs.load(Ordering::SeqCst) == 1).await;
        std::fs::write(&input, "changed after the first Run\n").unwrap();
        tokio::time::advance(Duration::from_secs(4)).await;
        let refused_at = tokio::time::Instant::now();
        h.run_gate.send_replace(true);
        let release = format!("/v1/leases/{id}/release");
        until("release of the first booking", || {
            h.requests.lock().unwrap().contains(&release)
        })
        .await;
        let state = motor.hosted_state(id).unwrap();
        assert_eq!(state.pending_releases, [id], "{platform:?}");
        assert_ne!(state.runner_id(id), id);
        assert!(!motor.storage.job(id).unwrap().submission.unwrap().run_sent);

        tokio::time::advance(Duration::from_millis(4_990)).await;
        assert_eq!(lease_requests(&h).len(), 1);
        tokio::time::advance(Duration::from_millis(20)).await;
        until("the replacement job to complete", || result.is_finished()).await;
        let records = result.await.unwrap();
        assert!(matches!(records.last(), Some(StreamRecord::Terminal(t))
            if t.job_id == id && t.outcome == Outcome::Exit { code: 23 }));
        let accepted: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                StreamRecord::Accepted(record) => Some(record.job_id),
                _ => None,
            })
            .collect();
        assert_eq!(accepted, [id]);
        assert_rebooked(&h, id);
        let bookings = lease_requests(&h);
        assert!(bookings.iter().all(|body| body.avoid_host.is_none()));
        assert!(h.lease_answers.lock().unwrap()[1].2 >= refused_at + Duration::from_secs(5));
        {
            let frames = h.frames.lock().unwrap();
            let runs: Vec<_> = frames
                .iter()
                .filter_map(|frame| match frame {
                    Frame::Run(run) => Some(run),
                    _ => None,
                })
                .collect();
            assert_eq!(runs[0].queue_wait_limit_s, 20);
            assert_eq!(runs[1].queue_wait_limit_s, 11);
            assert_eq!(runs[0].snapshot_commit, runs[1].snapshot_commit);
            assert_eq!(runs[0].tree_hash, runs[1].tree_hash);
            let captured = std::process::Command::new("git")
                .current_dir(&repo)
                .args(["show", &format!("{}:source", runs[1].snapshot_commit)])
                .output()
                .unwrap();
            assert!(captured.status.success(), "{captured:?}");
            assert_eq!(captured.stdout, b"original submission\n");
        }
        assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
        assert_eq!(motor.hosted_state(id).unwrap().pending_releases, [id]);
        h.release_reply_gate.send_replace(true);
        motor.close().await;
    }
}

fn assert_rebooked(h: &Harness, id: Uuid) {
    let bookings = lease_requests(h);
    assert_eq!(bookings.len(), 2);
    assert_eq!(bookings[0].job_id, id.to_string());
    assert_eq!(bookings[0].queue_key, Some(id.to_string()));
    assert_eq!(bookings[1].queue_key, bookings[0].queue_key);
    assert_ne!(bookings[1].job_id, bookings[0].job_id);
    let calls = h.requests.lock().unwrap();
    let release = calls
        .iter()
        .position(|p| p == &format!("/v1/leases/{id}/release"))
        .unwrap();
    let rebook = calls
        .iter()
        .enumerate()
        .filter(|(_, p)| *p == "/v1/leases")
        .nth(1)
        .unwrap()
        .0;
    assert!(release < rebook);
    drop(calls);
    let frames = h.frames.lock().unwrap();
    let runs: Vec<_> = frames
        .iter()
        .filter_map(|f| {
            if let Frame::Run(run) = f {
                Some(run.job_id.to_string())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        runs,
        [bookings[0].job_id.clone(), bookings[1].job_id.clone()]
    );
}

#[tokio::test]
async fn draining_without_matching_admission_proof_is_not_rebooked() {
    let cases: [(Behavior, Outcome); 4] = [
        (Behavior::DropRunAck, Outcome::Exit { code: 23 }),
        (
            Behavior::RefuseFirstAdmission(|_| draining(Uuid::nil())),
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerDraining,
            },
        ),
        (
            Behavior::RefuseFirstAdmission(|id| motor_protocol::Refusal {
                transfer_id: Some(Uuid::now_v7()),
                ..draining(id)
            }),
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerDraining,
            },
        ),
        (
            Behavior::RefuseFirstAdmission(|id| motor_protocol::Refusal {
                disk_full: Some(motor_protocol::RunnerDiskFull {
                    free_bytes: 3,
                    floor_bytes: 100,
                }),
                ..draining(id)
            }),
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerDiskFull,
            },
        ),
    ];
    for (behavior, outcome) in cases {
        let h = Harness::new(behavior).await;
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        let stream = motor.run(request(&repo)).unwrap();
        let id = stream.job_id;
        assert_eq!(terminal(stream).await.outcome, outcome);
        assert_eq!(lease_requests(&h).len(), 1);
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        if matches!(behavior, Behavior::DropRunAck) {
            assert!(h
                .requests
                .lock()
                .unwrap()
                .contains(&format!("/v1/leases/{id}/reattach")));
        }
        motor.close().await;
    }
}

#[tokio::test]
async fn drain_after_accepted_does_not_replace_the_admitted_job() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let mut stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    assert!(matches!(next(&mut stream).await, StreamRecord::Accepted(a) if a.job_id == id));
    h.after_run_gate
        .lock()
        .unwrap()
        .push(Frame::Refusal(draining(id)));
    h.run_gate.send_replace(true);
    assert_eq!(terminal(stream).await.outcome, Outcome::Exit { code: 23 });
    assert_eq!(lease_requests(&h).len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert!(!h
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|path| path.ends_with("/release")));
    motor.close().await;
}

#[tokio::test]
async fn overflow_admission_drain_remains_final() {
    let h = Harness::with_host(
        Behavior::RefuseFirstAdmission(draining),
        "boat:test-machine",
    )
    .await;
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    let result = terminal(stream).await;
    assert_eq!(
        result.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerDraining
        }
    );
    assert_eq!(result.retry_after_ms, Some(5_000));
    assert_eq!(lease_requests(&h).len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    {
        let calls = h.requests.lock().unwrap();
        assert!(calls.contains(&format!("/v1/leases/{id}/finish")));
        assert!(!calls.iter().any(|path| path.ends_with("/release")));
    }
    motor.close().await;
}

#[tokio::test]
async fn macos_other_run_refusal_remains_final() {
    let h = Harness::new(Behavior::RefuseFirstRun("request_rejected")).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh).unwrap();
    let result = terminal(motor.run(request(&repo)).unwrap()).await;
    assert_eq!(
        result.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RequestRejected
        }
    );
    assert_eq!(result.ran, Some(Ran::None));
    assert_eq!(lease_requests(&h).len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn macos_runner_full_cannot_rebook_after_queue_wait_expires() {
    let _clock = HeldClock::new();
    let h = Harness::new(Behavior::RefuseFirstRun("runner_full")).await;
    h.run_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh).unwrap();
    let stream = motor
        .run(request(&repo).with_queue_wait_limit_s(3))
        .unwrap();
    let id = stream.job_id;
    let result = tokio::spawn(records(stream));
    until("the first Run", || h.runs.load(Ordering::SeqCst) == 1).await;
    tokio::time::advance(Duration::from_secs(3)).await;
    h.run_gate.send_replace(true);
    let result = terminal_without_more_time(result).await;
    assert_eq!(result.job_id, id);
    assert_eq!(
        result.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::QueueWaitExceeded
        }
    );
    assert_eq!(result.ran, Some(Ran::None));
    assert!(result
        .refusal_detail()
        .unwrap()
        .contains("queue wait expired"));
    until("the refused lease to be released", || {
        h.requests
            .lock()
            .unwrap()
            .contains(&format!("/v1/leases/{id}/release"))
    })
    .await;
    assert_eq!(lease_requests(&h).len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn macos_runner_full_resumes_waiting_after_restart() {
    assert_resumes_waiting_after_restart(Behavior::RefuseFirstRun("runner_full")).await;
}

#[tokio::test(start_paused = true)]
async fn runner_draining_resumes_pending_release_and_queue_wait_after_restart() {
    assert_resumes_waiting_after_restart(Behavior::RefuseFirstAdmission(draining)).await;
}

async fn assert_resumes_waiting_after_restart(behavior: Behavior) {
    let _clock = HeldClock::new();
    let h = Harness::new(behavior).await;
    h.run_gate.send_replace(false);
    h.release_reply_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let root = scratch.0.join("state");
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &root, ssh.clone()).unwrap();
    let mut req = request(&repo).with_progress(true);
    req.submission_key = Some("macos-runner-full".into());
    let stream = motor
        .submit_agent(req.clone(), None, "test:macos")
        .await
        .unwrap();
    let id = stream.job_id;
    until("the first Run", || h.runs.load(Ordering::SeqCst) == 1).await;
    assert!(motor.storage.job(id).unwrap().submission.unwrap().run_sent);
    assert!(motor.hosted_state(id).unwrap().run_sent());
    h.run_gate.send_replace(true);
    until("the refused lease to be released", || {
        h.requests
            .lock()
            .unwrap()
            .contains(&format!("/v1/leases/{id}/release"))
    })
    .await;
    drop(stream);
    motor.close().await;

    assert_eq!(
        lease_requests(&h).len(),
        1,
        "restart before the next lease request"
    );
    let restarted = test_motor(h.config(), &root, ssh).unwrap();
    let state = restarted.hosted_state(id).unwrap();
    assert_eq!(
        state.run_delivery,
        crate::hosted::RunDelivery::RecoveredUnsent
    );
    assert!(state.runner_full_rebook);
    assert_eq!(state.pending_releases, [id]);
    assert!(
        !restarted
            .storage
            .job(id)
            .unwrap()
            .submission
            .unwrap()
            .run_sent
    );
    h.release_reply_gate.send_replace(true);
    restarted.resume_finishes().await;
    until("the restarted placement wait", || {
        restarted
            .hosted_lease_wait_status(id, restarted.storage.job(id).as_ref())
            .and_then(|(status, _)| status.waiting_on)
            .is_some_and(|text| text.contains("the server is full"))
    })
    .await;
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(lease_requests(&h).len(), 1);
    let reattached = tokio::spawn(async move {
        let stream = restarted
            .submit_agent(req, None, "test:macos")
            .await
            .unwrap();
        assert_eq!(stream.job_id, id);
        let result = records(stream).await;
        restarted.close().await;
        result
    });
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(
        terminal_without_more_time(reattached).await.outcome,
        Outcome::Exit { code: 23 }
    );
    assert_rebooked(&h, id);
}

#[tokio::test(start_paused = true)]
async fn cancellation_interrupts_the_runner_draining_delay() {
    let _clock = HeldClock::new();
    let h = Harness::new(Behavior::RefuseFirstAdmission(draining)).await;
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    until("the drain retry wait", || {
        motor
            .hosted_lease_wait_status(id, motor.storage.job(id).as_ref())
            .is_some()
            && motor.hosted_state(id).unwrap().runner_id(id) != id
    })
    .await;
    let replacement = motor.hosted_state(id).unwrap().runner_id(id);
    stream.cancel().unwrap();
    let result = terminal_without_more_time(tokio::spawn(records(stream))).await;
    assert_eq!(result.outcome, Outcome::Cancelled);
    assert_eq!(result.ran, Some(Ran::None));
    assert_eq!(result.job_id, id);
    motor.wait_hosted_cleanup(id).await;
    assert_eq!(lease_requests(&h).len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    {
        let requests = h.requests.lock().unwrap();
        assert!(requests.contains(&format!("/v1/leases/{id}/release")));
        assert!(!requests.contains(&format!("/v1/leases/{replacement}/release")));
    }
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn runner_draining_does_not_restart_the_budget() {
    let _clock = HeldClock::new();
    for spent in [4, 7] {
        let h = Harness::new(Behavior::RefuseFirstAdmission(draining)).await;
        h.run_gate.send_replace(false);
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        let stream = motor
            .run(request(&repo).with_queue_wait_limit_s(7))
            .unwrap();
        let id = stream.job_id;
        let result = tokio::spawn(records(stream));
        until("the first Run", || h.runs.load(Ordering::SeqCst) == 1).await;
        tokio::time::advance(Duration::from_secs(spent)).await;
        h.run_gate.send_replace(true);
        until("release of the first booking", || {
            h.requests
                .lock()
                .unwrap()
                .contains(&format!("/v1/leases/{id}/release"))
        })
        .await;
        let reason = if spent == 7 {
            assert_eq!(motor.hosted_state(id).unwrap().runner_id(id), id);
            RefusalReason::RunnerDraining
        } else {
            assert_ne!(motor.hosted_state(id).unwrap().runner_id(id), id);
            tokio::time::advance(Duration::from_secs(7 - spent)).await;
            RefusalReason::QueueWaitExceeded
        };
        let result = terminal_without_more_time(result).await;
        assert_eq!(result.job_id, id);
        assert_eq!(result.ran, Some(Ran::None));
        assert_eq!(result.outcome, Outcome::RefusedBeforeStart { reason });
        if spent == 7 {
            assert_eq!(result.retry_after_ms, Some(5_000));
        } else {
            assert!(result
                .refusal_detail()
                .unwrap()
                .contains("queue wait expired"));
        }
        assert_eq!(lease_requests(&h).len(), 1);
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        motor.close().await;
    }
}

#[tokio::test]
async fn runner_draining_rebook_requires_a_nonzero_wait() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, _) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    for (wait, eligible) in [(0, false), (1, true)] {
        let id = Uuid::now_v7();
        motor.storage.create(id, wait, None, None, false).unwrap();
        motor.storage.hosted_route(id, h.route.clone()).unwrap();
        assert_eq!(
            motor.can_rebook_after_draining(id, Some(QueueBudget::new(wait, 0))),
            eligible
        );
    }
    motor.close().await;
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
        // The VM's size is fixed, so a larger vCPU request still runs on it.
        (Some(8), None, 600),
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
    assert_eq!(h.runs.load(Ordering::SeqCst), 4);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[tokio::test]
async fn macos_broker_refuses_invalid_size_timeout_and_path_before_contact() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut config = h.config();
    config.memory_sizes = true;
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    let mut no_timeout = request(&repo);
    no_timeout.timeout = None;
    let mut forbidden_path = request(&repo);
    forbidden_path.cwd = "/outside-hosted-roots".into();
    for (req, field, limit) in [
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
async fn vm_network_refusal_names_no_setting_because_none_helps() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh).unwrap();
    for platform in [Platform::Macos, Platform::Windows] {
        let request = Harness::request(&repo)
            .with_platform(platform)
            .with_network(motor_protocol::Network::Outbound);
        let refused = terminal(motor.run(request).unwrap()).await;
        assert_eq!(
            refused.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::NetworkUnsupported
            }
        );
        assert_eq!(
            refused.refusal_detail(),
            Some(
                "hosted_request_rejected: outbound network for remote jobs is not available yet; \
                 run without net"
            )
        );
    }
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
        (None, Some(8193), 9216),
        (None, Some(12288), 12288),
        (Some(4), Some(16384), 16384),
        // The VM's size is fixed, so a larger vCPU request still runs on it.
        (Some(8), None, 8192),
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
    assert_eq!(h.runs.load(Ordering::SeqCst), 7);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn windows_broker_capacity_expiry_is_queue_wait_exceeded() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back((
        503,
        serde_json::json!({"error":"no_capacity"}),
        "4",
    ));
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let request = Harness::request(&repo)
        .with_platform(Platform::Windows)
        .with_queue_wait_limit_s(1);
    let result = tokio::spawn(records(motor.run(request).unwrap()));
    until("the broker retry wait", || {
        waits.text().contains("hosted broker retry wait")
    })
    .await;
    assert!(!result.is_finished());
    tokio::time::advance(Duration::from_secs(1)).await;

    let terminal = terminal_without_more_time(result).await;
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::QueueWaitExceeded
        }
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(terminal.retry_after_ms(), Some(4_000));
    assert_eq!(
        terminal.refusal_detail(),
        Some("hosted_capacity; queue wait expired; final_cause=hosted_capacity; last_response=hosted_capacity")
    );
    let bookings = lease_requests(&h);
    assert_eq!(bookings.len(), 1);
    assert_eq!(bookings[0].platform, "windows-x64");
    assert_eq!(bookings[0].allow_spill, Some(false));
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn native_waits_name_the_brokers_queue_until_an_answer_leaves_it_out() {
    let _clock = HeldClock::new();
    const RESERVED: &str =
        "; 5 builds ahead; the server is reserved, until 1 Jan 05:40 UTC at the latest";
    let no_capacity = |queue: Option<serde_json::Value>| {
        let mut body = serde_json::json!({"error":"no_capacity", "can_go_first":true});
        if let Some(queue) = queue {
            body["queue"] = queue;
        }
        (503, body, "30")
    };
    // 2100-01-01 05:40 UTC, so the end is never past and never today.
    let reserved = serde_json::json!({"ahead":5, "reserved_until_ms":4_102_465_200_000_u64});
    for (platform, server) in [
        (Platform::Macos, "a free macOS server"),
        (Platform::Windows, "a free Windows server"),
        (Platform::Linux, "a free Linux server"),
    ] {
        let linux = platform == Platform::Linux;
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        h.lease_replies.lock().unwrap().extend([
            no_capacity(Some(reserved.clone())),
            no_capacity(Some(reserved.clone())),
            no_capacity(None),
            no_capacity(Some(serde_json::json!({"ahead":0}))),
            (
                202,
                serde_json::json!({"status":"provisioning", "retry_after_ms":30_000}),
                "30",
            ),
        ]);
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        let mut stream = motor
            .run(
                Harness::request(&repo)
                    .with_platform(platform)
                    .with_progress(true),
            )
            .unwrap();
        let id = stream.job_id;
        let full = " (the broker has no free capacity)";
        for (index, (status, progress)) in [
            (format!("{full}{RESERVED}"), RESERVED),
            (format!("{full}{RESERVED}"), RESERVED),
            (full.to_owned(), ""),
            (format!("{full}; next in line"), "; next in line"),
            (String::new(), ""),
        ]
        .into_iter()
        .enumerate()
        {
            until("the parsed broker answer", || {
                waits.text().matches("hosted broker retry wait").count() == index + 1
            })
            .await;
            // A Linux job's texts ignore the queue.
            let (status, progress) = if linux {
                (full, "")
            } else {
                (status.as_str(), progress)
            };
            assert_eq!(
                motor.job_status(id).await.unwrap().waiting_on,
                Some(format!("{server}{status}")),
                "answer {index}"
            );
            // The next timed record follows within ten seconds of the answer.
            while stream.records.try_recv().is_ok() {}
            tokio::time::advance(Duration::from_secs(10)).await;
            let mut details = Vec::new();
            until("a progress record", || {
                while let Ok(record) = stream.records.try_recv() {
                    if let StreamRecord::Progress(record) = record.unwrap() {
                        assert_eq!(record.jobs_ahead(), None);
                        details.extend(record.detail().map(str::to_owned));
                    }
                }
                !details.is_empty()
            })
            .await;
            let vcpus = if linux { 2 } else { 4 };
            let detail = details.pop().unwrap();
            assert!(
                detail.starts_with(&format!("waiting for a host with room for {vcpus} vCPUs")),
                "{detail}"
            );
            assert!(!linux || !detail.contains("ahead"), "{detail}");
            assert_eq!(
                detail.split_once("; ").map(|(_, hint)| hint),
                progress.strip_prefix("; "),
                "answer {index}: {detail}"
            );
            tokio::time::advance(Duration::from_secs(20)).await;
        }
        assert_eq!(
            terminal_without_more_time(tokio::spawn(records(stream)))
                .await
                .outcome,
            Outcome::Exit { code: 23 }
        );
        motor.close().await;
    }
}

#[tokio::test(start_paused = true)]
async fn native_waits_name_the_projects_first_build_and_offer_to_go_first() {
    let _clock = HeldClock::new();
    let first = "01a29e4b-4fa9-7000-8000-000000000001";
    for (platform, server) in [
        (Platform::Macos, "a free macOS server"),
        (Platform::Windows, "a free Windows server"),
    ] {
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        let may_go_first = serde_json::json!({
            "error":"no_capacity", "queue":{"ahead":3}, "can_go_first":true,
        });
        h.lease_replies.lock().unwrap().extend([
            (
                503,
                serde_json::json!({
                    "error":"no_capacity", "reason":"project_first", "first_job_id":first,
                    "queue":{"ahead":3},
                }),
                "30",
            ),
            (503, may_go_first.clone(), "30"),
            (503, may_go_first.clone(), "30"),
            (503, may_go_first.clone(), "30"),
            // Asked for two minutes after the first request.
            (503, may_go_first, "30"),
        ]);
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        let mut stream = motor
            .run(
                Harness::request(&repo)
                    .with_platform(platform)
                    .with_progress(true),
            )
            .unwrap();
        let id = stream.job_id;
        let advice = format!(
            "ck motor first {} puts it before this project's other waiting builds",
            &id.to_string()[..13]
        );
        let plain = format!("{server} (the broker has no free capacity); 3 builds ahead");
        for answer in 1..=5 {
            until("the parsed broker answer", || {
                waits.text().matches("hosted broker retry wait").count() == answer
            })
            .await;
            let expected = match answer {
                1 => "another build of this project goes first: 01a29e4b-4fa9; 3 builds ahead"
                    .to_owned(),
                5 => format!("{plain}; {advice}"),
                _ => plain.clone(),
            };
            assert_eq!(
                motor.job_status(id).await.unwrap().waiting_on,
                Some(expected),
                "answer {answer}"
            );
            if answer < 5 {
                tokio::time::advance(Duration::from_secs(30)).await;
            }
        }
        let line = format!("waiting for a server; {advice}");
        until("the advice in a progress record", || {
            while let Ok(record) = stream.records.try_recv() {
                if let StreamRecord::Progress(record) = record.unwrap() {
                    if record.detail() == Some(line.as_str()) {
                        return true;
                    }
                }
            }
            false
        })
        .await;
        drop(stream);
        motor.close().await;
    }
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
    for (request, expected) in [(
        request.with_memory_mib(16385),
        &["memory_mib", "at most 16384 MiB"][..],
    )] {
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
