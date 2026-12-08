use super::recovery::{collect, Cut, Fixture};
use crate::{transport::Duplex, Config, Connector, Motor, SshConnector};
use motor_protocol::*;
use serde_json::{json, Value};
use std::{
    fs,
    future::Future,
    io,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use subc_client_rs::HandlerOutcome;

const WINDOWS_ROOT: &str = "/srv/build/motor-windows/windows/state";
const QUEUED_UNTIL_CANCEL: usize = 22;

mod queue_move;

fn configured(mut config: Config) -> Config {
    config.windows_runners = vec![configured_runner()];
    config
}

fn configured_runner() -> crate::WindowsRunner {
    let mut entry = posix_windows_entry();
    entry["state_root"] = json!(WINDOWS_ROOT);
    serde_json::from_value(entry).unwrap()
}

#[derive(Clone, Debug)]
struct Visit {
    id: Uuid,
    instance: String,
    root: Option<String>,
    at: tokio::time::Instant,
}

#[derive(Default)]
struct DispatchLog {
    runs: Vec<(Uuid, Uuid, String)>,
    unresolved: std::collections::HashMap<Uuid, Uuid>,
}

impl DispatchLog {
    fn sent(&mut self, caller: Uuid, destination: Uuid, instance: &str) {
        assert!(
            !self.unresolved.contains_key(&caller),
            "a previous destination may still run this job"
        );
        assert!(
            self.runs.iter().all(|(_, id, _)| *id != destination),
            "a resend must not replay a retained refusal"
        );
        self.unresolved.insert(caller, destination);
        self.runs.push((caller, destination, instance.into()));
    }

    fn finished(&mut self, destination: Uuid) {
        self.unresolved.retain(|_, id| *id != destination);
    }
}

#[derive(Default)]
struct FramePause {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl FramePause {
    async fn wait_until_reached(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.reached.notified())
            .await
            .expect("fake runner did not reach the paused frame");
    }

    async fn pause(&self) {
        self.reached.notify_one();
        self.release.notified().await;
    }
}

struct RoutingPeer {
    visits: Mutex<Vec<Visit>>,
    frames: Arc<Mutex<Vec<Frame>>>,
    platforms: Vec<String>,
    echo: Option<Platform>,
    module_state: PathBuf,
    linux_status: RunnerStatusReply,
    windows_status: RunnerStatusReply,
    cut_attaches: Arc<AtomicUsize>,
    fail_cancel_once: Arc<AtomicBool>,
    fail_windows: AtomicBool,
    ally_behavior: AtomicUsize,
    last_behavior: AtomicUsize,
    job_vm_memory_mib: Mutex<std::collections::HashMap<String, u64>>,
    queued: Arc<tokio::sync::Notify>,
    queue_release: Arc<tokio::sync::Semaphore>,
    queue_cancelled: tokio::sync::watch::Sender<bool>,
    last_hello_pause: Mutex<Option<Arc<FramePause>>>,
    have_pause: Arc<Mutex<Option<Arc<FramePause>>>>,
    run_pause: Arc<Mutex<Option<Arc<FramePause>>>>,
    endpoints: Mutex<Vec<crate::WindowsRunner>>,
    refused: Arc<Mutex<std::collections::HashMap<Uuid, TerminalRecord>>>,
    dispatches: Arc<Mutex<DispatchLog>>,
    move_queue: Option<Arc<queue_move::MoveQueue>>,
}

impl RoutingPeer {
    fn new(f: &Fixture) -> Arc<Self> {
        let mut linux_status = f.runner.runner_status();
        linux_status.status.rustc_version = "linux-toolchain".into();
        let mut windows_status = linux_status.clone();
        windows_status.status.rustc_version = "1.99.0-windows-baseline".into();
        windows_status.health.as_mut().unwrap().failed_job_units = Some(7);
        Arc::new(Self {
            visits: Mutex::new(Vec::new()),
            frames: Arc::new(Mutex::new(Vec::new())),
            platforms: vec!["windows".into()],
            echo: Some(Platform::Windows),
            module_state: f.scratch.join(format!("routing-state-{}", Uuid::now_v7())),
            linux_status,
            windows_status,
            cut_attaches: Arc::new(AtomicUsize::new(0)),
            fail_cancel_once: Arc::new(AtomicBool::new(false)),
            fail_windows: AtomicBool::new(false),
            ally_behavior: AtomicUsize::new(0),
            last_behavior: AtomicUsize::new(0),
            job_vm_memory_mib: Mutex::default(),
            queued: Arc::new(tokio::sync::Notify::new()),
            queue_release: Arc::new(tokio::sync::Semaphore::new(0)),
            queue_cancelled: tokio::sync::watch::channel(false).0,
            last_hello_pause: Mutex::default(),
            have_pause: Arc::default(),
            run_pause: Arc::default(),
            endpoints: Mutex::new(Vec::new()),
            refused: Arc::default(),
            dispatches: Arc::default(),
            move_queue: None,
        })
    }
    fn motor(self: &Arc<Self>, config: Config) -> Motor {
        Motor::with_connector(config, &self.module_state, self.clone()).unwrap()
    }
    fn assert_windows_only(&self) {
        let visits = self.visits.lock().unwrap();
        assert!(!visits.is_empty());
        for visit in visits.iter() {
            assert_eq!(visit.instance, "windows", "{visit:?}");
            assert_eq!(visit.root.as_deref(), Some(WINDOWS_ROOT), "{visit:?}");
        }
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
    fn connect_windows<'a>(
        &'a self,
        id: Uuid,
        runner: &'a crate::WindowsRunner,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + 'a>> {
        self.endpoints.lock().unwrap().push(runner.clone());
        self.connect_to(id, &runner.instance, Some(&runner.state_root))
    }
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
            id,
            instance: instance.into(),
            root: root.map(str::to_owned),
            at: tokio::time::Instant::now(),
        });
        let behavior = if instance == "ally-windows" {
            self.ally_behavior.load(Ordering::SeqCst)
        } else if instance == "windows" {
            self.last_behavior.load(Ordering::SeqCst)
        } else if instance == "macos-signing" {
            18
        } else {
            0
        };
        let windows = instance == "windows" || instance == "ally-windows";
        let macos = instance == "macos-signing";
        let offline = windows && self.fail_windows.load(Ordering::SeqCst);
        let platforms = if macos {
            vec!["macos".into()]
        } else if windows {
            self.platforms.clone()
        } else {
            Vec::new()
        };
        let echo = if macos {
            Some(Platform::Macos)
        } else if windows {
            self.echo.clone()
        } else {
            Some(Platform::Linux)
        };
        let status = if windows {
            self.windows_status.clone()
        } else {
            self.linux_status.clone()
        };
        let frames = self.frames.clone();
        let job_vm_memory_mib = self
            .job_vm_memory_mib
            .lock()
            .unwrap()
            .get(instance)
            .copied();
        let module_state = self.module_state.clone();
        let instance = instance.to_owned();
        let cut_attaches = self.cut_attaches.clone();
        let fail_cancel = self.fail_cancel_once.clone();
        let queued = self.queued.clone();
        let queue_release = self.queue_release.clone();
        let queue_cancelled = self.queue_cancelled.clone();
        let hello_pause = if instance == "windows" {
            self.last_hello_pause.lock().unwrap().take()
        } else {
            None
        };
        let have_pause = self.have_pause.clone();
        let run_pause = self.run_pause.clone();
        let refused = self.refused.clone();
        let dispatches = self.dispatches.clone();
        let move_queue = (instance == "windows")
            .then(|| self.move_queue.clone())
            .flatten();
        Box::pin(async move {
            if behavior == 1 {
                return std::future::pending().await;
            }
            if offline || behavior == 12 {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "windows peer offline",
                ));
            }
            let (client, mut peer) = tokio::io::duplex(65536);
            tokio::spawn(async move {
                assert!(matches!(
                    read_frame_async(&mut peer).await.unwrap(),
                    Some(Frame::Hello { .. })
                ));
                if let Some(pause) = &hello_pause {
                    pause.pause().await;
                }
                let hello = write_frame_async(
                    &mut peer,
                    &Frame::Hello {
                        return_paths: false,
                        return_chunked_max_bytes: None,
                        job_vm_memory_mib,
                        return_chunked: false,
                        queue_move: move_queue.as_ref().is_some_and(|queue| queue.capable),
                        sibling_paths: false,
                        protocol_version: PROTOCOL_VERSION,
                        started: true,
                        default_branch_tip: false,
                        gate_jobs: false,
                        platforms,
                    },
                )
                .await;
                if hello_pause.is_some() && hello.is_err() {
                    return;
                }
                hello.unwrap();
                while let Ok(Some(frame)) = read_frame_async(&mut peer).await {
                    frames.lock().unwrap().push(frame.clone());
                    match frame {
                        Frame::Have { .. } => {
                            let pause = have_pause.lock().unwrap().take();
                            if let Some(pause) = pause {
                                pause.pause().await;
                            }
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
                            let (caller, binding) = stored["jobs"]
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
                            if windows || macos {
                                assert_eq!(binding["direct_run_committed"], true);
                            }
                            assert_eq!(
                                run.platform,
                                if macos {
                                    Some(Platform::Macos)
                                } else {
                                    windows.then_some(Platform::Windows)
                                }
                            );
                            if windows {
                                dispatches.lock().unwrap().sent(
                                    Uuid::parse_str(caller).unwrap(),
                                    id,
                                    &instance,
                                );
                            }
                            let pause = run_pause.lock().unwrap().take();
                            if let Some(pause) = pause {
                                pause.pause().await;
                            }
                            if matches!(behavior, 2 | 13 | 17 | 20) {
                                dispatches.lock().unwrap().finished(id);
                                let _ = write_frame_async(
                                    &mut peer,
                                    &Frame::Refusal(Refusal {
                                        job_id: Some(id),
                                        transfer_id: None,
                                        reason: if behavior == 20 {
                                            RefusalReason::RunnerDraining
                                        } else {
                                            RefusalReason::RunnerFull
                                        },
                                        disk_full: None,
                                        retry_after_ms: None,
                                        detail: Some(
                                            if behavior == 2 {
                                                "windows_slot_busy"
                                            } else if behavior == 17 {
                                                "runner awaiting qualification"
                                            } else if behavior == 20 {
                                                "runner draining"
                                            } else {
                                                "job exceeds runner capacity"
                                            }
                                            .into(),
                                        ),
                                    }),
                                )
                                .await;
                                return;
                            }
                            if behavior == 3 {
                                return;
                            }
                            if let Some(queue) = &move_queue {
                                queue.admit(id);
                            }
                            let mut accepted = Accepted::new(id, 3);
                            accepted.platform = echo;
                            let _ = write_frame_async(&mut peer, &Frame::Accepted(accepted)).await;
                            if behavior == 4 {
                                let _ = write_frame_async(
                                    &mut peer,
                                    &Frame::Started {
                                        job_id: id,
                                        seq: 0,
                                        queue_wait_ms: 0,
                                        started_at_ms: 1,
                                        path_mapping: None,
                                    },
                                )
                                .await;
                            }
                            return;
                        }
                        Frame::Attach(request) => {
                            if let Some(queue) = &move_queue {
                                queue.follow(id, &mut peer, &dispatches).await;
                                return;
                            }
                            let retained = refused.lock().unwrap().get(&id).cloned();
                            if let Some(terminal) = retained {
                                let _ =
                                    write_frame_async(&mut peer, &Frame::Terminal(terminal)).await;
                                return;
                            }
                            if matches!(behavior, 8..=11 | 14..=16 | 19 | 21) {
                                let mut terminal = TerminalRecord::new(id, Outcome::RefusedBeforeStart {
                                    reason: if behavior == 8 { RefusalReason::WorkspaceSetupFailed }
                                        else if behavior == 14 { RefusalReason::Unreachable }
                                        else if behavior == 21 { RefusalReason::RunnerDraining }
                                        else { RefusalReason::RunnerFull },
                                }, 0, 0, 0).with_ran(match behavior {
                                    10 => Ran::Unknown("maybe".into()),
                                    11 => Ran::Remote,
                                    _ => Ran::None,
                                }).with_refusal_detail(if behavior == 19 {
                                    "runner awaiting qualification".into()
                                } else if behavior == 8 {
                                    format!(r"prepare job staging C:\ProgramData\MotorRunner\staging\{id}: windows_slot_busy")
                                } else { format!("windows_slot_busy: held by {id} since earlier") });
                                terminal.retry_after_ms = Some(6_000);
                                if behavior == 15 {
                                    terminal.ran = None;
                                }
                                if behavior == 16 {
                                    let _ = write_frame_async(
                                        &mut peer,
                                        &Frame::Started {
                                            job_id: id,
                                            seq: 0,
                                            queue_wait_ms: 0,
                                            started_at_ms: 1,
                                            path_mapping: None,
                                        },
                                    )
                                    .await;
                                }
                                refused.lock().unwrap().insert(id, terminal.clone());
                                dispatches.lock().unwrap().finished(id);
                                let _ =
                                    write_frame_async(&mut peer, &Frame::Terminal(terminal)).await;
                                return;
                            }
                            if matches!(behavior, 7 | QUEUED_UNTIL_CANCEL) {
                                let _ = write_frame_async(
                                    &mut peer,
                                    &Frame::Heartbeat {
                                        queue_wait_ms: Some(1_000),
                                        queue_status: None,
                                    },
                                )
                                .await;
                                queued.notify_one();
                                if behavior == QUEUED_UNTIL_CANCEL {
                                    let mut cancelled = queue_cancelled.subscribe();
                                    cancelled.wait_for(|cancelled| *cancelled).await.unwrap();
                                    dispatches.lock().unwrap().finished(id);
                                    let _ = write_frame_async(
                                        &mut peer,
                                        &Frame::Terminal(
                                            TerminalRecord::new(
                                                id,
                                                Outcome::Cancelled,
                                                0,
                                                1_234,
                                                0,
                                            )
                                            .with_ran(Ran::None),
                                        ),
                                    )
                                    .await;
                                    return;
                                }
                                queue_release.acquire().await.unwrap().forget();
                                dispatches.lock().unwrap().finished(id);
                                let _ = write_frame_async(
                                    &mut peer,
                                    &Frame::Started {
                                        job_id: id,
                                        seq: 0,
                                        queue_wait_ms: 1_000,
                                        started_at_ms: 1,
                                        path_mapping: None,
                                    },
                                )
                                .await;
                                let _ = write_frame_async(
                                    &mut peer,
                                    &Frame::Terminal(TerminalRecord::new(
                                        id,
                                        Outcome::Exit { code: 0 },
                                        0,
                                        0,
                                        0,
                                    )),
                                )
                                .await;
                                return;
                            }
                            if behavior == 6 {
                                std::future::pending::<()>().await;
                            }
                            if cut_attaches
                                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                                    n.checked_sub(1)
                                })
                                .is_ok()
                            {
                                assert_eq!(request.from_seq, 0);
                                let _ = write_frame_async(
                                    &mut peer,
                                    &Frame::Output(Output::new(
                                        0,
                                        OutputStream::Stdout,
                                        BytePayload(b"first".to_vec()),
                                    )),
                                )
                                .await;
                            } else if behavior == 18 {
                                dispatches.lock().unwrap().finished(id);
                                let _ = write_frame_async(
                                    &mut peer,
                                    &Frame::Terminal(
                                        TerminalRecord::new(
                                            id,
                                            Outcome::Exit { code: 0 },
                                            request.from_seq,
                                            0,
                                            0,
                                        )
                                        .with_ran(Ran::Remote),
                                    ),
                                )
                                .await;
                            } else {
                                dispatches.lock().unwrap().finished(id);
                                let _ =
                                    write_frame_async(&mut peer, &terminal(id, request.from_seq))
                                        .await;
                            }
                            return;
                        }
                        Frame::Cancel(_) => {
                            if fail_cancel.swap(false, Ordering::SeqCst) {
                                return;
                            }
                            let _ = write_frame_async(
                                &mut peer,
                                &Frame::CancelReply(CancelReply::new(id)),
                            )
                            .await;
                            if behavior == QUEUED_UNTIL_CANCEL {
                                queue_cancelled.send_replace(true);
                            }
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
                            let mut status = status;
                            if matches!(behavior, 5 | 7) {
                                status.status.queue_depth = 1;
                                status.health.as_mut().unwrap().queue_depth = 1;
                            }
                            if let Some(queue) = &move_queue {
                                status.status.queue_depth = queue.depth();
                                queue.probes.add_permits(1);
                            }
                            let _ = write_frame_async(&mut peer, &Frame::StatusReply(status)).await;
                            return;
                        }
                        Frame::Withdraw {
                            job_id,
                            reason,
                            spill,
                        } if move_queue.is_some() => {
                            assert_eq!(job_id, id);
                            assert!(!spill);
                            let queue = move_queue.as_ref().unwrap();
                            let reply = queue.withdraw(id, reason, &dispatches);
                            if let Some(outcome) = reply {
                                let _ =
                                    write_frame_async(&mut peer, &Frame::WithdrawReply { outcome })
                                        .await;
                            } else {
                                // Keep the connection open until the client's restart.
                                let _ = read_frame_async(&mut peer).await;
                            }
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

fn ordered(config: Config) -> Config {
    let key = ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    Config {
        windows_runners: vec![
            crate::WindowsRunner {
                name: "ally".into(),
                host: "192.0.2.41".into(),
                user: "runner".into(),
                host_key: key.clone(),
                instance: "ally-windows".into(),
                state_root: WINDOWS_ROOT.into(),
                ..Default::default()
            },
            crate::WindowsRunner {
                name: "build-server".into(),
                host: "192.0.2.42".into(),
                user: "runner".into(),
                host_key: key,
                instance: "windows".into(),
                state_root: WINDOWS_ROOT.into(),
                ..Default::default()
            },
        ],
        ..config
    }
}

fn ordered_with_memory(
    f: &Fixture,
    peer: &RoutingPeer,
    ally: Option<u64>,
    last: Option<u64>,
) -> Config {
    peer.job_vm_memory_mib.lock().unwrap().extend(
        [("ally-windows", ally), ("windows", last)]
            .into_iter()
            .filter_map(|(name, memory)| memory.map(|memory| (name.to_owned(), memory))),
    );
    Config {
        memory_sizes: true,
        ..ordered(f.config.clone())
    }
}

fn windows_memory_request(f: &Fixture) -> RunRequest {
    f.request("true")
        .with_platform(Platform::Windows)
        .with_memory_mib(16_384)
}

struct SigningFaultPeer {
    peer: Arc<RoutingPeer>,
    code: &'static str,
    hint: Option<u64>,
    late: bool,
    connected: AtomicBool,
    recovered: AtomicBool,
    faults: Mutex<Vec<tokio::time::Instant>>,
    attempts: Mutex<Vec<tokio::time::Instant>>,
    observed: tokio::sync::Notify,
}

impl SigningFaultPeer {
    fn motor(
        f: &Fixture,
        platform: Platform,
        code: &'static str,
        hint: Option<u64>,
        late: bool,
    ) -> (Arc<Self>, Motor) {
        let peer = RoutingPeer::new(f);
        peer.ally_behavior.store(18, Ordering::SeqCst);
        peer.last_behavior.store(18, Ordering::SeqCst);
        let mut config = ordered(f.config.clone());
        if platform == Platform::Macos {
            config.macos_runner = Some(crate::MacosRunner {
                host: "macos.example.invalid".into(),
                port: 22,
                user: "motor".into(),
                host_key: config.windows_runners[0].host_key.clone(),
                instance: "macos-signing".into(),
                state_root: "/Users/motor/state".into(),
            });
        }
        let fault = Arc::new(Self {
            peer,
            code,
            hint,
            late,
            connected: AtomicBool::new(false),
            recovered: AtomicBool::new(false),
            faults: Mutex::default(),
            attempts: Mutex::default(),
            observed: tokio::sync::Notify::new(),
        });
        let motor = Motor::with_connector(config, &fault.peer.module_state, fault.clone()).unwrap();
        (fault, motor)
    }
}

impl Connector for SigningFaultPeer {
    fn refusal(&self) -> Option<&'static str> {
        (!self.recovered.load(Ordering::SeqCst)
            && (!self.late || self.connected.load(Ordering::SeqCst)))
        .then_some(self.code)
    }

    fn retry_after_ms(&self, code: &str) -> Option<u64> {
        assert_eq!(code, self.code);
        self.faults
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        self.observed.notify_one();
        self.hint
    }

    fn connect(
        &self,
        _: Uuid,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + '_>> {
        panic!("signing tests must use an explicit runner endpoint")
    }

    fn connect_to<'a>(
        &'a self,
        id: Uuid,
        instance: &'a str,
        root: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + 'a>> {
        self.attempts
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        self.connected.store(true, Ordering::SeqCst);
        if !self.recovered.load(Ordering::SeqCst) {
            Box::pin(async { Err(io::Error::other("signing transport unavailable")) })
        } else {
            self.peer.connect_to(id, instance, root)
        }
    }
}

#[tokio::test]
async fn windows_and_macos_transient_signing_waits_for_hint_then_recovers() {
    for platform in [Platform::Windows, Platform::Macos] {
        for late in [false, true] {
            for code in ["runner_sign_unavailable", "runner_sign_invalid_response"] {
                let f = Fixture::new(Cut::None, 28).await;
                let (fault, motor) =
                    SigningFaultPeer::motor(&f, platform.clone(), code, Some(2_000), late);
                let mut request = f.request("true").with_platform(platform.clone());
                request.queue_wait_limit_s = Some(30);
                let stream = motor.run(request).unwrap();
                tokio::time::timeout(Duration::from_secs(10), fault.observed.notified())
                    .await
                    .unwrap();
                fault.recovered.store(true, Ordering::SeqCst);
                let records = tokio::time::timeout(Duration::from_secs(15), collect(stream))
                    .await
                    .unwrap();
                assert!(
                    matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::Exit { code: 0 })
                );
                let accepted: Vec<_> = records
                    .iter()
                    .filter_map(|record| match record {
                        StreamRecord::Accepted(accepted) => Some(accepted),
                        _ => None,
                    })
                    .collect();
                let [accepted] = accepted.as_slice() else {
                    panic!("expected one Accepted: {records:?}");
                };
                if platform == Platform::Macos {
                    assert_eq!(
                        serde_json::to_value(&accepted.placement).unwrap(),
                        json!({"provider": "first_party", "host": "macos-signing"})
                    );
                }
                let frames = fault.peer.frames.lock().unwrap();
                let runs: Vec<_> = frames
                    .iter()
                    .filter_map(|f| {
                        if let Frame::Run(run) = f {
                            Some(run)
                        } else {
                            None
                        }
                    })
                    .collect();
                assert_eq!(runs.len(), 1);
                assert!(
                    runs[0].queue_wait_limit_s <= 28,
                    "signing must spend the shared budget"
                );
                let first_fault = fault.faults.lock().unwrap()[0];
                let first_success = fault.peer.visits.lock().unwrap()[0].at;
                assert!(
                    first_success.duration_since(first_fault) >= Duration::from_secs(2),
                    "a different endpoint must not bypass the signing backoff"
                );
            }
        }
    }
}

#[tokio::test]
async fn windows_and_macos_transient_signing_exhausts_shared_budget() {
    for platform in [Platform::Windows, Platform::Macos] {
        for late in [false, true] {
            let f = Fixture::new(Cut::None, 28).await;
            let (fault, motor) = SigningFaultPeer::motor(
                &f,
                platform.clone(),
                "runner_sign_unavailable",
                Some(2_000),
                late,
            );
            let mut request = f.request("true").with_platform(platform.clone());
            request.queue_wait_limit_s = Some(3);
            let records = collect(motor.run(request).unwrap()).await;
            assert!(
                matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::RefusedBeforeStart { reason: RefusalReason::QueueWaitExceeded } && t.ran == Some(Ran::None))
            );
            assert!(fault.peer.frames.lock().unwrap().is_empty());
            assert!(!records
                .iter()
                .any(|r| matches!(r, StreamRecord::Accepted(_))));
            let attempts = fault.attempts.lock().unwrap();
            for pair in attempts.windows(2) {
                assert!(pair[1].duration_since(pair[0]) >= Duration::from_secs(2));
            }
        }
    }
}

