use super::pinned_routing_tests::{
    control_placement, lease_bodies, request, DirectPeer, HeldClock,
};
use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
    tests::harness::{Behavior, Harness, NoSsh},
};
use crate::hosted_salt::tests::motor as test_motor;
use std::sync::atomic::{AtomicUsize, Ordering};

fn config(h: &Harness) -> Config {
    Config {
        network_routing: true,
        linux_jobs_online_by_default: false,
        ..h.config()
    }
}

#[tokio::test]
async fn an_early_refusal_is_local_before_its_first_stream_record() {
    let scratch = cortexkit_test_support::ScratchDir::new("local-refusal-followups");
    let peer = Arc::new(DirectPeer(AtomicUsize::new(0)));
    let mut motor = Motor::open(Config::default(), &scratch).unwrap();
    motor.set_connector(peer.clone());
    let stream = motor
        .refuse_before_start(
            RefusalReason::RequestRejected,
            Some("invalid_request".into()),
        )
        .unwrap();
    let id = stream.job_id;
    let status = motor.job_status(id).await.unwrap();
    assert_eq!(
        status.terminal.as_ref().unwrap().refusal_detail.as_deref(),
        Some("invalid_request")
    );
    assert_eq!(
        records(motor.attach(AttachRequest::new(id, 0)).unwrap())
            .await
            .1,
        status.terminal.unwrap()
    );
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    assert_eq!(
        records(stream).await.1.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RequestRejected
        }
    );
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test]
async fn fleet_linux_default_platform_jobs_allow_hosted_spill() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(DirectPeer(AtomicUsize::new(0)));
    let config = config(&h);
    let motor = test_motor(config, &scratch.0.join("state"), peer.clone()).unwrap();
    for (platform, timeout) in [(None, 10), (Some(Platform::Linux), 7200)] {
        let mut request = request(&repo);
        request.platform = platform;
        request.timeout = Some(timeout);
        let stream = motor
            .run_classified(request, (None, None), false, false, Default::default())
            .unwrap();
        let id = stream.job_id;
        let (_, terminal) = records(stream).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
        let state = motor.hosted_state(id).unwrap();
        assert!(state.fleet_routed && state.run_sent() && state.hosted_no_fallback);
        assert!(state.placement_wait_ms.is_some());
        let subc_client_rs::HandlerOutcome::Response(bytes) =
            crate::module::status_reply(&motor, &serde_json::json!({"job_id": id}))
                .await
                .unwrap()
        else {
            panic!("expected status response");
        };
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["placement"], "first_party/test-host");
        assert_eq!(value["placement_wait_ms"].as_u64(), state.placement_wait_ms);
        assert_eq!(value["runner_queue_wait_ms"], terminal.queue_wait_ms);
        assert!(!state.repository_routed && !state.fleet_no_spill);
        let restored: crate::HostedJobState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert!(restored.fleet_routed && restored.capacity_routed());
    }
    let bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies
            .iter()
            .map(|b| b["timeout_s"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [10, 7200]
    );
    for body in bodies {
        assert_eq!(body["platform"], "linux-x64");
        assert_eq!(body["allow_spill"], true);
        assert_eq!(body["avoid_host"], serde_json::Value::Null);
        assert_ne!(
            body["placement_hint"],
            serde_json::to_value(control_placement()).unwrap()
        );
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 2);
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_jobs_from_the_same_checkout_request_different_copies() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let broker = crate::hosted::test_http::Http::with_concurrent_reply(move |path, _| {
        let barrier = barrier.clone();
        async move {
            // Neither job can become terminal until the other sends its lease.
            if path == "/v1/leases" {
                tokio::time::timeout(Duration::from_secs(10), barrier.wait())
                    .await
                    .unwrap();
            }
            (401, br#"{"error":"auth"}"#.to_vec())
        }
    })
    .await;
    let (scratch, repo) = committed_repo();
    let mut config = config(&h);
    config.broker_url = Some(broker.url.clone());
    let peer = Arc::new(DirectPeer(AtomicUsize::new(0)));
    let motor = test_motor(config, &scratch.0.join("state"), peer.clone()).unwrap();
    let (first, second) = (
        motor.run(request(&repo)).unwrap(),
        motor.run(request(&repo)).unwrap(),
    );
    let ids = [first.job_id, second.job_id];
    let _ = tokio::join!(records(first), records(second));
    let slots = ids.map(|id| motor.hosted_state(id).unwrap().workspace_slot);
    assert!(
        matches!(slots, [None, Some(2)] | [Some(2), None]),
        "{slots:?}"
    );
    {
        let requests = broker.requests.lock().unwrap();
        let bodies: Vec<_> = requests
            .iter()
            .filter(|(path, _)| path == "/v1/leases")
            .map(|(_, body)| body)
            .collect();
        let [one, two] = bodies.as_slice() else {
            panic!("expected two lease requests, got {bodies:?}")
        };
        assert_ne!(one["workspace_key_hash"], two["workspace_key_hash"]);
        assert_eq!(one["repo_hash"], two["repo_hash"]);
    }
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

// These missing checkout paths check routing before snapshotting; executing /home checkouts needs a tenant VM test.
// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[tokio::test]
async fn home_and_users_requests_select_hosted_routes_without_direct_contact() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let scratch = crate::hosted::tests::harness::Scratch::new();
    let peer = Arc::new(DirectPeer(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
    for prefix in ["/Users", "/home"] {
        for mixed in [false, true] {
            for entry in ["run", "agent", "gate", "hosted"] {
                let root = format!("{prefix}/missing-{}/repo", Uuid::now_v7());
                let mut request = RunRequest::new(&root, &root, &root, "true")
                    .with_timeout(60)
                    .with_siblings(vec![format!("{prefix}/u/lib")]);
                if mixed {
                    request.siblings = vec!["/Users/u/lib".into(), "/home/u/lib".into()];
                }
                crate::hosted::validate(&request).unwrap();
                let stream = match entry {
                    "run" => motor.run(request),
                    "agent" => motor.run_agent(request, None, Default::default()),
                    "gate" => motor.run_direct_authorized(
                        request,
                        None,
                        Default::default(),
                        false,
                        false,
                        [7; 32],
                    ),
                    _ => motor.run_direct_hosted(request, None, Default::default()),
                }
                .unwrap();
                let id = stream.job_id;
                let (_, terminal) = records(stream).await;
                assert!(matches!(
                    terminal.outcome,
                    Outcome::RefusedBeforeStart { .. }
                ));
                let route = motor.hosted_state(id).unwrap();
                assert!(route.hosted_no_fallback);
                assert_eq!(route.hosted_test, entry == "hosted");
                assert_eq!(route.fleet_routed, entry != "hosted");
                assert_eq!(route.fleet_no_spill, entry == "gate");
                assert!(!route.repository_routed && !route.lease_attempted);
                assert!(motor.storage.job(id).unwrap().runner_instance.is_none());
            }
        }
    }
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
    assert!(h.requests.lock().unwrap().is_empty());
    assert!(h.frames.lock().unwrap().is_empty());
}

#[tokio::test]
async fn fleet_workspace_with_a_recorded_placement_leaves_affinity_to_the_broker() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let root = scratch.0.join("state");
    let motor = test_motor(config(&h), &root, ssh.clone()).unwrap();
    let stream = motor.run(request(&repo)).unwrap();
    let first_id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    let placement = motor.hosted_state(first_id).unwrap().placement.unwrap();
    motor.close().await;

    let restored = test_motor(config(&h), &root, ssh.clone()).unwrap();
    assert_eq!(
        restored.hosted_state(first_id).unwrap().placement,
        Some(placement)
    );
    let stream = restored.run(request(&repo)).unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    assert!(restored.hosted_state(id).unwrap().fleet_routed);
    let bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[0]["workspace_key_hash"],
        bodies[1]["workspace_key_hash"]
    );
    assert_eq!(bodies[1]["placement_hint"], serde_json::Value::Null);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn fleet_gate_takes_a_host_only_lease_and_sends_the_gate_mark() {
    // Time spent waiting for a server would come off the limit that Run carries.
    let _clock = HeldClock::new();
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(DirectPeer(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
    let mut request = request(&repo);
    // A direct run's explicit `--queue-wait` is its budget, as for any job.
    request.queue_wait_limit_s = Some(5400);
    let stream = motor
        .run_direct_authorized(request, None, Default::default(), false, false, [7; 32])
        .unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    let route = motor.hosted_state(id).unwrap();
    assert!(route.fleet_routed && route.fleet_no_spill && route.run_sent());
    let job = motor.storage.job(id).unwrap();
    assert!(job.gate_job);
    assert_eq!(job.queue_wait_limit_s, 5400);
    let leases = lease_bodies(&h);
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0]["allow_spill"], false);
    assert!(leases[0].get("gate_job").is_none());
    assert!(h
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| { matches!(frame, Frame::Run(run) if run.job_id == id && run.gate_job && run.queue_wait_limit_s == 5400) }));
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fleet_gate_allow_spill_keeps_gate_priority_and_respects_network_veto() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(DirectPeer(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
    for (allow_spill, network) in [(false, false), (true, false), (true, true)] {
        let mut req = request(&repo).with_timeout(7201);
        if network {
            req = req.with_network(Network::Outbound);
        }
        let stream = motor
            .run_direct_authorized(req, None, Default::default(), false, allow_spill, [7; 32])
            .unwrap();
        let id = stream.job_id;
        let (_, terminal) = records(stream).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
        assert_eq!(
            lease_bodies(&h).last().unwrap()["allow_spill"],
            allow_spill && !network
        );
        assert!(h
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| { matches!(frame, Frame::Run(run) if run.job_id == id && run.gate_job) }));
    }
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

// Uses the checkout paths of macOS and Linux.
#[cfg(unix)]
#[tokio::test]
async fn fleet_invalid_linux_requests_are_refused_without_direct_fallback() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(DirectPeer(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
    let mut cases = Vec::new();
    for timeout in [None, Some(0), Some(9), Some(21601)] {
        let mut request = request(&repo);
        request.timeout = timeout;
        cases.push((request, "timeout_s", "10..=21600"));
    }
    for vcpus in [0, 65] {
        let mut request = request(&repo);
        request.weight_hint = Some(vcpus);
        cases.push((request, "vcpus", "1..=64"));
    }
    for path in ["/tmp/werni", "/home2/werni"] {
        for field in ["workspace_key", "repository_root", "cwd", "sibling"] {
            let mut request = request(&repo);
            match field {
                "workspace_key" => request.workspace_key = path.into(),
                "repository_root" => request.repository_root = path.into(),
                "cwd" => request.cwd = path.into(),
                _ => request.siblings.push(path.into()),
            }
            cases.push((request, field, path));
        }
    }
    for (request, field, remedy) in cases {
        for (platform, gate) in [(None, false), (Some(Platform::Linux), true)] {
            let mut request = request.clone();
            request.platform = platform;
            let (_, terminal) = records(
                motor
                    .run_classified(request, (None, None), gate, false, Default::default())
                    .unwrap(),
            )
            .await;
            assert_eq!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::RequestRejected
                },
                "{field}"
            );
            assert_eq!(terminal.ran, Some(Ran::None));
            let detail = terminal.refusal_detail.unwrap();
            assert!(detail.contains(field), "{detail}");
            assert!(detail.contains(remedy), "{detail}");
            if remedy.starts_with('/') {
                assert!(detail.contains("under /Users or /home"), "{detail}");
            }
        }
    }
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
    assert!(lease_bodies(&h).is_empty());
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn absent_fleet_key_preserves_global_hosted_validation_refusals() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let wire = serde_json::to_value(h.config()).unwrap();
    assert!(wire.get("hosted_fleet_routing").is_none());
    let config = serde_json::from_value(wire).unwrap();
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config, &scratch.0.join("state"), peer.clone()).unwrap();
    for timeout in [None, Some(9), Some(21601)] {
        let mut request = request(&repo);
        request.timeout = timeout;
        let stream = motor.run(request).unwrap();
        let id = stream.job_id;
        let (_, terminal) = records(stream).await;
        assert!(matches!(
            terminal.outcome,
            Outcome::RefusedBeforeStart { .. }
        ));
        let route = motor.hosted_state(id).unwrap();
        assert!(route.fleet_routed && !route.lease_attempted);
    }
    assert!(lease_bodies(&h).is_empty());
    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    let route = motor.hosted_state(id).unwrap();
    assert!(route.fleet_routed && !route.repository_routed && route.run_sent());
    assert_eq!(lease_bodies(&h).len(), 1);
    assert_eq!(lease_bodies(&h)[0]["allow_spill"], true);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pinned_placement_takes_precedence_over_the_fleet_route() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let config = config(&h);
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config, &scratch.0.join("state"), peer.clone()).unwrap();
    for timeout in [9, 600] {
        let stream = motor
            .run_direct_pinned(
                request(&repo).with_timeout(timeout),
                None,
                Default::default(),
                None,
                control_placement(),
            )
            .unwrap();
        let id = stream.job_id;
        let (_, terminal) = records(stream).await;
        let route = motor.hosted_state(id).unwrap();
        assert!(route.repository_routed && !route.fleet_routed);
        if timeout == 9 {
            assert!(matches!(
                terminal.outcome,
                Outcome::RefusedBeforeStart { .. }
            ));
            assert!(!route.lease_attempted);
        } else {
            assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
        }
    }
    let bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["allow_spill"], false);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fleet_cwd_missing_from_snapshot_is_refused_before_lease_or_contact() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let mut request = request(&repo);
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
    std::fs::write(repo.join(".gitignore"), "/ignored/\n").unwrap();
    std::fs::create_dir_all(repo.join("ignored/nested")).unwrap();
    std::fs::write(repo.join("ignored/nested/file"), "not sent").unwrap();
    std::fs::create_dir(repo.join("empty")).unwrap();

    for path in ["ignored/nested", "empty"] {
        request.cwd = Path::new(&request.workspace_key)
            .join(path)
            .to_str()
            .unwrap()
            .into();
        let (_, terminal) = records(motor.run(request.clone()).unwrap()).await;
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::WorkspaceKeyRejected,
            },
            "{path}"
        );
        assert_eq!(terminal.ran, Some(Ran::None));
        assert_eq!(terminal.bundle_bytes, 0);
        assert_eq!(
            terminal.refusal_detail.as_deref(),
            Some(format!("working folder {path} is not in the snapshot: it is git-ignored or holds no files the snapshot includes; run from a folder with files in the snapshot").as_str())
        );
    }
    assert!(lease_bodies(&h).is_empty());
    assert!(h.client_hellos.lock().unwrap().is_empty());
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test]
async fn fleet_network_keeps_the_opt_in_before_capture_or_contact() {
    for enabled in [false, true] {
        let h = Harness::new(Behavior::CompleteRun).await;
        let (scratch, repo) = committed_repo();
        if enabled {
            h.lease_replies.lock().unwrap().extend([
                (503, serde_json::json!({"error":"no_capacity"}), "0"),
                (503, serde_json::json!({"error":"no_capacity"}), "1"),
            ]);
        }
        let mut config = config(&h);
        config.network_routing = enabled;
        // Capture would fail if the disabled network path reached snapshotting.
        config.inject_snapshot_failure = !enabled;
        let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
        let motor = test_motor(config, &scratch.0.join("state"), peer.clone()).unwrap();
        let mut net_request = request(&repo);
        net_request.network = Some(Network::Outbound);
        let stream = motor.run(net_request).unwrap();
        let id = stream.job_id;
        let route = motor.hosted_state(id).unwrap();
        assert!(route.fleet_no_spill);
        assert!(route.lease_request.is_none());
        let restored: crate::HostedJobState =
            serde_json::from_value(serde_json::to_value(&route).unwrap()).unwrap();
        assert!(restored.fleet_no_spill);
        let (_, terminal) = records(stream).await;
        if enabled {
            assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
            {
                let bodies = h.lease_bodies.lock().unwrap();
                assert_eq!(bodies.len(), 3);
                let mut expected: motor_lease::LeaseRequest =
                    serde_json::from_slice(&bodies[0]).unwrap();
                assert_eq!(expected.wait_s, None);
                assert_eq!(bodies[0], serde_json::to_vec(&expected).unwrap());
                expected.wait_s = Some(80);
                let retry = serde_json::to_vec(&expected).unwrap();
                assert_eq!(bodies[1], retry);
                assert_eq!(bodies[2], retry);
                let body: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
                assert_eq!(body["job_id"], id.to_string());
                assert_eq!(body["net"], true);
                assert_eq!(body["allow_spill"], false);
            }
            let route = motor.hosted_state(id).unwrap();
            assert_eq!(route.placement_attempts, 1);
            assert_eq!(route.lease_request.unwrap().allow_spill, Some(false));
            let non_net = motor.run(request(&repo)).unwrap();
            let non_net_id = non_net.job_id;
            let (_, terminal) = records(non_net).await;
            assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
            assert!(!motor.hosted_state(non_net_id).unwrap().fleet_no_spill);
            let bodies = lease_bodies(&h);
            assert_eq!(bodies.len(), 4);
            assert_eq!(bodies[3]["net"], false);
            assert_eq!(bodies[3]["allow_spill"], true);
            assert_eq!(h.runs.load(Ordering::SeqCst), 2);
        } else {
            assert_eq!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::NetworkUnsupported
                }
            );
            assert!(lease_bodies(&h).is_empty());
            assert!(h.frames.lock().unwrap().is_empty());
            assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        }
        assert_eq!(peer.0.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn linux_online_default_reaches_the_lease_and_run_on_both_routes() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let base = config(&h);
    let motor = test_motor(base.clone(), &scratch.0.join("state"), peer.clone()).unwrap();

    let settings = crate::managed_settings::Declaration::new(
        scratch.0.join("motor.jsonc"),
        &base.worktree_roots,
    )
    .unwrap();
    for (saved, online) in [
        (serde_json::json!({}), true),
        (
            serde_json::json!({"network_routing": true, "linux_jobs_online_by_default": false}),
            false,
        ),
        (
            serde_json::json!({"network_routing": false, "linux_jobs_online_by_default": false}),
            false,
        ),
        (
            serde_json::json!({"network_routing": false, "linux_jobs_online_by_default": true}),
            false,
        ),
        (
            serde_json::json!({"network_routing": true, "linux_jobs_online_by_default": true}),
            true,
        ),
    ] {
        let motor = motor.with_request_config(settings.candidate("motor", saved, &base).unwrap());
        for direct in [false, true] {
            let mut request = request(&repo);
            if direct {
                request.platform = Some(Platform::Linux);
            }
            assert_eq!(request.network, None);
            assert_eq!(
                motor.boat_only_refusal(&request),
                online.then_some("--boat-only requires a network-free job; Linux jobs are online by default in your Remote Builds settings; use --offline")
            );
            let stream = if direct {
                motor.run_direct_authorized(
                    request,
                    None,
                    Default::default(),
                    false,
                    false,
                    [7; 32],
                )
            } else {
                motor.run_agent(request, None, None)
            }
            .unwrap();
            let id = stream.job_id;
            assert_eq!(records(stream).await.1.outcome, Outcome::Exit { code: 23 });

            let body = lease_bodies(&h)
                .into_iter()
                .find(|body| body["job_id"] == id.to_string())
                .unwrap();
            assert_eq!(body["net"], online);
            assert_eq!(body["allow_spill"], !direct && !online);
            let frames = h.frames.lock().unwrap();
            let frame = frames
                .iter()
                .find_map(|frame| match frame {
                    Frame::Run(run) if run.job_id == id => Some(run),
                    _ => None,
                })
                .unwrap();
            assert_eq!(frame.network, online.then_some(Network::Outbound));
        }
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 10);
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn explicit_offline_reaches_the_lease_and_run_and_allows_spill_on_both_routes() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let base = Config {
        linux_jobs_online_by_default: true,
        ..config(&h)
    };
    let motor = test_motor(base.clone(), &scratch.0.join("state"), peer).unwrap();
    let mut params = serde_json::to_value(request(&repo)).unwrap();
    params["network"] = serde_json::json!("offline");
    for network_routing in [false, true] {
        let motor = motor.with_request_config(Config {
            network_routing,
            ..base.clone()
        });
        for direct in [false, true] {
            let request = serde_json::from_value(params.clone()).unwrap();
            let mut stream = if direct {
                motor.run_direct_authorized(request, None, Default::default(), false, true, [7; 32])
            } else {
                motor.run_agent(request, None, None)
            }
            .unwrap();
            let id = stream.job_id;
            assert!(!motor.hosted_state(id).unwrap().fleet_no_spill);
            let accepted = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    match stream.records.recv().await.unwrap().unwrap() {
                        StreamRecord::Accepted(accepted) => break accepted,
                        StreamRecord::Terminal(terminal) => panic!("refused: {terminal:?}"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            assert!(accepted.network.is_none());
            let (_, terminal) = records(stream).await;
            assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
            let body = lease_bodies(&h)
                .into_iter()
                .find(|body| body["job_id"] == id.to_string())
                .unwrap();
            assert_eq!(body["net"], false);
            assert_eq!(body["allow_spill"], true);
            let frames = h.frames.lock().unwrap();
            assert!(frames.iter().any(|frame| matches!(frame, Frame::Run(run) if run.job_id == id && run.network.is_none())));
        }
    }
    motor.close().await;
}

#[tokio::test]
async fn an_unknown_network_mode_is_refused_before_placement() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(
        Config {
            network_routing: true,
            ..config(&h)
        },
        &scratch.0.join("state"),
        peer,
    )
    .unwrap();
    let request = request(&repo).with_network(Network::from("future-mode".to_owned()));
    let (_, terminal) = records(motor.run_agent(request, None, None).unwrap()).await;
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::NetworkUnsupported
        }
    );
    assert!(lease_bodies(&h).is_empty());
    assert!(h.frames.lock().unwrap().is_empty());
    motor.close().await;
}

