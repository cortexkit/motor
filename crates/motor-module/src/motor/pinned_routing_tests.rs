use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
    tests::harness::{Behavior, Harness, NoSsh},
};
use crate::hosted_salt::tests::motor as test_motor;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) fn control_placement() -> motor_lease::Placement {
    motor_lease::Placement {
        host: "control-host".into(),
        vm: Some("t1".into()),
    }
}

pub(super) fn request(workspace: &Path) -> RunRequest {
    let args = crate::cli::RunArgs {
        cwd: Some(workspace.into()),
        command: vec!["true".into()],
        timeout: 30,
        ..crate::cli::RunArgs::default()
    };
    crate::cli::build_request(&args).unwrap()
}

pub(crate) fn lease_bodies(h: &Harness) -> Vec<serde_json::Value> {
    h.lease_bodies
        .lock()
        .unwrap()
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect()
}

pub(super) struct DirectPeer(pub(super) AtomicUsize);
type Connection<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = io::Result<Box<dyn crate::Duplex>>> + Send + 'a>,
>;
impl Connector for DirectPeer {
    fn connect_to<'a>(
        &'a self,
        id: Uuid,
        _instance: &'a str,
        _state_root: Option<&'a str>,
    ) -> Connection<'a> {
        self.connect(id)
    }
    fn connect(
        &self,
        id: Uuid,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = io::Result<Box<dyn crate::Duplex>>> + Send + '_>,
    > {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let (client, mut peer) = tokio::io::duplex(65536);
            tokio::spawn(async move {
                assert!(matches!(
                    read_frame_async(&mut peer).await.unwrap(),
                    Some(Frame::Hello { .. })
                ));
                write_frame_async(
                    &mut peer,
                    &Frame::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        started: true,
                        default_branch_tip: false,
                        gate_jobs: true,
                        platforms: vec!["linux".into(), "windows".into(), "macos".into()],
                        return_paths: true,
                        return_chunked_max_bytes: None,
                        job_vm_memory_mib: None,
                        return_chunked: false,
                        queue_move: false,
                        sibling_paths: false,
                        dependency_deltas: false,
                        payload_records: false,
                    },
                )
                .await
                .unwrap();
                while let Some(frame) = read_frame_async(&mut peer).await.unwrap() {
                    match frame {
                        Frame::Heartbeat { .. } => {}
                        Frame::Have { repositories, .. } => {
                            write_frame_async(
                                &mut peer,
                                &Frame::HaveReply {
                                    repositories,
                                    git_dependencies: Some(vec![]),
                                },
                            )
                            .await
                            .unwrap();
                        }
                        Frame::Run(run) => {
                            let mut accepted = Accepted::new(id, 0);
                            accepted.platform = run.platform;
                            accepted.network = run.network;
                            write_frame_async(&mut peer, &Frame::Accepted(accepted))
                                .await
                                .unwrap();
                            write_frame_async(
                                &mut peer,
                                &Frame::Terminal(TerminalRecord::new(
                                    id,
                                    Outcome::Exit { code: 17 },
                                    0,
                                    0,
                                    0,
                                )),
                            )
                            .await
                            .unwrap();
                            return;
                        }
                        other => panic!("unexpected direct frame: {other:?}"),
                    }
                }
            });
            Ok(Box::new(client) as Box<dyn crate::Duplex>)
        })
    }
}