#[tokio::test]
async fn windows_and_macos_nontransient_signing_is_an_immediate_typed_refusal() {
    for platform in [Platform::Windows, Platform::Macos] {
        for late in [false, true] {
            for code in [
                "runner_sign_unavailable",
                "runner_sign_missing",
                "runner_sign_grant_refused",
                "runner_credential_missing",
                "runner_credential_grant_refused",
            ] {
                let f = Fixture::new(Cut::None, 28).await;
                let (fault, motor) =
                    SigningFaultPeer::motor(&f, platform.clone(), code, None, late);
                let records = collect(
                    motor
                        .run(f.request("true").with_platform(platform.clone()))
                        .unwrap(),
                )
                .await;
                assert!(
                    matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::RefusedBeforeStart { reason: RefusalReason::RunnerAuthenticationFailed } && t.ran == Some(Ran::None) && t.refusal_detail() == Some(code) && t.retry_after_ms().is_none())
                );
                assert_eq!(fault.attempts.lock().unwrap().len(), usize::from(late));
                assert!(fault.peer.frames.lock().unwrap().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn ordered_windows_runners_prefer_first_and_persist_full_binding_across_restart() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let config = ordered(f.config.clone());
    let motor = peer.motor(config.clone());
    let mut request = f.request("true");
    request.platform = Some(Platform::Windows);
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    collect(stream).await;
    assert!(peer
        .visits
        .lock()
        .unwrap()
        .iter()
        .all(|v| v.instance == "ally-windows"));
    // The store keeps recent mutations in its journal, so read the durable
    // state (checkpoint plus journal), not the checkpoint file alone.
    let stored = crate::storage::durable_value(&peer.module_state).unwrap();
    assert_eq!(
        stored["jobs"][id.to_string()]["windows_runner"]["host"],
        "192.0.2.41"
    );
    drop(motor);
    let mut changed = config;
    changed.windows_runners.reverse();
    changed.windows_runners[1].host = "192.0.2.99".into();
    let motor = peer.motor(changed);
    peer.visits.lock().unwrap().clear();
    peer.endpoints.lock().unwrap().clear();
    assert_eq!(motor.job_status(id).await.unwrap().state, "ally-windows");
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    collect(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert!(peer
        .visits
        .lock()
        .unwrap()
        .iter()
        .all(|v| v.instance == "ally-windows"));
    assert!(peer
        .endpoints
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.host == "192.0.2.41"));
    let stored = crate::storage::durable_value(&peer.module_state).unwrap();
    assert_eq!(
        stored["jobs"][id.to_string()]["windows_runner"]["host"],
        "192.0.2.41"
    );
}

#[tokio::test]
async fn ordered_windows_unreachable_handshake_falls_through_within_three_seconds() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(1, Ordering::SeqCst);
    let motor = peer.motor(ordered(f.config.clone()));
    let mut request = f.request("true");
    request.platform = Some(Platform::Windows);
    collect(motor.run(request).unwrap()).await;
    let visits = peer.visits.lock().unwrap();
    assert_eq!(visits[0].instance, "ally-windows");
    assert!(visits.iter().skip(1).all(|v| v.instance == "windows"));
    // Time only the gap between the Ally attempt and the fallback connect.
    // Snapshot capture before the first connect slows down on a loaded host
    // and is not what this test is about.
    let fallback = visits[1].at.duration_since(visits[0].at);
    assert!(fallback >= Duration::from_secs(3), "{fallback:?}");
    assert!(fallback < Duration::from_secs(6), "{fallback:?}");
}

#[tokio::test]
async fn ordered_windows_memory_skips_small_and_unreported_runners() {
    for reported in [Some(8_192), None] {
        let f = Fixture::new(Cut::None, 28).await;
        let peer = RoutingPeer::new(&f);
        peer.ally_behavior.store(18, Ordering::SeqCst);
        peer.last_behavior.store(18, Ordering::SeqCst);
        let motor = peer.motor(ordered_with_memory(&f, &peer, reported, Some(16_384)));
        let stream = motor.run(windows_memory_request(&f)).unwrap();
        let id = stream.job_id;
        let records = collect(stream).await;
        assert!(
            matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::Exit { code: 0 }),
            "{records:?}",
        );
        assert_eq!(
            peer.dispatches.lock().unwrap().runs,
            [(id, id, String::from("windows"))]
        );
    }
}

#[tokio::test]
async fn ordered_windows_memory_queues_on_last_fitting_runner() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(7, Ordering::SeqCst);
    let motor = peer.motor(ordered_with_memory(&f, &peer, Some(16_384), Some(8_192)));
    let mut stream = motor.run(windows_memory_request(&f)).unwrap();
    assert_windows_queued(&peer, &mut stream).await;
    let id = stream.job_id;
    assert_eq!(
        peer.dispatches.lock().unwrap().runs,
        [(id, id, String::from("ally-windows"))]
    );
    peer.queue_release.add_permits(1);
    assert_windows_queue_completes(stream).await;
}