#[tokio::test]
async fn linux_exec_refusals_and_followups_never_reach_a_direct_runner() {
    for (code, status, reason, detail_code) in [
        (
            "no_host_fits",
            422,
            RefusalReason::RequestRejected,
            "hosted_no_host_fits",
        ),
        (
            "account_closed",
            403,
            RefusalReason::RequestRejected,
            "hosted_account_closed",
        ),
        (
            "unauthorized",
            403,
            RefusalReason::RunnerAuthenticationFailed,
            "hosted_auth",
        ),
        (
            "platform_unsupported",
            422,
            RefusalReason::PlatformUnsupported,
            "hosted_platform_unsupported",
        ),
    ] {
        for gate in [false, true] {
            let h = Harness::new(Behavior::CompleteRun).await;
            h.broker.lock().unwrap().knobs.refusal = Some((status, code.into()));
            let (scratch, repo) = committed_repo();
            let peer = Arc::new(DirectPeer(AtomicUsize::new(0)));
            let root = scratch.0.join("state");
            let config = config(&h);
            let mut motor = Motor::open(config.clone(), &root)
                .unwrap()
                .with_module_secrets(crate::hosted_salt::tests::FakeVault::new(Some(vec![7; 32])));
            motor.set_connector(peer.clone());
            let mut request = request(&repo);
            request.platform = Some(Platform::Linux);
            let stream = if gate {
                motor.run_direct_authorized(
                    request,
                    None,
                    Default::default(),
                    false,
                    false,
                    [7; 32],
                )
            } else {
                motor.run(request)
            }
            .unwrap();
            let id = stream.job_id;
            let (_, terminal) = records(stream).await;
            assert_eq!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: reason.clone()
                },
                "{code}: {terminal:?}"
            );
            assert!(
                terminal
                    .refusal_detail
                    .as_deref()
                    .unwrap()
                    .contains(detail_code),
                "{code}: {terminal:?}"
            );
            assert!(motor.hosted_state(id).is_some());
            assert!(motor.storage.job(id).unwrap().runner_instance.is_none());
            assert!(motor
                .storage
                .job(id)
                .unwrap()
                .routed_direct_reason
                .is_none());
            motor.close().await;

            let mut motor = Motor::open(config, &root).unwrap();
            motor.set_connector(peer.clone());
            assert_eq!(
                records(motor.attach(AttachRequest::new(id, 0)).unwrap())
                    .await
                    .1,
                terminal
            );
            assert_eq!(motor.job_status(id).await.unwrap().terminal, Some(terminal));
            motor.cancel(CancelRequest::new(id)).await.unwrap();
            assert_eq!(motor.status().await.rustc_version, "hosted");
            let missing = Uuid::now_v7();
            assert!(motor.attach(AttachRequest::new(missing, 0)).is_err());
            assert!(motor.job_status(missing).await.is_err());
            assert!(motor.cancel(CancelRequest::new(missing)).await.is_err());
            assert_eq!(peer.0.load(Ordering::SeqCst), 0);
            assert_eq!(lease_bodies(&h).len(), 1);
            assert_eq!(h.runs.load(Ordering::SeqCst), 0);
            motor.close().await;
        }
    }
}