#[tokio::test]
async fn pinned_no_capacity_retries_the_identical_body_then_runs_without_fallback() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().extend([
        (503, serde_json::json!({"error":"no_capacity"}), "0"),
        (503, serde_json::json!({"error":"no_capacity"}), "1"),
    ]);
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let started = tokio::time::Instant::now();
    let stream = motor
        .run_direct_pinned(
            request(&repo),
            None,
            crate::ReturnOptions::default(),
            None,
            control_placement(),
        )
        .unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    assert!(started.elapsed() >= Duration::from_secs(2));
    let bodies = h.lease_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(bodies.iter().all(|body| body == &bodies[0]));
    let body: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
    assert_eq!(body["job_id"], id.to_string());
    assert_eq!(
        body["placement_hint"],
        serde_json::json!({"host":"control-host","vm":"t1"})
    );
    assert_eq!(body["allow_spill"], false);
    assert!(h.replace_answers.lock().unwrap().is_empty());
    assert_eq!(motor.hosted_state(id).unwrap().placement_attempts, 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pinned_no_host_fits_refuses_without_build_server_correction() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.broker.lock().unwrap().knobs.max_vcpus = Some(8);
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(h.config(), &scratch.0.join("state"), ssh.clone()).unwrap();
    let mut request = request(&repo);
    request.weight_hint = Some(16);
    let stream = motor
        .run_direct_pinned(
            request,
            None,
            crate::ReturnOptions::default(),
            None,
            control_placement(),
        )
        .unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RequestRejected
        }
    );
    assert!(terminal
        .refusal_detail
        .unwrap()
        .contains("hosted_no_host_fits"));
    let bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["allow_spill"], false);
    assert_eq!(
        bodies[0]["placement_hint"],
        serde_json::json!({"host":"control-host","vm":"t1"})
    );
    let job = motor.storage.job(id).unwrap();
    assert!(job.routed_direct_reason.is_none());
    assert!(job.hosted.unwrap().repository_routed);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    assert_eq!(
        lease_settlement_requests(&h),
        vec![format!("/v1/leases/{id}/release")]
    );
}

/// Broker request paths that release, finish or reattach to a hosted lease.
pub(super) fn lease_settlement_requests(h: &Harness) -> Vec<String> {
    h.requests
        .lock()
        .unwrap()
        .iter()
        .filter(|path| {
            path.ends_with("/release") || path.ends_with("/finish") || path.ends_with("/reattach")
        })
        .cloned()
        .collect()
}

/// Keeps tokio's paused clock still until dropped, so only
/// `tokio::time::advance` moves it. A paused clock otherwise jumps to the next
/// timer whenever the runtime is idle, including while it waits for the
/// harness's real loopback sockets, which would fire queue-wait deadlines in
/// the middle of a lease request. Tokio makes no such jump while a blocking
/// task runs, so this holds one open.
pub(crate) struct HeldClock {
    _release: std::sync::mpsc::Sender<()>,
}
impl HeldClock {
    pub(crate) fn new() -> Self {
        let (release, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _ = held.recv();
        });
        Self { _release: release }
    }
}

/// Waits in real time, without moving the held clock, until `done` holds.
pub(crate) async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for {what}"
        );
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(5)))
            .await
            .unwrap();
    }
}

/// The terminal record of the job whose records `job` collects, awaited in
/// real time: the job must end without the held clock moving any further.
pub(super) async fn terminal_without_more_time(
    job: tokio::task::JoinHandle<(Vec<u8>, TerminalRecord)>,
) -> TerminalRecord {
    until("the terminal record", || job.is_finished()).await;
    job.await.unwrap().1
}

async fn assert_pinned_bad_request(status: u16, body: String, expected_field: Option<&str>) {
    let broker = crate::hosted::test_http::Http::with_reply_bytes(move |path, _| {
        if path == "/v1/leases" {
            (status, body.as_bytes().to_owned())
        } else {
            (
                404,
                serde_json::to_vec(&serde_json::json!({"error": "job_unknown"})).unwrap(),
            )
        }
    })
    .await;
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let mut cfg = h.config();
    cfg.broker_url = Some(broker.url.clone());
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(cfg, &scratch.0.join("state"), ssh.clone()).unwrap();
    let captured = crate::logging::Captured::default();
    let _log = crate::logging::scoped(captured.clone());
    let stream = motor
        .run_direct_pinned(
            request(&repo),
            None,
            Default::default(),
            None,
            control_placement(),
        )
        .unwrap();
    let id = stream.job_id;
    let (_, terminal) = records(stream).await;
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RequestRejected
        }
    );
    let detail = expected_field.map_or_else(
        || "hosted_request_invalid".to_owned(),
        |field| format!("hosted_request_invalid: {field}"),
    );
    assert_eq!(
        terminal.refusal_detail.as_deref(),
        Some(format!("hosted pinned placement: {detail}").as_str())
    );
    let state = motor.hosted_state(id).unwrap();
    assert_eq!(state.hosted_code.as_deref(), Some("hosted_request_invalid"));
    assert!(state.hosted_no_fallback && !state.run_sent());
    assert_eq!(
        broker
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == "/v1/leases")
            .count(),
        1
    );
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    let text = captured.text();
    let warnings: Vec<_> = text
        .lines()
        .filter(|line| line.contains("hosted lease body refused by broker"))
        .collect();
    assert_eq!(warnings.len(), 1, "{text}");
    for member in [
        "WARN".to_owned(),
        format!("job_id={id}"),
        "route=repository_routed".into(),
        "http_status=400".into(),
        "broker_code=bad_request".into(),
        format!("field={}", expected_field.unwrap_or("unknown")),
    ] {
        assert!(warnings[0].contains(&member), "{member}: {text}");
    }
}