#[tokio::test]
async fn ordered_windows_memory_no_fit_refuses_without_upload() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let motor = peer.motor(ordered_with_memory(&f, &peer, Some(8_192), None));
    let records = collect(motor.run(windows_memory_request(&f)).unwrap()).await;
    let [StreamRecord::Terminal(terminal)] = records.as_slice() else {
        panic!("expected a refusal without acceptance: {records:?}");
    };
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RequestRejected
        }
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    let detail = terminal.refusal_detail().unwrap();
    for expected in ["16384 MiB", "ally: 8192 MiB", "build-server: unknown"] {
        assert!(detail.contains(expected), "{detail}");
    }
    assert!(
        peer.frames.lock().unwrap().is_empty(),
        "not even Have should be sent"
    );
}

#[tokio::test(start_paused = true)]
async fn ordered_windows_memory_unanswered_hello_keeps_placement_wait() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.last_behavior.store(1, Ordering::SeqCst);
    let motor = peer.motor(ordered_with_memory(&f, &peer, Some(8_192), Some(16_384)));
    let mut request = windows_memory_request(&f).with_progress(true);
    request.queue_wait_limit_s = Some(20);
    let mut stream = motor.run(request).unwrap();
    let id = stream.job_id;
    let expected = "needs 16384 MiB; no reachable Windows runner reports that much (ally 8192 MiB; build-server not answering)";
    let mut details = Vec::new();
    loop {
        let record = tokio::time::timeout(Duration::from_secs(25), stream.records.recv())
            .await
            .expect("Windows placement stopped reporting")
            .unwrap()
            .unwrap();
        match record {
            StreamRecord::Progress(progress) => {
                details.extend(progress.detail().map(str::to_owned));
                if progress.detail() == Some(expected) {
                    break;
                }
            }
            record => panic!("expected memory placement detail before {record:?}, saw {details:?}"),
        }
    }

    let visits = peer.visits.lock().unwrap().len();
    let status: Value = serde_json::from_slice(
        &response_bytes(crate::module::status_reply(&motor, &json!({"job_id":id})).await).await,
    )
    .unwrap();
    assert_eq!(status["state"], "queued");
    assert_eq!(status["waiting_on"], expected);
    assert_eq!(
        peer.visits.lock().unwrap().len(),
        visits,
        "status dialed a runner"
    );

    let records = collect(stream).await;
    details.extend(records.iter().filter_map(|record| match record {
        StreamRecord::Progress(progress) => progress.detail().map(str::to_owned),
        _ => None,
    }));
    assert!(
        details.iter().all(|detail| !detail.contains("free vCPUs")),
        "{details:?}"
    );
    let non_progress: Vec<_> = records
        .iter()
        .filter(|record| !matches!(record, StreamRecord::Progress(_)))
        .collect();
    let [StreamRecord::Terminal(terminal)] = non_progress.as_slice() else {
        panic!("expected one terminal: {non_progress:?}");
    };
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::QueueWaitExceeded
        }
    );
    // The refusal names what the job was still waiting for at the limit.
    assert_eq!(
        terminal.refusal_detail(),
        Some(format!("at the queue wait limit: {expected}").as_str())
    );
    assert!(peer.frames.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn windows_memory_wait_on_offline_fitting_runner_reports_no_placement() {
    // The small runner answers and is the job's first binding; the only runner
    // large enough refuses connections. Until a runner fits, status must not
    // name the small runner or ask either runner about the job.
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.last_behavior.store(12, Ordering::SeqCst);
    let motor = peer.motor(ordered_with_memory(&f, &peer, Some(8_192), Some(16_384)));
    let mut request = windows_memory_request(&f).with_progress(true);
    request.queue_wait_limit_s = Some(20);
    let mut stream = motor.run(request).unwrap();
    let id = stream.job_id;
    let expected = "needs 16384 MiB; no reachable Windows runner reports that much (ally 8192 MiB; build-server not answering)";
    loop {
        let record = tokio::time::timeout(Duration::from_secs(25), stream.records.recv())
            .await
            .expect("Windows placement stopped reporting")
            .unwrap()
            .unwrap();
        match record {
            StreamRecord::Progress(progress) if progress.detail() == Some(expected) => break,
            StreamRecord::Progress(_) => {}
            record => panic!("expected memory placement detail before {record:?}"),
        }
    }

    let visits = peer.visits.lock().unwrap().len();
    assert_unsent_status_json(&motor, id, expected).await;
    assert_eq!(
        peer.visits.lock().unwrap().len(),
        visits,
        "status dialed a runner"
    );

    let records = collect(stream).await;
    assert!(
        matches!(records.last(), Some(StreamRecord::Terminal(t))
        if t.ran == Some(Ran::None) && t.outcome == Outcome::RefusedBeforeStart { reason: RefusalReason::QueueWaitExceeded }),
        "{records:?}"
    );
    assert!(peer.frames.lock().unwrap().is_empty());
}

#[tokio::test]
async fn windows_no_memory_placement_progress_still_names_vcpus() {
    let f = Fixture::new(Cut::None, 28).await;
    let (fault, motor) = SigningFaultPeer::motor(
        &f,
        Platform::Windows,
        "runner_sign_unavailable",
        Some(20_000),
        false,
    );
    let mut stream = motor
        .run(
            f.request("true")
                .with_platform(Platform::Windows)
                .with_progress(true),
        )
        .unwrap();
    let id = stream.job_id;

    for _ in 0..2 {
        let record = tokio::time::timeout(Duration::from_secs(10), stream.records.recv())
            .await
            .expect("expected initial or timed placement progress")
            .unwrap()
            .unwrap();
        assert!(
            matches!(record, StreamRecord::Progress(ref progress)
            if progress.phase() == &ProgressPhase::PlacementWait
            && progress.detail() == Some("waiting for a host with 2 free vCPUs")),
            "{record:?}"
        );
    }
    let status = motor.job_status(id).await.unwrap();
    assert_eq!(status.state, "queued");
    assert_eq!(status.waiting_on.as_deref(), Some("a free Windows runner"));
    assert_unsent_status_json(&motor, id, "a free Windows runner").await;
    assert!(fault.peer.visits.lock().unwrap().is_empty());
    assert_windows_placement_cancelled(&motor, stream).await;
}

#[tokio::test(start_paused = true)]
async fn ordered_windows_placement_progress_names_busy_then_unreachable() {
    assert_windows_placement_progress(
        5,
        1,
        "waiting for a Windows runner (ally busy; narli not answering)",
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn ordered_windows_placement_progress_names_unreachable_then_busy() {
    assert_windows_placement_progress(
        1,
        2,
        "waiting for a Windows runner (ally not answering; narli busy)",
    )
    .await;
}

async fn assert_windows_placement_progress(ally_behavior: usize, last_behavior: usize, wait: &str) {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(ally_behavior, Ordering::SeqCst);
    peer.last_behavior.store(last_behavior, Ordering::SeqCst);
    let mut config = ordered(f.config.clone());
    config.windows_runners[1].name = "narli".into();
    let motor = peer.motor(config);
    let mut request = f
        .request("true")
        .with_platform(Platform::Windows)
        .with_progress(true);
    // The test handshake takes three seconds, but display updates are
    // rate-limited across phases. Allow several placement backoffs so one is reported.
    request.queue_wait_limit_s = Some(30);
    let records = collect(motor.run(request).unwrap()).await;
    let progress: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            StreamRecord::Progress(progress) => Some((progress.phase(), progress.detail())),
            _ => None,
        })
        .collect();
    assert!(
        progress.contains(&(&ProgressPhase::Connect, Some("connecting to a runner"))),
        "missing connection progress: {progress:?}"
    );
    assert!(
        progress.contains(&(&ProgressPhase::PlacementWait, Some(wait))),
        "missing placement detail {wait:?}: {progress:?}"
    );
}

#[tokio::test]
async fn ordered_windows_local_slot_reservation_falls_through_and_last_runner_queues() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(6, Ordering::SeqCst);
    peer.last_behavior.store(7, Ordering::SeqCst);
    let motor = peer.motor(ordered(f.config.clone()));
    let mut first = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    assert!(matches!(
        first.records.recv().await.unwrap().unwrap(),
        StreamRecord::Accepted(_)
    ));
    let mut queued = Vec::new();
    for _ in 0..2 {
        let mut stream = motor
            .run(f.request("true").with_platform(Platform::Windows))
            .unwrap();
        assert_windows_queued(&peer, &mut stream).await;
        let visits = peer.visits.lock().unwrap();
        let visits: Vec<_> = visits.iter().filter(|v| v.id == stream.job_id).collect();
        assert!(!visits.is_empty());
        assert!(visits.iter().all(|v| v.instance == "windows"));
        queued.push(stream);
    }
    peer.queue_release.add_permits(2);
    for stream in queued {
        assert_windows_queue_completes(stream).await;
    }
    drop(first);
}

