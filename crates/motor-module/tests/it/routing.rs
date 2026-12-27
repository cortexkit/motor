use super::recovery::{collect, Cut, Fixture};
use crate::{transport::Duplex, Config, Connector, Motor};
use motor_protocol::*;
use serde_json::json;
use std::{
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
};
use subc_client_rs::HandlerOutcome;

mod legacy_windows;

#[derive(Clone, Debug)]
struct Visit {
    instance: String,
    root: Option<String>,
}

struct RoutingPeer {
    visits: Mutex<Vec<Visit>>,
    frames: Arc<Mutex<Vec<Frame>>>,
    module_state: PathBuf,
    linux_status: RunnerStatusReply,
}

impl RoutingPeer {
    fn new(f: &Fixture) -> Arc<Self> {
        let mut linux_status = f.runner.runner_status();
        linux_status.status.rustc_version = "linux-toolchain".into();
        Arc::new(Self {
            visits: Mutex::new(Vec::new()),
            frames: Arc::new(Mutex::new(Vec::new())),
            module_state: f.scratch.join(format!("routing-state-{}", Uuid::now_v7())),
            linux_status,
        })
    }
    fn motor(self: &Arc<Self>, config: Config) -> Motor {
        Motor::with_connector(config, &self.module_state, self.clone()).unwrap()
    }
}

fn terminal(id: Uuid, seq: u64) -> Frame {
    Frame::Terminal(
        TerminalRecord::new(
            id,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::Unknown("scripted_peer".into()),
            },
            seq,
            0,
            0,
        )
        .with_ran(Ran::None),
    )
}

impl Connector for RoutingPeer {
    fn connect(
        &self,
        _id: Uuid,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + '_>> {
        panic!("job and report channels must resolve an instance explicitly")
    }
    fn connect_to<'a>(
        &'a self,
        id: Uuid,
        instance: &'a str,
        root: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + 'a>> {
        self.visits.lock().unwrap().push(Visit {
            instance: instance.into(),
            root: root.map(str::to_owned),
        });
        let status = self.linux_status.clone();
        let frames = self.frames.clone();
        let module_state = self.module_state.clone();
        let instance = instance.to_owned();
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
                        return_paths: false,
                        return_chunked_max_bytes: None,
                        job_vm_memory_mib: None,
                        return_chunked: false,
                        queue_move: false,
                        sibling_paths: false,
                        dependency_deltas: false,
                        payload_records: false,
                        protocol_version: PROTOCOL_VERSION,
                        started: true,
                        default_branch_tip: false,
                        gate_jobs: false,
                        platforms: Vec::new(),
                    },
                )
                .await
                .unwrap();
                while let Ok(Some(frame)) = read_frame_async(&mut peer).await {
                    frames.lock().unwrap().push(frame.clone());
                    match frame {
                        Frame::Have { .. } => {
                            if write_frame_async(
                                &mut peer,
                                &Frame::HaveReply {
                                    repositories: Vec::new(),
                                    git_dependencies: Some(Vec::new()),
                                },
                            )
                            .await
                            .is_err()
                            {
                                return;
                            }
                        }
                        Frame::Run(run) => {
                            let stored = crate::storage::durable_value(&module_state).unwrap();
                            let (_, binding) = stored["jobs"]
                                .as_object()
                                .unwrap()
                                .iter()
                                .find(|(caller, job)| {
                                    *caller == &id.to_string()
                                        || job["build_server_job_id"] == id.to_string()
                                })
                                .unwrap();
                            assert_eq!(
                                binding["runner_instance"], instance,
                                "binding must be durable before Run"
                            );
                            assert!(run.platform.is_none());
                            let mut accepted = Accepted::new(id, 3);
                            accepted.platform = Some(Platform::Linux);
                            let _ = write_frame_async(&mut peer, &Frame::Accepted(accepted)).await;
                            return;
                        }
                        Frame::Attach(request) => {
                            let _ =
                                write_frame_async(&mut peer, &terminal(id, request.from_seq)).await;
                            return;
                        }
                        Frame::Cancel(_) => {
                            let _ = write_frame_async(
                                &mut peer,
                                &Frame::CancelReply(CancelReply::new(id)),
                            )
                            .await;
                            return;
                        }
                        Frame::JobStatus { .. } => {
                            let _ = write_frame_async(
                                &mut peer,
                                &Frame::JobStatusReply(JobStatusReply {
                                    blocker: None,
                                    job_id: id,
                                    state: instance.clone(),
                                    waiting_on: None,
                                    terminal: None,
                                    unit: None,
                                    unit_alive: None,
                                    queue_wait_ms: None,
                                }),
                            )
                            .await;
                            return;
                        }
                        Frame::Status => {
                            let _ = write_frame_async(&mut peer, &Frame::StatusReply(status)).await;
                            return;
                        }
                        _ => {}
                    }
                }
            });
            Ok(Box::new(client) as Box<dyn Duplex>)
        })
    }
}