#[tokio::test]
async fn fleet_unknown_boat_booking_is_finished_without_run_or_reattach() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let broker = crate::hosted::test_http::Http::new(|path, _| {
        if path == "/v1/leases" || path.ends_with("/release") {
            (409, serde_json::json!({"error":"job_admitted"}))
        } else {
            assert!(path.ends_with("/finish"));
            let id = path.split('/').nth(3).unwrap();
            (
                200,
                serde_json::json!({"job_id":id,"settled_vcpu_ms":0,"released_vcpu_ms":60000}),
            )
        }
    })
    .await;
    let (scratch, repo) = committed_repo();
    let mut config = config(&h);
    config.broker_url = Some(broker.url.clone());
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config, &scratch.0.join("state"), peer.clone()).unwrap();
    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert!(matches!(
        terminal.outcome,
        Outcome::RefusedBeforeStart { .. }
    ));
    let state = motor.hosted_state(id).unwrap();
    assert!(state.fleet_routed && state.finish_done && !state.run_sent());
    assert!(state.placement.is_none());
    let requests = broker.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/v1/leases",
            &format!("/v1/leases/{id}/release"),
            &format!("/v1/leases/{id}/finish")
        ]
    );
    assert_eq!(
        requests[2].1,
        serde_json::json!({"outcome":"lost","run_ms":0})
    );
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fleet_capacity_waits_do_not_exhaust_three_placements() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let next = Harness::with_host(Behavior::CompleteRun, "fresh-host").await;
    h.host_refusals.lock().unwrap().extend(["host_full"; 4]);
    h.lease_replies
        .lock()
        .unwrap()
        .extend((0..4).map(|_| (503, serde_json::json!({"error":"no_capacity"}), "0")));
    h.lease_hosts
        .lock()
        .unwrap()
        .extend(std::iter::repeat_n(h.broker.clone(), 4).chain([next.broker.clone()]));
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
    let stream = motor.run(request(&repo)).unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    assert_eq!(terminal.job_id, id);
    motor.wait_hosted_cleanup(id).await;
    let bodies = lease_bodies(&h);
    assert_eq!(
        bodies.len(),
        9,
        "four broker waits and five distinct bookings"
    );
    assert!(bodies.iter().all(|body| body["allow_spill"] == true));
    assert!(bodies[0].get("wait_s").is_none());
    let mut followup = bodies[0].clone();
    followup["wait_s"] = 80.into();
    for body in &bodies[1..5] {
        assert_eq!(body, &followup);
    }
    let bookings: std::collections::BTreeSet<_> = bodies
        .iter()
        .map(|body| body["job_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        bookings.len(),
        5,
        "host-full re-books must also exceed the three-placement limit"
    );
    let mut shape = bodies[0].clone();
    for body in &bodies[5..] {
        shape["job_id"] = body["job_id"].clone();
        assert_eq!(&shape, body, "re-booking changes only the lease job ID");
    }
    assert_eq!(
        h.lease_answers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, status, _)| *status)
            .collect::<Vec<_>>(),
        [503, 503, 503, 503, 201, 201, 201, 201, 201]
    );
    let state = motor.hosted_state(id).unwrap();
    assert_eq!(state.placement_attempts, 1);
    assert_eq!(state.placement.as_ref().unwrap().host, "fresh-host");
    assert_ne!(state.runner_id(id), id);
    let calls = h.requests.lock().unwrap();
    for old in bookings
        .iter()
        .filter(|booking| **booking != state.runner_id(id).to_string())
    {
        assert_eq!(
            calls
                .iter()
                .filter(|path| **path == format!("/v1/leases/{old}/release"))
                .count(),
            1
        );
    }
    assert!(!calls
        .iter()
        .any(|path| path.ends_with("/replace") || path.ends_with("/finish")));
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(next.runs.load(Ordering::SeqCst), 1);
    assert_eq!(h.tokens.load(Ordering::SeqCst), 4);
    assert_eq!(next.tokens.load(Ordering::SeqCst), 1);
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fleet_capacity_budget_ends_with_a_retryable_refusal_not_a_lost_job() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back((
        503,
        serde_json::json!({"error":"no_capacity"}),
        "30",
    ));
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let config = config(&h);
    let motor = test_motor(config, &scratch.0.join("state"), peer.clone()).unwrap();
    let mut run_request = request(&repo);
    run_request.queue_wait_limit_s = Some(1);
    let stream = motor.run(run_request).unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::QueueWaitExceeded
        }
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(terminal.retry_after_ms, Some(30000));
    assert_eq!(
        terminal.refusal_detail(),
        Some("hosted_capacity; queue wait expired; final_cause=hosted_capacity; last_response=hosted_capacity")
    );
    assert!(!motor.hosted_state(id).unwrap().run_sent());
    assert_eq!(lease_bodies(&h).len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}