async fn assert_windows_queued(peer: &RoutingPeer, stream: &mut crate::JobStream) {
    let records = &mut stream.records;
    tokio::time::timeout(Duration::from_secs(10), async {
        assert!(matches!(
            records.recv().await.unwrap().unwrap(),
            StreamRecord::Accepted(_)
        ));
        peer.queued.notified().await;
        assert!(matches!(
            records.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    })
    .await
    .expect("Windows job should be admitted and queue on the runner");
}

async fn assert_windows_queue_completes(stream: crate::JobStream) {
    let records = collect(stream).await;
    assert!(records.iter().any(|record| matches!(
        record,
        StreamRecord::Started(started) if started.queue_wait_ms == 1_000
    )));
    assert!(matches!(
        records.last(),
        Some(StreamRecord::Terminal(TerminalRecord {
            outcome: Outcome::Exit { code: 0 },
            ..
        }))
    ));
}

#[tokio::test]
async fn ordered_windows_both_busy_queue_on_last_runner_with_non_spill_budget() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(5, Ordering::SeqCst);
    peer.last_behavior.store(7, Ordering::SeqCst);
    let motor = peer.motor(ordered(f.config.clone()));
    let mut request = f.request("true").with_platform(Platform::Windows);
    request.timeout = Some(3_600);
    request.queue_wait_limit_s = None;
    let mut stream = motor.run(request).unwrap();
    assert_windows_queued(&peer, &mut stream).await;
    peer.ally_behavior.store(18, Ordering::SeqCst);
    // Acceptance keeps the job assigned to its runner unless a later refusal
    // proves the command never ran, even if another runner becomes available.
    tokio::time::sleep(Duration::from_secs(6)).await;
    {
        let visits = peer.visits.lock().unwrap();
        assert_eq!(visits[0].instance, "ally-windows");
        assert!(visits.iter().skip(1).all(|v| v.instance == "windows"));
        let frames = peer.frames.lock().unwrap();
        let runs: Vec<_> = frames
            .iter()
            .filter_map(|frame| match frame {
                Frame::Run(run) => Some(run),
                _ => None,
            })
            .collect();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].queue_wait_limit_s, 1_800);
        assert_eq!(runs[0].job_id, stream.job_id);
    }
    peer.queue_release.add_permits(1);
    assert_windows_queue_completes(stream).await;
    assert!(peer.dispatches.lock().unwrap().unresolved.is_empty());
}

#[tokio::test]
async fn ordered_windows_last_runner_admission_full_spends_shared_budget() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(5, Ordering::SeqCst);
    peer.last_behavior.store(13, Ordering::SeqCst);
    let motor = peer.motor(ordered(f.config.clone()));
    let mut request = f.request("true").with_platform(Platform::Windows);
    request.queue_wait_limit_s = Some(12);
    let records = collect(motor.run(request).unwrap()).await;
    assert!(matches!(
        records.last(),
        Some(StreamRecord::Terminal(TerminalRecord {
            outcome: Outcome::RefusedBeforeStart {
                reason: RefusalReason::QueueWaitExceeded
            },
            ran: Some(Ran::None),
            ..
        }))
    ));
    let dispatches = peer.dispatches.lock().unwrap();
    assert!(dispatches.runs.len() >= 2);
    assert!(dispatches.unresolved.is_empty());
}

#[tokio::test]
async fn ordered_windows_busy_refusal_resubmits_but_lost_ack_and_started_never_move() {
    for behavior in [2, 3, 4, 5] {
        let f = Fixture::new(Cut::None, 28).await;
        let peer = RoutingPeer::new(&f);
        peer.ally_behavior.store(behavior, Ordering::SeqCst);
        let motor = peer.motor(ordered(f.config.clone()));
        let mut request = f.request("true");
        request.platform = Some(Platform::Windows);
        let records = collect(motor.run(request).unwrap()).await;
        let visits = peer.visits.lock().unwrap();
        assert_eq!(visits[0].instance, "ally-windows");
        assert_eq!(
            visits.iter().any(|v| v.instance == "windows"),
            matches!(behavior, 2 | 5),
            "behavior {behavior}"
        );
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r, StreamRecord::Accepted(_)))
                .count(),
            usize::from(behavior != 3)
        );
    }
}

#[tokio::test]
async fn ordered_windows_awaiting_qualification_refusal_falls_through_without_failure() {
    for behavior in [17, 19] {
        let f = Fixture::new(Cut::None, 28).await;
        let peer = RoutingPeer::new(&f);
        peer.ally_behavior.store(behavior, Ordering::SeqCst);
        peer.last_behavior.store(18, Ordering::SeqCst);
        let motor = peer.motor(ordered(f.config.clone()));
        let records = collect(
            motor
                .run(f.request("true").with_platform(Platform::Windows))
                .unwrap(),
        )
        .await;
        let visits = peer.visits.lock().unwrap();
        assert_eq!(visits.first().unwrap().instance, "ally-windows");
        assert!(visits.iter().any(|visit| visit.instance == "windows"));
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(record, StreamRecord::Accepted(_)))
                .count(),
            1
        );
        assert!(
            matches!(records.last(), Some(StreamRecord::Terminal(t)) if matches!(t.outcome, Outcome::Exit { code: 0 }) && t.ran == Some(Ran::Remote))
        );
    }
}