fn write_job(root: &Path, id: Uuid, instance: Option<&str>, pending: bool) {
    fs::create_dir_all(root).unwrap();
    let mut job = json!({"queue_wait_limit_s":900,"pending_cancel":pending,"local_terminal":null});
    if let Some(instance) = instance {
        job["runner_instance"] = json!(instance);
    }
    fs::write(
        root.join("state.json"),
        serde_json::to_vec(&json!({"jobs":{id.to_string():job},"snapshots":{}})).unwrap(),
    )
    .unwrap();
}

async fn response_bytes(result: io::Result<HandlerOutcome>) -> Vec<u8> {
    let HandlerOutcome::Response(bytes) = result.unwrap() else {
        panic!("expected response")
    };
    bytes
}

#[tokio::test]
async fn unknown_platform_refuses_before_any_channel() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let motor = peer.motor(f.config.clone());
    let name = "plan9";
    let mut request = f
        .request("touch must-not-run")
        .with_platform(Platform::Unknown(name.into()));
    request.workspace_key = "/nonexistent/workspace".into();
    let records = collect(motor.run(request).unwrap()).await;
    let StreamRecord::Terminal(t) = &records[0] else {
        panic!("{records:?}")
    };
    assert_eq!(records.len(), 1);
    assert_eq!(t.ran, Some(Ran::None));
    assert!(matches!(
        t.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::PlatformUnsupported
        }
    ));
    assert!(t.refusal_detail.as_ref().unwrap().contains(name));
    assert!(peer.visits.lock().unwrap().is_empty());
    assert!(!peer.module_state.join("spools").exists());
}

#[tokio::test]
async fn linux_run_omits_platform_and_forwards_linux_echo() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let motor = peer.motor(f.config.clone()).test_fixture_direct_route();
    for platform in [None, Some(Platform::Linux)] {
        let mut request = f.request("true");
        request.platform = platform;
        let records = collect(motor.run(request).unwrap()).await;
        let StreamRecord::Accepted(accepted) = &records[0] else {
            panic!("{records:?}")
        };
        assert_eq!(accepted.platform, Some(Platform::Linux));
    }
    assert!(peer
        .frames
        .lock()
        .unwrap()
        .iter()
        .filter_map(|f| if let Frame::Run(r) = f { Some(r) } else { None })
        .all(|r| r.platform.is_none()));
    assert!(peer
        .visits
        .lock()
        .unwrap()
        .iter()
        .all(|v| v.instance == "e2e" && v.root.is_none()));
}

#[cfg(feature = "operator-direct-probe")]
#[tokio::test]
async fn operator_direct_probe_uses_connector_without_hosted_account() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let motor =
        Motor::with_operator_direct_probe(f.config.clone(), &peer.module_state, peer.clone())
            .unwrap();
    for platform in [None, Some(Platform::Linux)] {
        let mut request = f.request("true").with_timeout(60).with_weight_hint(1);
        request.platform = platform.clone();
        let records = collect(motor.run(request).unwrap()).await;
        let StreamRecord::Accepted(accepted) = &records[0] else {
            panic!("{records:?}")
        };
        assert_eq!(accepted.platform, Some(Platform::Linux));
        let status = motor.runner_status_for(platform.as_ref()).await.unwrap();
        assert_eq!(status.status.rustc_version, "linux-toolchain");
    }
    let frames = peer.frames.lock().unwrap();
    let runs: Vec<_> = frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Run(run) => Some(run),
            _ => None,
        })
        .collect();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| run.platform.is_none()));
    assert!(peer
        .visits
        .lock()
        .unwrap()
        .iter()
        .all(|visit| visit.instance == "e2e" && visit.root.is_none()));
}