#[tokio::test]
async fn pinned_cloud_bad_request_fields_reach_warning_and_refusal() {
    let replies = crate::hosted::tests::cloud_bad_request_replies();
    assert_eq!(replies.len(), 9);
    for (status, body) in replies {
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_pinned_bad_request(status, body, parsed["field"].as_str()).await;
    }
}

#[tokio::test]
async fn pinned_bad_request_omits_oversized_fields() {
    let (status, body) = crate::hosted::tests::cloud_bad_request_replies().remove(0);
    let mut parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    parsed["field"] = "f".repeat(65).into();
    assert_pinned_bad_request(status, parsed.to_string(), None).await;
}

#[tokio::test]
async fn pinned_bad_request_omits_nonprintable_fields() {
    let (status, body) = crate::hosted::tests::cloud_bad_request_replies().remove(0);
    for field in [
        "timeout_s\n",
        "timeout_s\r",
        "timeout_s\t",
        "timeout_s\0",
        "timeout_s\u{7f}",
        "timeout_é",
    ] {
        let mut parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        parsed["field"] = field.into();
        assert_pinned_bad_request(status, parsed.to_string(), None).await;
    }
}

#[tokio::test]
async fn pinned_bad_request_accepts_64_printable_ascii_characters() {
    let (status, body) = crate::hosted::tests::cloud_bad_request_replies().remove(0);
    let mut parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    let field = format!("{} ~", "f".repeat(62));
    parsed["field"] = field.clone().into();
    assert_pinned_bad_request(status, parsed.to_string(), Some(&field)).await;
}

/// Legacy jobs that already ran directly still attach to their original runner.
#[tokio::test]
async fn legacy_no_host_fits_route_reattaches_to_the_original_runner() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.broker.lock().unwrap().knobs.max_vcpus = Some(8);
    let (scratch, repo) = committed_repo();
    let peer = super::queue_tests::ResubmitPeer::new();
    let log = peer.log.clone();
    let id = {
        let motor = test_motor(h.config(), &scratch.0.join("state"), Arc::new(peer)).unwrap();
        let id = Uuid::now_v7();
        motor
            .storage
            .create(
                id,
                30,
                None,
                Some(motor.config.runner_instance.clone()),
                false,
            )
            .unwrap();
        crate::storage::legacy_fixtures::seed_direct_route(
            &motor.storage,
            id,
            crate::storage::legacy_fixtures::DirectRoute::NoHostFits { max_vcpus: Some(8) },
        )
        .unwrap();
        let (stream, tx, wake) = motor.stream(id);
        motor
            .run_job(
                id,
                (request(&repo), Default::default()),
                Vec::new(),
                30,
                &tx,
                wake,
            )
            .await
            .unwrap();
        assert_eq!(records(stream).await.1.outcome, Outcome::Exit { code: 7 });
        motor.close().await;
        id
    };
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(super::queue_tests::ResubmitPeer {
            log: log.clone(),
            end: super::queue_tests::ResubmitEnd::Exit,
        }),
    )
    .unwrap();
    assert!(motor.hosted_state(id).is_none());
    assert_eq!(
        motor
            .storage
            .job(id)
            .unwrap()
            .routed_direct_reason
            .as_deref(),
        Some("no_host_fits")
    );
    let (_, terminal) = records(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 7 });
    let log = log.lock().unwrap();
    assert_eq!(log.attaches, vec![id]);
    assert_eq!(log.runs.len(), 1, "a restart never submits again");
    assert!(h.requests.lock().unwrap().is_empty());
}