#[tokio::test]
async fn ordered_windows_busy_slot_terminal_falls_through_for_old_and_new_reasons() {
    for behavior in [8, 9] {
        let f = Fixture::new(Cut::None, 28).await;
        let peer = RoutingPeer::new(&f);
        peer.ally_behavior.store(behavior, Ordering::SeqCst);
        peer.last_behavior.store(18, Ordering::SeqCst);
        let motor = peer.motor(ordered(f.config.clone()));
        let stream = motor
            .run(f.request("true").with_platform(Platform::Windows))
            .unwrap();
        let id = stream.job_id;
        let records = collect(stream).await;
        let visits = peer.visits.lock().unwrap();
        assert!(
            visits.iter().any(|v| v.instance == "windows"),
            "busy-slot refusal must try the next runner: {visits:?}"
        );
        let mapped = crate::storage::durable_value(&peer.module_state).unwrap()["jobs"]
            [id.to_string()]["build_server_job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(mapped, id.to_string());
        assert!(visits
            .iter()
            .filter(|v| v.instance == "windows")
            .all(|v| v.id.to_string() == mapped));
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r, StreamRecord::Accepted(_)))
                .count(),
            1
        );
        assert!(matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.job_id == id));
        let history = crate::storage::history::tests::records(&peer.module_state);
        assert_eq!(history.len(), 1, "the first runner's refusal is not final");
        let row = &history[0];
        assert_eq!(row["job_id"], id.to_string());
        assert_eq!(row["platform"], "windows");
        assert_eq!(row["place"], "build-server");
        assert_eq!(row["outcome"], serde_json::json!({"type":"exit","code":0}));
        println!("history sample: {row}");
    }
}

#[tokio::test]
async fn ordered_windows_zero_queue_budget_can_start_on_a_free_runner() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let motor = peer.motor(ordered(f.config.clone()));
    let mut request = f.request("true").with_platform(Platform::Windows);
    request.queue_wait_limit_s = Some(0);
    let records = collect(motor.run(request).unwrap()).await;
    assert!(records
        .iter()
        .any(|record| matches!(record, StreamRecord::Accepted(_))));
}

#[tokio::test]
async fn ordered_windows_busy_slot_without_proof_of_no_run_never_moves() {
    for behavior in [10, 11, 15, 16] {
        let f = Fixture::new(Cut::None, 28).await;
        let peer = RoutingPeer::new(&f);
        peer.ally_behavior.store(behavior, Ordering::SeqCst);
        let motor = peer.motor(ordered(f.config.clone()));
        let records = collect(
            motor
                .run(f.request("true").with_platform(Platform::Windows))
                .unwrap(),
        )
        .await;
        assert!(matches!(records.last(), Some(StreamRecord::Terminal(_))));
        assert!(peer
            .visits
            .lock()
            .unwrap()
            .iter()
            .all(|v| v.instance == "ally-windows"));
    }
}

#[tokio::test]
async fn ordered_windows_last_busy_slot_refusal_queues_with_fresh_ids_and_remaining_budget() {
    for behavior in [2, 8, 9, 14] {
        let f = Fixture::new(Cut::None, 28).await;
        let peer = RoutingPeer::new(&f);
        peer.ally_behavior.store(5, Ordering::SeqCst);
        peer.last_behavior.store(behavior, Ordering::SeqCst);
        let motor = peer.motor(ordered(f.config.clone()));
        let mut request = f.request("true").with_platform(Platform::Windows);
        request.queue_wait_limit_s = Some(30);
        let mut stream = motor.run(request).unwrap();
        wait_for_windows_runs(&peer, 1).await;
        if behavior != 2 {
            tokio::time::timeout(Duration::from_secs(10), async {
                while peer.refused.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        peer.last_behavior.store(7, Ordering::SeqCst);
        wait_for_windows_runs(&peer, 2).await;
        {
            let frames = peer.frames.lock().unwrap();
            let runs: Vec<_> = frames
                .iter()
                .filter_map(|frame| {
                    if let Frame::Run(run) = frame {
                        Some(run)
                    } else {
                        None
                    }
                })
                .collect();
            assert_ne!(
                runs[0].job_id, runs[1].job_id,
                "a retained refusal must never be replayed"
            );
            assert!(
                runs[1].queue_wait_limit_s <= 25,
                "the retry must spend the original budget"
            );
            assert!(runs[1].queue_wait_limit_s > 0);
            let visits = peer.visits.lock().unwrap();
            let first = visits
                .iter()
                .find(|visit| visit.id == runs[0].job_id && visit.instance == "windows")
                .unwrap();
            let retry = visits
                .iter()
                .find(|visit| visit.id == runs[1].job_id && visit.instance == "windows")
                .unwrap();
            let delay = if behavior == 2 { 5 } else { 6 };
            assert!(retry.at.duration_since(first.at) >= Duration::from_secs(delay));
        }
        peer.queued.notified().await;
        assert!(matches!(
            stream.records.recv().await.unwrap().unwrap(),
            StreamRecord::Accepted(_)
        ));
        peer.queue_release.add_permits(1);
        assert_windows_queue_completes(stream).await;
    }
}

async fn wait_for_windows_runs(peer: &RoutingPeer, count: usize) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if peer
                .frames
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| matches!(frame, Frame::Run(_)))
                .count()
                >= count
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Windows attempt should reach a runner within its retry budget");
}

#[tokio::test]
async fn ordered_windows_last_stopped_or_draining_revisits_first_when_free() {
    for behavior in [20, 21, 12, 1] {
        let f = Fixture::new(Cut::None, 28).await;
        let peer = RoutingPeer::new(&f);
        peer.ally_behavior.store(5, Ordering::SeqCst);
        peer.last_behavior.store(behavior, Ordering::SeqCst);
        let motor = peer.motor(ordered(f.config.clone()));
        let mut request = f.request("true").with_platform(Platform::Windows);
        request.queue_wait_limit_s = Some(30);
        let stream = motor.run(request).unwrap();
        let id = stream.job_id;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !peer
                .visits
                .lock()
                .unwrap()
                .iter()
                .any(|v| v.instance == "windows")
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        peer.ally_behavior.store(18, Ordering::SeqCst);
        let records = tokio::time::timeout(Duration::from_secs(15), collect(stream))
            .await
            .expect("a free first runner must be used within the shared budget");
        assert!(
            matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::Exit { code: 0 } && t.ran == Some(Ran::Remote)),
            "behavior {behavior}: {records:?}"
        );
        assert_eq!(
            records
                .iter()
                .filter(|r| matches!(r, StreamRecord::Accepted(_)))
                .count(),
            1
        );
        let dispatches = peer.dispatches.lock().unwrap();
        assert_eq!(dispatches.runs.last().unwrap().2, "ally-windows");
        assert_eq!(dispatches.runs.len(), if behavior <= 12 { 1 } else { 2 });
        assert!(dispatches.unresolved.is_empty());
        let stored = crate::storage::durable_value(&peer.module_state).unwrap();
        let job = &stored["jobs"][id.to_string()];
        assert_eq!(job["windows_runner"]["name"], "ally");
        if behavior > 12 {
            assert_ne!(job["build_server_job_id"], id.to_string());
            assert_eq!(
                job["build_server_job_id"],
                dispatches.runs.last().unwrap().1.to_string()
            );
        }
        let visits = peer.visits.lock().unwrap();
        let last = visits
            .iter()
            .rposition(|v| v.instance == "windows")
            .unwrap();
        assert!(visits[last + 1..]
            .iter()
            .all(|v| v.instance == "ally-windows"));
        assert!(visits[last + 1].at.duration_since(visits[last].at) >= Duration::from_secs(5));
    }
}

async fn assert_windows_placement_cancelled(motor: &Motor, stream: crate::JobStream) {
    let id = stream.job_id;
    let records = tokio::time::timeout(Duration::from_secs(2), async {
        motor.cancel(CancelRequest::new(id)).await.unwrap();
        collect(stream).await
    })
    .await
    .expect("placement cancellation must interrupt the current wait");
    assert!(matches!(records.as_slice(), [StreamRecord::Terminal(t)]
        if t.job_id == id && t.outcome == Outcome::Cancelled && t.ran == Some(Ran::None)));
}

async fn restart_in_windows_placement(f: &Fixture, peer: &Arc<RoutingPeer>) -> (Config, Uuid) {
    peer.fail_windows.store(true, Ordering::SeqCst);
    let config = ordered(f.config.clone());
    let motor = peer.motor(config.clone());
    let mut request = f.request("true").with_platform(Platform::Windows);
    request.queue_wait_limit_s = Some(30);
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    let storage = stream.storage();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let tried_last = peer
                .visits
                .lock()
                .unwrap()
                .iter()
                .any(|v| v.instance == "windows");
            if tried_last && storage.job(id).unwrap().windows_runner.unwrap().name == "ally" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("placement must rebind to the unreachable first runner for the next pass");
    // Dropping the stream in backoff stops the old submission without cancelling it.
    drop(storage);
    drop(stream);
    motor.close().await;
    let stored = crate::storage::durable_value(&peer.module_state).unwrap();
    assert!(stored["jobs"][id.to_string()]["local_terminal"].is_null());
    assert!(peer.dispatches.lock().unwrap().runs.is_empty());
    peer.visits.lock().unwrap().clear();
    (config, id)
}