#[tokio::test]
async fn legacy_record_with_pending_cancel_stays_on_linux_and_missing_records_are_refused() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let id = Uuid::now_v7();
    write_job(&peer.module_state, id, None, true);
    let motor = peer.motor(f.config.clone());
    collect(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert!(!motor.pending(id));
    assert_eq!(motor.job_status(id).await.unwrap().state, "e2e");
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    let visits = peer.visits.lock().unwrap().len();
    let absent = Uuid::now_v7();
    assert!(motor.attach(AttachRequest::new(absent, 0)).is_err());
    assert!(motor.job_status(absent).await.is_err());
    assert!(motor.cancel(CancelRequest::new(absent)).await.is_err());
    assert_eq!(peer.visits.lock().unwrap().len(), visits);
    assert!(peer
        .visits
        .lock()
        .unwrap()
        .iter()
        .all(|v| v.instance == "e2e" && v.root.is_none()));
    assert!(peer
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|f| matches!(f, Frame::Cancel(c) if c.job_id == id)));
}

#[tokio::test]
async fn removed_or_unknown_stored_instance_fails_closed_without_channels() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let id = Uuid::now_v7();
    for (index, instance) in ["windows", "retired-linux"].into_iter().enumerate() {
        write_job(&peer.module_state, id, Some(instance), true);
        let motor = if index == 0 {
            peer.motor(f.config.clone())
        } else {
            super::reopen_motor(|| {
                Motor::with_connector(f.config.clone(), &peer.module_state, peer.clone())
            })
            .await
        };
        assert!(motor.attach(AttachRequest::new(id, 0)).is_err());
        assert!(motor.job_status(id).await.is_err());
        assert!(
            crate::module::status_reply(&motor, &json!({"job_id":id,"platform":"linux"}))
                .await
                .is_err()
        );
        assert!(motor.cancel(CancelRequest::new(id)).await.is_err());
        assert!(peer.visits.lock().unwrap().is_empty());
        assert!(
            motor.pending(id),
            "refusing an unconfigured binding must not clear cancel intent"
        );
        drop(motor);
    }
}

#[tokio::test]
async fn stored_linux_bindings_are_read_but_followups_are_refused_without_an_injected_connector() {
    let scratch = cortexkit_test_support::ScratchDir::new("motor-retired-linux");
    for (name, instance) in [("bound", Some("main")), ("unlabelled", None)] {
        let root = scratch.join(name);
        let id = Uuid::now_v7();
        write_job(&root, id, instance, true);
        let motor = Motor::open(Config::default(), &root).unwrap();

        assert_eq!(motor.direct_placement(id).as_deref(), instance);
        let error = motor.attach(AttachRequest::new(id, 0)).err().unwrap();
        assert_eq!(
            error.to_string(),
            "the job used the retired direct Linux route"
        );
        assert!(motor.job_status(id).await.is_err());
        let error = motor.cancel(CancelRequest::new(id)).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "the job used the retired direct Linux route"
        );
        assert!(
            motor.pending(id),
            "refusing a follow-up must preserve cancel intent"
        );
    }
}