#[tokio::test]
async fn ordered_windows_restart_cancels_unsent_placement_locally() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let (config, id) = restart_in_windows_placement(&f, &peer).await;
    let motor = peer.motor(config);

    tokio::time::timeout(Duration::from_secs(2), async {
        motor.cancel(CancelRequest::new(id)).await.unwrap();
        assert!(
            peer.visits.lock().unwrap().is_empty(),
            "cancel contacted an unreachable runner"
        );
        let records = collect(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert!(matches!(records.as_slice(), [StreamRecord::Terminal(t)]
            if t.job_id == id && t.outcome == Outcome::Cancelled && t.ran == Some(Ran::None)));
    })
    .await
    .expect("unsent placement must be cancelled locally");
    assert!(peer.visits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ordered_windows_restart_reattach_finishes_unsent_placement_locally() {
    let f = Fixture::new(Cut::None, 28).await;
    for pending_cancel in [false, true] {
        let peer = RoutingPeer::new(&f);
        let (config, id) = restart_in_windows_placement(&f, &peer).await;
        if pending_cancel {
            let storage = crate::storage::Storage::open(&peer.module_state).unwrap();
            storage.cancel(id, true).unwrap();
        }
        let motor = peer.motor(config);
        let stream = motor.attach(AttachRequest::new(id, 0)).unwrap();
        let storage = stream.storage();
        let records = tokio::time::timeout(Duration::from_secs(2), collect(stream))
            .await
            .expect("reattach must finish unsent placement without opening a connection");
        let expected = if pending_cancel {
            Outcome::Cancelled
        } else {
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::LostToRestart,
            }
        };
        assert!(matches!(records.as_slice(), [StreamRecord::Terminal(t)]
            if t.job_id == id && t.outcome == expected && t.ran == Some(Ran::None)));
        let job = storage.job(id).unwrap();
        assert!(!job.pending_cancel);
        assert_eq!(job.local_terminal.unwrap().outcome, expected);
        motor.cancel(CancelRequest::new(id)).await.unwrap();
        assert!(peer.visits.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn ordered_windows_restart_cancels_accepted_job_on_runner() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(5, Ordering::SeqCst);
    peer.last_behavior
        .store(QUEUED_UNTIL_CANCEL, Ordering::SeqCst);
    let config = ordered(f.config.clone());
    let motor = peer.motor(config.clone());
    let mut stream = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    let id = stream.job_id;
    assert_windows_queued(&peer, &mut stream).await;
    drop(stream);
    motor.close().await;
    peer.frames.lock().unwrap().clear();

    let motor = peer.motor(config);
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    let stream = motor.attach(AttachRequest::new(id, 0)).unwrap();
    let records = tokio::time::timeout(Duration::from_secs(2), collect(stream))
        .await
        .unwrap();
    assert!(matches!(records.as_slice(), [StreamRecord::Terminal(t)]
        if t.job_id == id && t.outcome == Outcome::Cancelled && t.queue_wait_ms == 1_234
            && t.ran == Some(Ran::None)));
    let frames = peer.frames.lock().unwrap();
    assert_eq!(
        frames
            .iter()
            .filter(|f| matches!(f, Frame::Cancel(c) if c.job_id == id))
            .count(),
        1
    );
    assert!(frames
        .iter()
        .any(|f| matches!(f, Frame::Attach(a) if a.job_id == id)));
    assert!(!frames.iter().any(|f| matches!(f, Frame::Run(_))));
}

#[tokio::test]
async fn macos_restart_cancels_unsent_placement_locally() {
    let f = Fixture::new(Cut::None, 28).await;
    let (fault, motor) = SigningFaultPeer::motor(
        &f,
        Platform::Macos,
        "runner_sign_unavailable",
        Some(20_000),
        false,
    );
    let stream = motor
        .run(f.request("true").with_platform(Platform::Macos))
        .unwrap();
    let id = stream.job_id;
    tokio::time::timeout(Duration::from_secs(10), fault.observed.notified())
        .await
        .unwrap();
    let status = motor.job_status(id).await.unwrap();
    assert_eq!(status.state, "queued");
    assert_eq!(status.waiting_on.as_deref(), Some("a free macOS runner"));
    assert_unsent_status_json(&motor, id, "a free macOS runner").await;
    assert!(fault.peer.visits.lock().unwrap().is_empty());
    drop(stream);
    motor.close().await;

    // Even removing the macOS runner from configuration cannot turn unsent
    // placement into a remote cancel.
    let motor = fault.peer.motor(f.config.clone());
    tokio::time::timeout(Duration::from_secs(2), async {
        motor.cancel(CancelRequest::new(id)).await.unwrap();
        let records = collect(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
        assert!(matches!(records.as_slice(), [StreamRecord::Terminal(t)]
            if t.job_id == id && t.outcome == Outcome::Cancelled && t.ran == Some(Ran::None)));
    })
    .await
    .unwrap();
    assert!(fault.peer.visits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ordered_windows_cancels_busy_unreachable_placement_during_handshake() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(5, Ordering::SeqCst);
    let hello = Arc::<FramePause>::default();
    *peer.last_hello_pause.lock().unwrap() = Some(hello.clone());
    let motor = peer.motor(ordered(f.config.clone()));
    let mut request = f.request("true").with_platform(Platform::Windows);
    request.queue_wait_limit_s = Some(30);
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    hello.wait_until_reached().await;
    let visits = peer.visits.lock().unwrap().len();

    assert_windows_placement_cancelled(&motor, stream).await;
    hello.release.notify_one();
    let replay = collect(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert!(matches!(replay.as_slice(), [StreamRecord::Terminal(t)]
        if t.job_id == id && t.outcome == Outcome::Cancelled && t.ran == Some(Ran::None)));
    let status = motor.job_status(id).await.unwrap();
    assert_eq!(status.state, "terminal");
    assert!(status
        .terminal
        .is_some_and(|t| t.outcome == Outcome::Cancelled));
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    assert_eq!(peer.visits.lock().unwrap().len(), visits);
    assert!(peer.dispatches.lock().unwrap().runs.is_empty());
}

#[tokio::test]
async fn ordered_windows_cancels_during_placement_backoff() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(5, Ordering::SeqCst);
    peer.last_behavior.store(12, Ordering::SeqCst);
    let motor = peer.motor(ordered(f.config.clone()));
    let mut request = f.request("true").with_platform(Platform::Windows);
    request.queue_wait_limit_s = Some(30);
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let reached_last = peer
                .visits
                .lock()
                .unwrap()
                .iter()
                .any(|v| v.instance == "windows");
            let stored = crate::storage::durable_value(&peer.module_state).unwrap();
            if reached_last && stored["jobs"][id.to_string()]["windows_runner"]["name"] == "ally" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first placement pass must have returned to the Ally for backoff");
    let visits = peer.visits.lock().unwrap().len();

    assert_windows_placement_cancelled(&motor, stream).await;
    assert_eq!(peer.visits.lock().unwrap().len(), visits);
    assert!(peer.dispatches.lock().unwrap().runs.is_empty());
}

#[tokio::test]
async fn ordered_windows_cancel_wins_before_run_commit() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let have = Arc::<FramePause>::default();
    *peer.have_pause.lock().unwrap() = Some(have.clone());
    let motor = peer.motor(ordered(f.config.clone()));
    let stream = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    have.wait_until_reached().await;

    // The runner is ready to receive a Run as soon as it answers Have.
    // Commit cancellation first, then let submission proceed to that boundary.
    let visits = peer.visits.lock().unwrap().len();
    motor
        .cancel(CancelRequest::new(stream.job_id))
        .await
        .unwrap();
    have.release.notify_one();
    let records = tokio::time::timeout(Duration::from_secs(2), collect(stream))
        .await
        .unwrap();
    assert!(matches!(records.as_slice(), [StreamRecord::Terminal(t)]
        if t.outcome == Outcome::Cancelled && t.ran == Some(Ran::None)));
    assert_eq!(peer.visits.lock().unwrap().len(), visits);
    assert!(peer.dispatches.lock().unwrap().runs.is_empty());
}

#[tokio::test]
async fn ordered_windows_cancel_reaches_accepted_queued_run() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(5, Ordering::SeqCst);
    peer.last_behavior
        .store(QUEUED_UNTIL_CANCEL, Ordering::SeqCst);
    let motor = peer.motor(ordered(f.config.clone()));
    let mut stream = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    assert_windows_queued(&peer, &mut stream).await;
    let id = stream.job_id;

    motor.cancel(CancelRequest::new(id)).await.unwrap();
    let records = tokio::time::timeout(Duration::from_secs(2), collect(stream))
        .await
        .unwrap();
    assert!(matches!(records.as_slice(), [StreamRecord::Terminal(t)]
        if t.job_id == id && t.outcome == Outcome::Cancelled && t.ran == Some(Ran::None)
            && t.queue_wait_ms == 1_234));
    let frames = peer.frames.lock().unwrap();
    assert_eq!(
        frames.iter().filter(|f| matches!(f, Frame::Run(_))).count(),
        1
    );
    assert_eq!(
        frames
            .iter()
            .filter(|f| matches!(f, Frame::Cancel(c) if c.job_id == id))
            .count(),
        1
    );
}

#[tokio::test]
async fn ordered_windows_run_commit_wins_until_runner_refuses() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(5, Ordering::SeqCst);
    peer.last_behavior.store(2, Ordering::SeqCst);
    let run = Arc::<FramePause>::default();
    *peer.run_pause.lock().unwrap() = Some(run.clone());
    let motor = peer.motor(ordered(f.config.clone()));
    let mut stream = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    run.wait_until_reached().await;
    let id = stream.job_id;

    // Until the paused runner responds to Run, only that runner can settle it.
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    assert!(matches!(
        stream.records.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    let visits = peer.visits.lock().unwrap().len();
    assert!(peer
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|f| matches!(f, Frame::Cancel(c) if c.job_id == id)));

    // The refusal proves no start. The previous CancelReply must not make the
    // placement loop forget that it has been asked to stop.
    run.release.notify_one();
    let records = tokio::time::timeout(Duration::from_secs(2), collect(stream))
        .await
        .unwrap();
    assert!(matches!(records.as_slice(), [StreamRecord::Terminal(t)]
        if t.outcome == Outcome::Cancelled && t.ran == Some(Ran::None)));
    assert_eq!(peer.visits.lock().unwrap().len(), visits);
    assert_eq!(peer.dispatches.lock().unwrap().runs.len(), 1);
}

#[tokio::test]
async fn ordered_windows_all_busy_recover_on_whichever_runner_frees() {
    for free_first in [true, false] {
        let f = Fixture::new(Cut::None, 28).await;
        let peer = RoutingPeer::new(&f);
        peer.ally_behavior.store(2, Ordering::SeqCst);
        peer.last_behavior.store(13, Ordering::SeqCst);
        let motor = peer.motor(ordered(f.config.clone()));
        let mut request = f.request("true").with_platform(Platform::Windows);
        request.queue_wait_limit_s = Some(30);
        let stream = motor.run(request).unwrap();
        wait_for_windows_runs(&peer, 2).await;
        if free_first {
            peer.ally_behavior.store(18, Ordering::SeqCst);
        } else {
            peer.last_behavior.store(18, Ordering::SeqCst);
        }
        let records = tokio::time::timeout(Duration::from_secs(15), collect(stream))
            .await
            .unwrap();
        assert!(
            matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::Exit { code: 0 })
        );
        let dispatches = peer.dispatches.lock().unwrap();
        assert_eq!(dispatches.runs.len(), if free_first { 3 } else { 4 });
        assert_eq!(
            dispatches.runs.last().unwrap().2,
            if free_first {
                "ally-windows"
            } else {
                "windows"
            }
        );
        assert!(dispatches.unresolved.is_empty());
    }
}

#[tokio::test]
async fn ordered_windows_retry_exhausts_budget_instead_of_refusing_unreachable() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(12, Ordering::SeqCst);
    peer.last_behavior.store(12, Ordering::SeqCst);
    let motor = peer.motor(ordered(f.config.clone()));
    let mut request = f.request("true").with_platform(Platform::Windows);
    request.queue_wait_limit_s = Some(18);
    let records = collect(motor.run(request).unwrap()).await;
    assert!(
        matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.outcome == Outcome::RefusedBeforeStart { reason: RefusalReason::QueueWaitExceeded } && t.ran == Some(Ran::None))
    );
    assert!(!records
        .iter()
        .any(|r| matches!(r, StreamRecord::Accepted(_))));
    assert!(peer.dispatches.lock().unwrap().runs.is_empty());
    let visits = peer.visits.lock().unwrap();
    let passes: Vec<_> =
        visits
            .iter()
            .map(|v| v.instance.as_str())
            .fold(Vec::new(), |mut passes, instance| {
                if passes.last().copied() != Some(instance) {
                    passes.push(instance);
                }
                passes
            });
    assert!(passes.starts_with(&["ally-windows", "windows", "ally-windows"]));
}

#[tokio::test]
async fn ordered_windows_restart_attaches_to_latest_retry_destination() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(9, Ordering::SeqCst);
    peer.last_behavior.store(7, Ordering::SeqCst);
    let config = ordered(f.config.clone());
    let motor = peer.motor(config.clone());
    let mut stream = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    assert_windows_queued(&peer, &mut stream).await;
    let id = stream.job_id;
    let stored = crate::storage::durable_value(&peer.module_state).unwrap();
    let latest: Uuid = stored["jobs"][id.to_string()]["build_server_job_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(latest, id);
    drop(stream);
    peer.queue_release.add_permits(1);
    motor.close().await;
    peer.visits.lock().unwrap().clear();
    let motor = peer.motor(config);
    let stream = motor.attach(AttachRequest::new(id, 0)).unwrap();
    peer.queued.notified().await;
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    peer.queue_release.add_permits(1);
    let records = collect(stream).await;
    assert!(matches!(records.last(), Some(StreamRecord::Terminal(t)) if t.job_id == id));
    assert!(peer
        .visits
        .lock()
        .unwrap()
        .iter()
        .all(|v| v.instance == "windows" && v.id == latest));
    assert_eq!(
        peer.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| matches!(frame, Frame::Run(_)))
            .count(),
        2
    );
}

#[tokio::test]
async fn ordered_windows_health_reports_each_runner_reachability_and_busy_state() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.ally_behavior.store(5, Ordering::SeqCst);
    let motor = peer.motor(ordered(f.config.clone()));
    let samples = motor.windows_health().await;
    assert_eq!(samples[0]["name"], "ally");
    assert_eq!(samples[0]["reachable"], true);
    assert_eq!(samples[0]["busy"], true);
    assert_eq!(samples[1]["name"], "build-server");
    assert_eq!(samples[1]["busy"], false);
    peer.ally_behavior.store(1, Ordering::SeqCst);
    let samples = motor.windows_health().await;
    assert_eq!(samples[0]["reachable"], false);
    assert_eq!(samples[0]["busy"], Value::Null);
    assert_eq!(samples[1]["reachable"], true);
}

#[test]
fn ordered_windows_config_defaults_are_omitted_and_first_runner_routes() {
    let config = Config::default();
    assert!(serde_json::to_value(&config)
        .unwrap()
        .get("windows_runners")
        .is_none());
    assert_eq!(
        serde_json::to_value(crate::WindowsRunner::default()).unwrap(),
        json!({})
    );
    let old = configured(config);
    let decoded: Config = serde_json::from_value(serde_json::to_value(&old).unwrap()).unwrap();
    assert_eq!(
        decoded.target(Some(&Platform::Windows)).unwrap().instance,
        "windows"
    );
    let new = ordered(Config::default());
    new.validate().unwrap();
    assert_eq!(
        new.target(Some(&Platform::Windows)).unwrap().instance,
        "ally-windows"
    );
    let mut bad = new.clone();
    bad.windows_runners[0].host_key.push_str("\nmalicious");
    assert!(bad.validate().is_err());
    let mut bad = new.clone();
    bad.windows_runners[0].max_concurrent = 0;
    assert!(bad.validate().is_err());
    let mut bad = new;
    bad.windows_runners[1].name = "ally".into();
    assert!(bad.validate().is_err());
}

fn ally_entry() -> serde_json::Value {
    serde_json::from_str(r#"{"name":"ally","host":"192.168.1.44","user":"motor-ssh","host_key":"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOQbca4geGC+qIj32MrwVGGuBxvSCm8EsEMRT41+YEW8","instance":"ally","state_root":"C:/ProgramData/MotorRunner/state"}"#).unwrap()
}

fn posix_windows_entry() -> serde_json::Value {
    let mut entry = ally_entry();
    entry["name"] = "build-server".into();
    entry["host"] = "build-server".into();
    entry["instance"] = "windows".into();
    entry["state_root"] = "/var/lib/motor-win/state".into();
    entry
}

#[test]
fn ordered_windows_config_accepts_ally_drive_root_and_mixed_posix_entries() {
    for entries in [
        vec![ally_entry()],
        vec![posix_windows_entry(), ally_entry()],
    ] {
        let config: Config = serde_json::from_value(serde_json::json!({
            "windows_runners": entries
        }))
        .unwrap();
        config.validate().unwrap();
        let ally = config.windows_runners.last().unwrap();
        assert_eq!(ally.name, "ally");
        assert_eq!(ally.state_root, "C:/ProgramData/MotorRunner/state");
        assert_eq!(ally.port, 22);
        assert_eq!(ally.max_concurrent, 1);
        assert!(!ally.state_root.contains(char::is_whitespace));
    }
}

#[test]
fn ordered_windows_config_refuses_unsafe_state_roots_with_entry_and_field() {
    for root in [
        r"C:\x",
        "C:/a/../b",
        "C:/a b",
        "1:/x",
        "C:x",
        "C:/a:b",
        "/a/../b",
        "C:/a\tb",
        "C:/a\nb",
        "C:/a;b",
        "C:/a&b",
        "C:/a|b",
        "C:/a$b",
        "C:/a`b",
        "C:/a'b",
        "C:/a\"b",
        "C:/a>b",
        "C:/a<b",
        "C:/a(b",
        "C:/a*b",
        "C:/a?b",
    ] {
        let mut entry = ally_entry();
        entry["state_root"] = root.into();
        let config: Config = serde_json::from_value(serde_json::json!({
            "windows_runners": [posix_windows_entry(), entry]
        }))
        .unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(
            error.starts_with("windows_runners[1] (ally): state_root "),
            "{root:?}: {error}"
        );
    }
}

#[test]
fn ordered_windows_config_names_every_invalid_entry_field() {
    for (field, value) in [
        ("name", serde_json::json!("bad name")),
        ("host", serde_json::json!("-option")),
        ("host", serde_json::json!("bad host")),
        ("user", serde_json::json!("-option")),
        ("user", serde_json::json!("bad user")),
        ("port", serde_json::json!(0)),
        ("instance", serde_json::json!("bad.instance")),
        ("instance", serde_json::json!("")),
        ("host_key", serde_json::json!("not a key")),
        (
            "host_key",
            serde_json::json!(format!("{}\n", ally_entry()["host_key"].as_str().unwrap())),
        ),
        ("max_concurrent", serde_json::json!(0)),
        ("max_concurrent", serde_json::json!(usize::MAX)),
    ] {
        let mut entry = ally_entry();
        entry[field] = value;
        let name = entry["name"].as_str().unwrap().to_owned();
        let config: Config = serde_json::from_value(serde_json::json!({
            "windows_runners": [posix_windows_entry(), entry]
        }))
        .unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(
            error.starts_with(&format!("windows_runners[1] ({name}): {field} ")),
            "{error}"
        );
    }
    let config: Config = serde_json::from_value(serde_json::json!({
        "windows_runners": [ally_entry(), ally_entry()]
    }))
    .unwrap();
    assert_eq!(
        config.validate().unwrap_err().to_string(),
        "windows_runners[1] (ally): name must be unique"
    );
    let mut macos = posix_windows_entry();
    macos.as_object_mut().unwrap().remove("name");
    macos["instance"] = "ally".into();
    macos["user"] = "motor".into();
    let config: Config = serde_json::from_value(serde_json::json!({
        "windows_runners": [posix_windows_entry(), ally_entry()],
        "macos_runner": macos
    }))
    .unwrap();
    assert_eq!(
        config.validate().unwrap_err().to_string(),
        "windows_runners[1] (ally): instance must differ from macos_runner.instance"
    );
}

fn write_job(
    peer: &RoutingPeer,
    id: Uuid,
    instance: Option<&str>,
    pending: bool,
    windows: Option<crate::WindowsRunner>,
) {
    fs::create_dir_all(&peer.module_state).unwrap();
    let mut job = json!({"queue_wait_limit_s":900,"pending_cancel":pending,"local_terminal":null});
    if let Some(instance) = instance {
        job["runner_instance"] = json!(instance);
    }
    if let Some(windows) = windows {
        job["windows_runner"] = json!(windows);
    }
    fs::write(
        peer.module_state.join("state.json"),
        serde_json::to_vec(&json!({"jobs":{id.to_string():job},"snapshots":{}})).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn a_terminal_windows_refusal_keeps_its_stored_followup_route() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let id = Uuid::now_v7();
    write_job(&peer, id, Some("windows"), false, Some(configured_runner()));
    {
        let storage = crate::storage::Storage::open(&peer.module_state).unwrap();
        storage
            .local_terminal(
                TerminalRecord::new(
                    id,
                    Outcome::RefusedBeforeStart {
                        reason: RefusalReason::RunnerFull,
                    },
                    0,
                    0,
                    0,
                )
                .with_ran(Ran::None),
            )
            .unwrap();
    }
    let motor = peer.motor(configured(f.config.clone()));
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    motor.job_status(id).await.unwrap();
    assert!(peer
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, Frame::Cancel(request) if request.job_id == id)));
    peer.assert_windows_only();
}

async fn response_bytes(result: io::Result<HandlerOutcome>) -> Vec<u8> {
    let HandlerOutcome::Response(bytes) = result.unwrap() else {
        panic!("expected response")
    };
    bytes
}

/// The agent status JSON of a Windows or macOS job no runner has received:
/// queued with `waiting_on`, and nothing that suggests a runner holds it. The
/// job is bound to a candidate runner from submission onward, so a `placement`
/// here would name a runner that never got the job.
async fn assert_unsent_status_json(motor: &Motor, id: Uuid, waiting_on: &str) {
    let status: Value = serde_json::from_slice(
        &response_bytes(crate::module::status_reply(motor, &json!({"job_id": id})).await).await,
    )
    .unwrap();
    assert_eq!(status["state"], "queued", "{status}");
    assert_eq!(status["waiting_on"], waiting_on, "{status}");
    for absent in [
        "placement",
        "placement_wait_ms",
        "queue_wait_ms",
        "runner_queue_wait_ms",
        "terminal",
    ] {
        assert!(
            status.get(absent).is_none_or(Value::is_null),
            "{absent} in {status}"
        );
    }
}

#[test]
fn bridge_commands_preserve_linux_bytes_and_include_windows_state_root() {
    let id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    let connector = SshConnector::new(configured(Config::default()));
    let linux = connector.command(id);
    let linux_args: Vec<_> = linux
        .as_std()
        .get_args()
        .map(|s| s.to_str().unwrap())
        .collect();
    assert_eq!(linux_args.last().unwrap(), &"~/.cargo/bin/motor-runner connect --instance main --job 00000000-0000-0000-0000-000000000001");
    let windows = connector.command_for(id, "windows", Some(WINDOWS_ROOT));
    let windows_args: Vec<_> = windows
        .as_std()
        .get_args()
        .map(|s| s.to_str().unwrap())
        .collect();
    assert_eq!(windows_args.last().unwrap(), &"~/.cargo/bin/motor-runner connect --instance windows --state-root /srv/build/motor-windows/windows/state --job 00000000-0000-0000-0000-000000000001");
    assert_eq!(
        &linux_args[..linux_args.len() - 1],
        &windows_args[..windows_args.len() - 1]
    );
}

#[tokio::test]
async fn unconfigured_windows_and_unknown_platforms_refuse_before_any_channel() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let hello_manifest =
        serde_json::to_value(crate::module::manifest_with_config("ck-motor", &f.config)).unwrap();
    assert!(!hello_manifest
        .to_string()
        .contains(crate::module::WINDOWS_CAPABILITY));
    let motor = peer.motor(f.config.clone());
    for platform in [Platform::Windows, Platform::Unknown("plan9".into())] {
        let name = serde_json::to_value(&platform)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
        let mut request = f.request("touch must-not-run").with_platform(platform);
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
        assert!(t.refusal_detail.as_ref().unwrap().contains(&name));
    }
    assert!(peer.visits.lock().unwrap().is_empty());
    assert!(!peer.module_state.join("spools").exists());
}