#[tokio::test]
async fn hosted_platform_reports_never_contact_a_direct_runner() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let motor = peer.motor(f.config.clone());
    for params in [
        json!({}),
        json!({"platform":"linux"}),
        json!({"platform":"windows"}),
    ] {
        let bytes = response_bytes(crate::module::status_reply(&motor, &params).await).await;
        assert_eq!(
            bytes,
            serde_json::to_vec(&StatusReply::new(
                0,
                Vec::new(),
                false,
                Vec::new(),
                "hosted"
            ))
            .unwrap()
        );
    }
    for (params, expected) in [
        (
            json!({"disk":true}),
            serde_json::to_vec(&RunnerStatusReply {
                status: StatusReply::new(0, Vec::new(), false, Vec::new(), "hosted"),
                disk: None,
                health: None,
            })
            .unwrap(),
        ),
        (
            json!({"platform":"windows","disk":true}),
            serde_json::to_vec(&RunnerStatusReply {
                status: StatusReply::new(0, Vec::new(), false, Vec::new(), "hosted"),
                disk: None,
                health: None,
            })
            .unwrap(),
        ),
    ] {
        assert_eq!(
            response_bytes(crate::module::status_reply(&motor, &params).await).await,
            expected
        );
    }
    assert!(peer.visits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn health_sampler_skips_direct_runner_sampling() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let mut config = f.config.clone();
    config.broker_url = Some("https://unused.invalid".into());
    {
        let storage = crate::storage::Storage::open(&peer.module_state).unwrap();
        storage
            .hosted_route(
                Uuid::now_v7(),
                crate::HostedJobState {
                    placement: Some(motor_lease::Placement {
                        host: "fixture-host".into(),
                        vm: Some("tenant".into()),
                    }),
                    lease_attempted: true,
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let motor = peer.motor(config.clone());
    let placeholder = motor.runner_status_for(None).await.unwrap();
    assert_eq!(placeholder.status.rustc_version, "hosted");
    assert!(placeholder.health.is_none());
    assert!(peer.visits.lock().unwrap().is_empty());
    let handler = crate::module::Handler::new(config.clone()).with_motor(motor);
    handler.start_health_sampler_for_test();
    let report = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let report =
                <crate::module::Handler as subc_client_rs::ModuleHandler>::health(&handler).await;
            if report
                .metrics
                .as_ref()
                .is_some_and(|metrics| metrics["machine"]["jobs"].is_object())
            {
                break report;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    handler.shutdown().await;
    assert_eq!(report.status, subc_client_rs::HealthStatus::Ok);
    let detail = report.detail.unwrap();
    assert!(detail.contains("CortexKit service running"), "{detail}");
    assert!(detail.contains("windows: unavailable"), "{detail}");
    assert!(
        !detail.contains("unreachable") && !detail.contains("stale"),
        "{detail}"
    );
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["platforms"]["windows"]["status"], "unavailable");
    assert_eq!(metrics["machine"]["jobs"]["linux"]["running"], 0);
    for private in [
        "build server",
        "build-server",
        "fixture-host",
        "slots",
        "tenant",
        "hosted_hosts",
    ] {
        assert!(
            !format!("{detail} {metrics}").contains(private),
            "{detail} {metrics}"
        );
    }
    assert!(peer.visits.lock().unwrap().is_empty());
}

#[test]
fn applied_capabilities_advertise_windows_with_hosted_builds() {
    let config = Config::default();
    for network_routing in [false, true] {
        let mut config = config.clone();
        config.network_routing = network_routing;
        let manifest =
            serde_json::to_value(crate::module::manifest_with_config("ck-motor", &config)).unwrap();
        let provides = manifest["capabilities"]["provides"].as_array().unwrap();
        assert!(provides.contains(&json!(crate::module::WINDOWS_CAPABILITY)));
        assert_eq!(
            provides.contains(&json!(crate::module::NETWORK_CAPABILITY)),
            network_routing
        );
        assert!(provides.contains(&json!(crate::module::CAPABILITY)));
        assert!(provides.contains(&json!(crate::module::RETURN_CAPABILITY)));
        assert!(provides.contains(&json!(crate::module::RETURN_CHUNKED_CAPABILITY)));
        assert!(provides.contains(&json!("bind-no-project/v1")));
        // The daemon refuses the module's HELLO if any capability breaks its
        // grammar, which would prevent all jobs from running, including Linux jobs.
        for capability in provides {
            let capability = capability.as_str().unwrap();
            assert!(
                subc_protocol::manifest::is_valid_capability_identifier(capability),
                "daemon would refuse capability {capability}"
            );
        }
    }
}

#[test]
fn network_routing_defaults_on_and_preserves_an_explicit_false() {
    let mut value = serde_json::to_value(Config {
        runner_instance: "network-config-test".into(),
        ..Config::default()
    })
    .unwrap();
    assert!(value.get("network_routing").is_none());
    assert!(
        serde_json::from_value::<Config>(value.clone())
            .unwrap()
            .network_routing
    );
    for enabled in [false, true] {
        value["network_routing"] = json!(enabled);
        let config: Config = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(config.network_routing, enabled);
        let serialized = serde_json::to_value(config).unwrap();
        assert_eq!(
            serialized.get("network_routing"),
            (!enabled).then_some(&json!(false))
        );
    }
}