#[tokio::test]
async fn windows_hello_gate_refuses_old_peer_without_sending_run() {
    let f = Fixture::new(Cut::None, 28).await;
    let mut peer = RoutingPeer::new(&f);
    Arc::get_mut(&mut peer).unwrap().platforms.clear();
    let motor = peer.motor(configured(f.config.clone()));
    let records = collect(
        motor
            .run(
                f.request("touch must-not-run")
                    .with_platform(Platform::Windows),
            )
            .unwrap(),
    )
    .await;
    let StreamRecord::Terminal(t) = &records[0] else {
        panic!("{records:?}")
    };
    assert!(matches!(
        t.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::PlatformUnsupported
        }
    ));
    assert_eq!(t.ran, Some(Ran::None));
    assert!(t.refusal_detail.as_ref().unwrap().contains("windows"));
    assert!(
        peer.frames.lock().unwrap().is_empty(),
        "old peer must get no Have, Run or bundle"
    );
    peer.assert_windows_only();
}

#[tokio::test]
async fn windows_run_binding_echo_and_reconnect_survive_module_restart() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    peer.cut_attaches.store(1, Ordering::SeqCst);
    let config = configured(f.config.clone());
    let motor = peer.motor(config.clone());
    let stream = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    let id = stream.job_id;
    let records = collect(stream).await;
    let StreamRecord::Accepted(accepted) = &records[0] else {
        panic!("{records:?}")
    };
    assert_eq!(accepted.platform, Some(Platform::Windows));
    assert_eq!(accepted.queue_position, 3);
    assert_eq!(
        serde_json::to_value(&accepted.placement).unwrap(),
        json!({"provider": "first_party", "host": "build-server"})
    );
    assert!(records.iter().any(|r| matches!(r, StreamRecord::Output(_))));
    {
        let frames = peer.frames.lock().unwrap();
        let cursors: Vec<_> = frames
            .iter()
            .filter_map(|f| {
                if let Frame::Attach(a) = f {
                    Some(a.from_seq)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(cursors, vec![0, 1]);
    }
    let state = crate::storage::durable_value(&peer.module_state).unwrap();
    assert_eq!(state["jobs"][id.to_string()]["runner_instance"], "windows");
    drop(motor);
    let restarted = super::reopen_motor(|| {
        Motor::with_connector(config.clone(), &peer.module_state, peer.clone())
    })
    .await;
    collect(restarted.attach(AttachRequest::new(id, 1)).unwrap()).await;
    assert_eq!(restarted.job_status(id).await.unwrap().state, "windows");
    let reply: Value = serde_json::from_slice(
        &response_bytes(crate::module::status_reply(&restarted, &json!({"job_id":id})).await).await,
    )
    .unwrap();
    assert_eq!(reply["state"], "windows");
    restarted.cancel(CancelRequest::new(id)).await.unwrap();
    assert!(!restarted.pending(id));
    peer.assert_windows_only();
    assert!(peer.visits.lock().unwrap().iter().all(|v| v.id == id));
    assert!(
        f.jobs().is_empty(),
        "Linux runner must have no record for the Windows job"
    );
}

#[tokio::test]
async fn windows_wrong_or_absent_accepted_echo_is_forwarded_and_cancelled() {
    let f = Fixture::new(Cut::None, 28).await;
    for echo in [Some(Platform::Linux), None] {
        let mut peer = RoutingPeer::new(&f);
        Arc::get_mut(&mut peer).unwrap().echo = echo.clone();
        let motor = peer.motor(configured(f.config.clone()));
        let stream = motor
            .run(
                f.request("must-not-upload")
                    .with_platform(Platform::Windows),
            )
            .unwrap();
        let id = stream.job_id;
        let records = collect(stream).await;
        let StreamRecord::Accepted(accepted) = &records[0] else {
            panic!("{records:?}")
        };
        assert_eq!(accepted.platform, echo);
        let frames = peer.frames.lock().unwrap();
        assert!(frames
            .iter()
            .any(|f| matches!(f, Frame::Cancel(c) if c.job_id == id)));
        assert!(!frames
            .iter()
            .any(|f| matches!(f, Frame::BundleChunk { .. })));
        drop(frames);
        peer.assert_windows_only();
        drop(motor);
    }
}

#[tokio::test]
async fn linux_run_omits_platform_and_forwards_linux_echo() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let motor = peer
        .motor(configured(f.config.clone()))
        .test_fixture_direct_route();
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
    write_job(&peer, id, None, true, None);
    let motor = peer.motor(configured(f.config.clone()));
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
        write_job(&peer, id, Some(instance), true, None);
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
async fn detached_windows_cancel_retry_keeps_the_persisted_instance() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let id = Uuid::now_v7();
    write_job(&peer, id, Some("windows"), false, Some(configured_runner()));
    let motor = peer.motor(configured(f.config.clone()));
    peer.fail_cancel_once.store(true, Ordering::SeqCst);
    motor.cancel(CancelRequest::new(id)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while motor.pending(id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        peer.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| matches!(f, Frame::Cancel(c) if c.job_id == id))
            .count(),
        2
    );
    peer.assert_windows_only();
    assert!(f.jobs().is_empty());
}

#[tokio::test]
async fn platform_reports_select_windows_and_linux_uses_a_hosted_placeholder() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let motor = peer.motor(configured(f.config.clone()));
    for params in [json!({}), json!({"platform":"linux"})] {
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
            json!({"platform":"windows"}),
            serde_json::to_vec(&peer.windows_status.status).unwrap(),
        ),
        (
            json!({"platform":"windows","disk":true}),
            serde_json::to_vec(&peer.windows_status).unwrap(),
        ),
    ] {
        assert_eq!(
            response_bytes(crate::module::status_reply(&motor, &params).await).await,
            expected
        );
    }
    let visits = peer.visits.lock().unwrap();
    assert!(!visits
        .iter()
        .any(|v| v.instance == "e2e" && v.root.is_none()));
    assert!(visits
        .iter()
        .any(|v| v.instance == "windows" && v.root.as_deref() == Some(WINDOWS_ROOT)));
}

#[tokio::test]
async fn health_sampler_skips_direct_linux_and_keeps_windows_sampling() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let mut config = configured(f.config.clone());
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
                .is_some_and(|metrics| metrics["platforms"]["windows"]["status"] == "available")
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
    assert!(detail.contains("daemon running"), "{detail}");
    assert!(detail.contains("windows: available"), "{detail}");
    assert!(
        !detail.contains("unreachable") && !detail.contains("stale"),
        "{detail}"
    );
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["platforms"]["windows"]["status"], "available");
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
    assert!(!peer
        .visits
        .lock()
        .unwrap()
        .iter()
        .any(|visit| { visit.instance == config.runner_instance && visit.root.is_none() }));
    assert!(peer
        .visits
        .lock()
        .unwrap()
        .iter()
        .any(|visit| visit.instance == "windows"));
    assert!(peer
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| matches!(frame, Frame::Status)));
}

#[tokio::test(start_paused = true)]
async fn windows_reports_error_when_unconfigured_or_unreachable_without_linux_fallback() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let mut config = f.config.clone();
    for configured_windows in [false, true] {
        if configured_windows {
            config = configured(config);
            peer.fail_windows.store(true, Ordering::SeqCst);
        }
        let motor = if configured_windows {
            super::reopen_motor(|| {
                Motor::with_connector(config.clone(), &peer.module_state, peer.clone())
            })
            .await
        } else {
            peer.motor(config.clone())
        };
        assert!(
            crate::module::status_reply(&motor, &json!({"platform":"windows"}))
                .await
                .is_err()
        );
        if !configured_windows {
            assert!(peer.visits.lock().unwrap().is_empty());
        }
        drop(motor);
    }
    peer.assert_windows_only();
}

#[test]
fn applied_capabilities_advertise_windows_only_with_configured_runners() {
    for (config, expected) in [
        (Config::default(), false),
        (configured(Config::default()), true),
    ] {
        for network_routing in [false, true] {
            let mut config = config.clone();
            config.network_routing = network_routing;
            let manifest =
                serde_json::to_value(crate::module::manifest_with_config("ck-motor", &config))
                    .unwrap();
            let provides = manifest["capabilities"]["provides"].as_array().unwrap();
            assert_eq!(
                provides.contains(&json!(crate::module::WINDOWS_CAPABILITY)),
                expected
            );
            assert_eq!(
                provides.contains(&json!(crate::module::NETWORK_CAPABILITY)),
                network_routing
            );
            assert!(provides.contains(&json!(crate::module::CAPABILITY)));
            assert!(provides.contains(&json!(crate::module::RETURN_CAPABILITY)));
            assert!(provides.contains(&json!(crate::module::RETURN_CHUNKED_CAPABILITY)));
            assert!(provides.contains(&json!("bind-no-project/v1")));
            // The daemon refuses the module's HELLO if any capability breaks its
            // grammar, which would take down every runon, Linux included.
            for capability in provides {
                let capability = capability.as_str().unwrap();
                assert!(
                    subc_protocol::manifest::is_valid_capability_identifier(capability),
                    "daemon would refuse capability {capability}"
                );
            }
        }
    }
}

#[test]
fn network_routing_defaults_off_and_omits_the_legacy_config_key() {
    let mut value = serde_json::to_value(Config {
        runner_instance: "network-config-test".into(),
        ..Config::default()
    })
    .unwrap();
    assert!(value.get("network_routing").is_none());
    assert!(
        !serde_json::from_value::<Config>(value.clone())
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
            enabled.then_some(&json!(true))
        );
    }
}

#[tokio::test]
async fn hosted_switch_keeps_windows_on_its_direct_stored_route() {
    let f = Fixture::new(Cut::None, 28).await;
    let peer = RoutingPeer::new(&f);
    let mut config = configured(f.config.clone());
    config.broker_url = Some("https://unused.invalid".into());
    let vault = crate::hosted_salt::tests::FakeVault::new(None);
    let motor = peer
        .motor(config.clone())
        .with_module_secrets(vault.clone());
    let stream = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    let id = stream.job_id;
    let records = collect(stream).await;
    assert!(records
        .iter()
        .any(|r| matches!(r, StreamRecord::Accepted(_))));
    assert!(motor.hosted_state(id).is_none());
    vault.assert_untouched();
    drop(motor);
    let restarted = super::reopen_motor(|| {
        Motor::with_connector(config.clone(), &peer.module_state, peer.clone())
    })
    .await;
    collect(restarted.attach(AttachRequest::new(id, 0)).unwrap()).await;
    restarted.cancel(CancelRequest::new(id)).await.unwrap();
    assert_eq!(restarted.job_status(id).await.unwrap().state, "windows");
    peer.assert_windows_only();
}
