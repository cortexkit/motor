use super::*;
use crate::windows::{prep, vm::UnitChild, WindowsBackend};
use motor_winagent::{Frame as AgentFrame, Peer, Session, Stream};
use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::{net::UnixStream, process::ExitStatusExt},
    sync::atomic::AtomicBool,
};

// These tests skip startup account and ACL checks, which windows_instance.rs
// covers separately. Preparation, VM ownership and socket I/O still use the
// production backend with fake systemd commands and a fake guest agent.
#[test]
fn source_plan_uses_accepted_regular_files_and_exact_cwd_returns() {
    let f = Fixture::new();
    let (mut request, _) = f.run("true");
    request.cwd = format!("{}/nested", request.workspace_key);
    request.return_paths = vec![
        format!("{}/RETURN.rs", request.cwd),
        format!("{}/directory", request.cwd),
    ];
    let prefix = format!("m{}", request.workspace_key);
    // Symlinks and generated files are absent from the accepted regular set.
    let regular = [
        "root.rs",
        "nested/return.rs",
        "nested/directory/child.rs",
        "node_modules/tracked.js",
        "nested/source.rs",
    ]
    .map(|name| format!("{prefix}/{name}"))
    .into_iter()
    .chain(["m/sibling/keep.rs".into()])
    .collect();
    let selection = prep::source_plan(&regular, &request).unwrap();
    let mut expected: Vec<_> = ["nested/directory/child.rs", "nested/source.rs", "root.rs"]
        .map(|path| format!("{}/{path}", request.workspace_key.trim_start_matches('/')))
        .into();
    expected.push("sibling/keep.rs".into());
    expected.sort();
    assert_eq!(selection.plan.files, expected);
    assert_eq!(selection.unprotected_count, 1);
    assert_eq!(
        selection.unprotected_examples,
        [format!("{prefix}/node_modules/tracked.js")]
    );
    let collision = [format!("{prefix}/A"), format!("{prefix}/a")].into();
    assert!(prep::source_plan(&collision, &request).is_err());
}

#[test]
fn source_plan_accounts_for_skipped_siblings_and_exact_return_exemptions() {
    let f = Fixture::new();
    let (mut request, _) = f.run("true");
    request.return_paths = vec![format!("{}/node_modules/returned", request.workspace_key)];
    let returned = format!("m{}/node_modules/returned", request.workspace_key);
    let complete = prep::source_plan(
        &[returned.clone(), "m/sibling/source.rs".into()].into(),
        &request,
    )
    .unwrap();
    assert_eq!(complete.unprotected_count, 0);
    assert_eq!(complete.plan.files, ["sibling/source.rs"]);
    let regular = std::iter::once(returned)
        .chain((0..7).map(|i| format!("m/sibling/node_modules/tracked-{i}")))
        .collect();
    let partial = prep::source_plan(&regular, &request).unwrap();
    assert_eq!(partial.unprotected_count, 7);
    assert_eq!(partial.unprotected_examples.len(), 5);
    assert!(partial.plan.files.is_empty());
}

#[test]
fn source_plan_refuses_aggregate_limit_with_named_reason() {
    let f = Fixture::new();
    let (request, _) = f.run("true");
    let regular = (0..=motor_winagent::source_seal::MAX_SOURCE_FILES)
        .map(|i| format!("m/sibling/file-{i}"))
        .collect();
    let error = prep::source_plan(&regular, &request)
        .err()
        .expect("oversized source plan must be refused");
    assert!(error
        .to_string()
        .contains(motor_winagent::source_seal::PLAN_LIMIT_REASON));
}

struct FakeHost;
impl Backend for FakeHost {
    fn materialize(&self, c: &Config, t: &Trees, s: &Setup) -> io::Result<Prepared> {
        WindowsBackend.materialize(c, t, s)
    }
    fn launch(
        &self,
        c: &Config,
        t: &Trees,
        s: &Setup,
        p: &Prepared,
        w: u32,
    ) -> io::Result<backend::Launch> {
        WindowsBackend.launch(c, t, s, p, w)
    }
    fn cancel(&self, c: &Config, j: &Job, hard: bool) -> io::Result<()> {
        WindowsBackend.cancel(c, j, hard)
    }
    fn unit_alive(
        &self,
        c: &Config,
        p: Option<platform::ProcessIdentity>,
    ) -> io::Result<Option<bool>> {
        WindowsBackend.unit_alive(c, p)
    }
    fn collect_changes(
        &self,
        config: &Config,
        t: &Trees,
        j: &Job,
    ) -> io::Result<Option<Vec<String>>> {
        WindowsBackend.collect_changes(config, t, j)
    }
    fn reconcile(&self, c: &Config, j: &[Job]) -> io::Result<Vec<Uuid>> {
        WindowsBackend.reconcile(c, j)
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    ClockSetFailed,
    None,
    Hello,
    Transfer,
    SlowTransfer,
    Start,
    RejectStart,
    Collect,
    Dismount,
    DismountOnce,
    CacheGrantMissingOnce,
    CacheGrantMissingAlways,
    // The guest's RAW-disk initialization fails part-way on the first boot
    // only, leaving a disk that is no longer RAW but holds no NTFS volume.
    CacheInitFailedOnce,
    CacheInitFailed,
    UnitExit,
    Silent,
    FloodOutput,
    Oversized,
    Malformed,
    Nonce,
    Version,
    SealAck,
    Order,
    CollectOversized,
    DirtyDismount,
    BadUnitExit,
    DismountAtUnitExit,
    ClosedDismountAtUnitExit,
    ClosedAtUnitExit,
    TruncatedDismountAtUnitExit,
}
struct ExitReply {
    port: UnixStream,
    bytes: Vec<u8>,
    close: bool,
}
#[derive(Default)]
struct Agent {
    starts: AtomicU64,
    stops: AtomicU64,
    phase: AtomicU64,
    phase_changed: tokio::sync::Notify,
    host_phase: AtomicU64,
    unit_exit_checked: AtomicBool,
    clock: AtomicU64,
    tree: Mutex<Vec<u8>>,
    env: Mutex<BTreeMap<String, String>>,
    returns: Mutex<Option<motor_winagent::returned::Request>>,
    sealed: Mutex<Vec<String>>,
    units: Mutex<Vec<Vec<String>>>,
    exit_reply: Mutex<Option<ExitReply>>,
}
impl Agent {
    fn reached(&self, phase: u64) {
        self.phase.store(phase, Ordering::SeqCst);
        self.phase_changed.notify_one();
    }
}
struct FakeChild {
    exit_code: i32,
    host_port: Option<UnixStream>,
    done: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<UnixStream>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    agent: Arc<Agent>,
}
impl UnitChild for FakeChild {
    fn agent_stream(&mut self) -> Option<UnixStream> {
        self.host_port.take()
    }
    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        if let Some(mut reply) = self.agent.exit_reply.lock().unwrap().take() {
            // This check follows a WouldBlock read. Publish the guest's last
            // bytes and its exit together to force the read/exit race without
            // relying on thread scheduling or elapsed time.
            reply.port.write_all(&reply.bytes)?;
            if reply.close {
                reply.port.shutdown(Shutdown::Write)?;
            }
            self.done.store(true, Ordering::SeqCst);
        }
        if self.agent.phase.load(Ordering::SeqCst) == 8 {
            self.agent.unit_exit_checked.store(true, Ordering::SeqCst);
        }
        Ok(self
            .done
            .load(Ordering::SeqCst)
            .then(|| std::process::ExitStatus::from_raw(self.exit_code << 8)))
    }
    fn stop(&mut self) -> io::Result<()> {
        self.agent.stops.fetch_add(1, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        if let Some(socket) = &*self.socket.lock().unwrap() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
        Ok(())
    }
}
fn stall(agent: &Agent, stop: &AtomicBool, phase: u64) {
    agent.reached(phase);
    while !stop.load(Ordering::SeqCst) {
        std::thread::park_timeout(Duration::from_millis(2));
    }
}
fn archive(name: &str, bytes: &[u8]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(bytes.len() as u64);
    header.set_cksum();
    builder.append_data(&mut header, name, bytes).unwrap();
    builder.into_inner().unwrap()
}
fn output(code: i32, stdout: Vec<u8>, stderr: Vec<u8>) -> std::process::Output {
    std::process::Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout,
        stderr,
    }
}
fn configure(f: &Fixture, fault: Fault, code: u32) -> (Config, Arc<Agent>) {
    let mut c = super::windows_instance::config(f);
    c.windows_socket_pair = true;
    let agent = Arc::new(Agent::default());
    let clock = agent.clone();
    c.windows_clock = Some(Arc::new(move || clock.clock.load(Ordering::SeqCst)));
    let phases = agent.clone();
    c.windows_phase = Some(Arc::new(move |phase| {
        phases.host_phase.store(
            match phase {
                motor_winagent::Phase::Running => 5,
                motor_winagent::Phase::UnitExit => 8,
                _ => 0,
            },
            Ordering::SeqCst,
        );
    }));
    c.systemd_command = Some(Arc::new(|args| {
        Ok(output(
            0,
            if args.first() == Some(&"show") {
                b"LoadState=not-found\nActiveState=inactive\nSubState=dead\n".to_vec()
            } else {
                Vec::new()
            },
            Vec::new(),
        ))
    }));
    c.windows_command = Some(Arc::new(|program, args| {
        if program.ends_with("rustup") {
            return Ok(output(0, b"/toolchain/bin/cargo\n".to_vec(), Vec::new()));
        }
        if program.ends_with("qemu-img") {
            if args.first().is_some_and(|arg| arg == "info") {
                return Ok(output(
                    0,
                    br#"{"actual-size":20,"virtual-size":100}"#.to_vec(),
                    Vec::new(),
                ));
            }
            let disk = if args.len() > 5 {
                args.last().unwrap()
            } else {
                &args[3]
            };
            fs::write(disk, b"fake qcow2")?;
        }
        if args.iter().any(|s| s == "windows-prepare") {
            assert!(args.iter().any(|s| s == "--property=User=motor-prep"));
            for property in [
                "--property=Slice=motor-jobs.slice",
                "--property=OOMScoreAdjust=900",
                "--property=OOMPolicy=kill",
            ] {
                assert!(args.iter().any(|s| s == property), "missing {property}");
            }
            assert!(args.iter().any(|s| s == "--pipe"));
            assert!(!args.iter().any(|s| s.contains("PrivateNetwork")));
            let plan = Path::new(args.last().unwrap());
            let prepared = prep::execute_with_fetch(plan, |cmd| {
                let args = cmd
                    .get_args()
                    .map(|s| s.to_str().unwrap())
                    .collect::<Vec<_>>();
                assert!(
                    !args.iter().any(|arg| arg.starts_with("--target")),
                    "prep must fetch crates for every locked platform: {args:?}"
                );
                assert!(args.contains(&"--locked"));
                let home = cmd
                    .get_envs()
                    .find(|(k, _)| *k == "CARGO_HOME")
                    .unwrap()
                    .1
                    .unwrap();
                let home = Path::new(home);
                for (name, data) in [
                    ("registry/index/cache/index", b"index".as_slice()),
                    ("registry/cache/crates.io/pkg.crate", b"crate".as_slice()),
                    ("git/db/mirror/HEAD", b"git".as_slice()),
                    ("git/checkouts/mirror/src/lib.rs", b"checkout".as_slice()),
                ] {
                    fs::create_dir_all(home.join(name).parent().unwrap())?;
                    fs::write(home.join(name), data)?;
                }
                Ok(())
            });
            if let Err(error) = prepared {
                return Ok(output(
                    1,
                    Vec::new(),
                    format!("{}\n", crate::windows::prep_error::error_line(&error)).into_bytes(),
                ));
            }
        }
        Ok(output(0, Vec::new(), Vec::new()))
    }));
    let captured = agent.clone();
    c.windows_vm = Some(Arc::new(move |args, nonce, path| {
        captured.units.lock().unwrap().push(args.to_vec());
        let fault = if matches!(
            fault,
            Fault::DismountOnce | Fault::CacheGrantMissingOnce | Fault::CacheInitFailedOnce
        ) {
            if captured.units.lock().unwrap().len() == 1 {
                match fault {
                    Fault::DismountOnce => Fault::Dismount,
                    Fault::CacheInitFailedOnce => Fault::CacheInitFailed,
                    _ => Fault::CacheGrantMissingAlways,
                }
            } else {
                Fault::None
            }
        } else {
            fault
        };
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let socket = Arc::new(Mutex::new(None));
        let (d, s, p, a) = (done.clone(), stop.clone(), socket.clone(), captured.clone());
        let nonce = nonce.to_owned();
        let _ = path;
        let (host_port, mut port) = UnixStream::pair()?;
        let thread = std::thread::spawn(move || {
            if fault == Fault::Hello {
                stall(&a, &s, 1);
                return;
            }
            *p.lock().unwrap() = Some(port.try_clone().unwrap());
            let mut session = Session::new(Peer::Agent, &nonce).unwrap();
            let result = (|| -> io::Result<()> {
                if fault == Fault::Oversized {
                    port.write_all(&((motor_winagent::MAX_FRAME_BYTES + 1) as u32).to_be_bytes())?;
                    stall(&a, &s, 1);
                    return Ok(());
                }
                if fault == Fault::Malformed {
                    port.write_all(&[0, 0, 0, 1, b'!'])?;
                    stall(&a, &s, 1);
                    return Ok(());
                }
                if fault == Fault::Nonce || fault == Fault::Version {
                    motor_winagent::write_frame(
                        &mut port,
                        &AgentFrame::Hello {
                            version: if fault == Fault::Version {
                                5
                            } else {
                                motor_winagent::PROTOCOL_VERSION
                            },
                            nonce: if fault == Fault::Nonce {
                                "wrong".into()
                            } else {
                                nonce.clone()
                            },
                        },
                    )?;
                    stall(&a, &s, 1);
                    return Ok(());
                }
                if fault == Fault::Order {
                    motor_winagent::write_frame(
                        &mut port,
                        &AgentFrame::Output {
                            stream: Stream::Stdout,
                            bytes: vec![1],
                        },
                    )?;
                    stall(&a, &s, 1);
                    return Ok(());
                }
                session.send(
                    &mut port,
                    &AgentFrame::Hello {
                        version: motor_winagent::PROTOCOL_VERSION,
                        nonce,
                    },
                )?;
                assert!(matches!(
                    session.receive(&mut port)?,
                    Some(AgentFrame::SyncClock { .. })
                ));
                if fault == Fault::ClockSetFailed {
                    session.send(
                        &mut port,
                        &AgentFrame::ClockFailed {
                            reason: motor_winagent::clock::Refusal::SetSystemTimeFailed,
                        },
                    )?;
                    stall(&a, &s, 2);
                    return Ok(());
                }
                session.send(
                    &mut port,
                    &AgentFrame::ClockSynchronized { correction_ms: 0 },
                )?;
                if fault == Fault::CacheGrantMissingAlways {
                    session.send(
                        &mut port,
                        &AgentFrame::CacheFailed {
                            failure: motor_winagent::cache_steps::CacheFailure {
                                step: motor_winagent::cache_steps::CacheStep::VolumeAcl,
                                elapsed_ms: 1,
                                message: "VolumeAcl: cache_grant_missing".into(),
                                completed: Vec::new(),
                            },
                        },
                    )?;
                    stall(&a, &s, 2);
                    return Ok(());
                }
                if fault == Fault::CacheInitFailed {
                    session.send(
                        &mut port,
                        &AgentFrame::CacheFailed {
                            failure: motor_winagent::cache_steps::CacheFailure {
                                step: motor_winagent::cache_steps::CacheStep::InitializeRaw,
                                elapsed_ms: 36_494,
                                message: "native storage step timed out".into(),
                                completed: Vec::new(),
                            },
                        },
                    )?;
                    stall(&a, &s, 2);
                    return Ok(());
                }
                session.send(
                    &mut port,
                    &AgentFrame::CacheMounted {
                        timings: motor_winagent::CacheTimings {
                            disk_selection_ms: 23,
                            ..Default::default()
                        },
                    },
                )?;
                let command = loop {
                    match session.receive(&mut port)?.unwrap() {
                        AgentFrame::ReceiveTree { bytes } => {
                            a.tree.lock().unwrap().extend(bytes);
                            if fault == Fault::SlowTransfer {
                                a.clock.fetch_add(5_000, Ordering::SeqCst);
                            }
                        }
                        AgentFrame::TreeEnd { command } => break command,
                        _ => unreachable!(),
                    }
                };
                *a.env.lock().unwrap() = command.env.clone();
                if fault == Fault::Transfer {
                    stall(&a, &s, 2);
                    return Ok(());
                }
                session.send(&mut port, &AgentFrame::TreeReceived {})?;
                a.reached(3);
                let mut gate = session.receive(&mut port)?.unwrap();
                let returns = if let AgentFrame::RequestReturns { request } = gate {
                    *a.returns.lock().unwrap() = Some(request.clone());
                    gate = session.receive(&mut port)?.unwrap();
                    Some(request)
                } else {
                    None
                };
                loop {
                    match gate {
                        AgentFrame::SealSource { files } => a.sealed.lock().unwrap().extend(files),
                        AgentFrame::SealSourceEnd { identity, count } => {
                            if fault == Fault::SealAck {
                                motor_winagent::write_frame(
                                    &mut port,
                                    &AgentFrame::SourceSealed {
                                        identity,
                                        count: count + 1,
                                    },
                                )?;
                                return Ok(());
                            }
                            session
                                .send(&mut port, &AgentFrame::SourceSealed { identity, count })?;
                            break;
                        }
                        _ => panic!("expected source seal plan"),
                    }
                    gate = session.receive(&mut port)?.unwrap();
                }
                gate = session.receive(&mut port)?.unwrap();
                assert_eq!(gate, AgentFrame::Start {});
                if fault == Fault::Start {
                    stall(&a, &s, 4);
                    return Ok(());
                }
                if fault == Fault::RejectStart {
                    motor_winagent::write_frame(&mut port, &AgentFrame::exit(9))?;
                    stall(&a, &s, 4);
                    return Ok(());
                }
                session.send(&mut port, &AgentFrame::Started {})?;
                a.starts.fetch_add(1, Ordering::SeqCst);
                if fault == Fault::Silent {
                    stall(&a, &s, 5);
                    return Ok(());
                }
                if fault == Fault::FloodOutput {
                    // Keep all 96 distinguishable byte runs, but pack two into
                    // each frame: every frame incurs a chunk and durable index
                    // update. 48 frames per stream still overfill the 32-slot
                    // output queues while storage is paused.
                    for sequence in (0..96).step_by(2) {
                        for stream in [Stream::Stdout, Stream::Stderr] {
                            session.send(
                                &mut port,
                                &AgentFrame::Output {
                                    stream,
                                    bytes: [vec![sequence; 256], vec![sequence + 1; 256]].concat(),
                                },
                            )?;
                        }
                    }
                } else {
                    session.send(
                        &mut port,
                        &AgentFrame::Output {
                            stream: Stream::Stdout,
                            bytes: b"Windows stdout\n".to_vec(),
                        },
                    )?;
                    session.send(
                        &mut port,
                        &AgentFrame::Output {
                            stream: Stream::Stderr,
                            bytes: b"Windows stderr\n".to_vec(),
                        },
                    )?;
                }
                // As the real agent: the report is sent only if asked for.
                let pipestatus =
                    motor_winagent::pipestatus::requested(&command).then(|| vec![1, 0]);
                session.send(&mut port, &AgentFrame::Exit { code, pipestatus })?;
                let collect = session.receive(&mut port)?.unwrap();
                if fault == Fault::Collect {
                    stall(&a, &s, 6);
                    return Ok(());
                }
                if fault == Fault::CollectOversized {
                    for _ in 0..65 {
                        motor_winagent::write_frame(
                            &mut port,
                            &AgentFrame::Collected {
                                bytes: vec![0; 256 * 1024],
                            },
                        )?;
                    }
                    stall(&a, &s, 6);
                    return Ok(());
                }
                if let Some(request) = returns {
                    assert_eq!(collect, AgentFrame::CollectReturns {});
                    for _ in request.paths {
                        let bytes = b"guest return";
                        session.send(
                            &mut port,
                            &AgentFrame::ReturnChunk {
                                bytes: bytes.to_vec(),
                            },
                        )?;
                        session.send(
                            &mut port,
                            &AgentFrame::ReturnFileEnd {
                                outcome: motor_winagent::returned::Outcome::Returned {
                                    size: bytes.len() as u64,
                                    sha256: format!("{:x}", sha2::Sha256::digest(bytes)),
                                },
                            },
                        )?;
                    }
                    session.send(&mut port, &AgentFrame::ReturnEnd {})?;
                } else {
                    assert_eq!(collect, AgentFrame::Collect {});
                    let name = format!("m{}/changed.rs", command.workspace);
                    let changed = archive(&name, b"guest change");
                    session.send(&mut port, &AgentFrame::Collected { bytes: changed })?;
                    session.send(
                        &mut port,
                        &AgentFrame::CollectEnd {
                            deleted: vec![format!("m{}/deleted.rs", command.workspace)],
                        },
                    )?;
                }
                assert!(matches!(
                    session.receive(&mut port)?,
                    Some(AgentFrame::Dismount {})
                ));
                if fault == Fault::Dismount {
                    stall(&a, &s, 7);
                    return Ok(());
                }
                if fault == Fault::DirtyDismount {
                    motor_winagent::write_frame(
                        &mut port,
                        &AgentFrame::Dismounted { clean: false },
                    )?;
                    stall(&a, &s, 7);
                    return Ok(());
                }
                if matches!(
                    fault,
                    Fault::DismountAtUnitExit
                        | Fault::ClosedDismountAtUnitExit
                        | Fault::ClosedAtUnitExit
                        | Fault::TruncatedDismountAtUnitExit
                ) {
                    let mut bytes = Vec::new();
                    session.send(&mut bytes, &AgentFrame::Dismounted { clean: true })?;
                    if fault == Fault::ClosedAtUnitExit {
                        bytes.clear();
                    } else if fault == Fault::TruncatedDismountAtUnitExit {
                        bytes.pop();
                    }
                    *a.exit_reply.lock().unwrap() = Some(ExitReply {
                        port: port.try_clone()?,
                        bytes,
                        close: fault != Fault::DismountAtUnitExit,
                    });
                    return Ok(());
                }
                session.send(&mut port, &AgentFrame::Dismounted { clean: true })?;
                if fault == Fault::UnitExit {
                    stall(&a, &s, 8);
                    return Ok(());
                }
                d.store(true, Ordering::SeqCst);
                Ok(())
            })();
            if let Err(error) = result {
                assert!(
                    s.load(Ordering::SeqCst)
                        || matches!(
                            error.kind(),
                            io::ErrorKind::BrokenPipe
                                | io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::ConnectionReset
                        ),
                    "fake agent: {error}"
                );
            }
        });
        Ok(Box::new(FakeChild {
            exit_code: if fault == Fault::BadUnitExit { 1 } else { 0 },
            host_port: Some(host_port),
            done,
            stop,
            socket,
            thread: Some(thread),
            agent: captured.clone(),
        }))
    }));
    (c, agent)
}
fn source(f: &Fixture) {
    for repository in [&f.main, &f.sibling] {
        git(repository, &["config", "user.name", "Motor fixture"]);
        git(
            repository,
            &["config", "user.email", "motor-fixture@example.invalid"],
        );
    }
    fs::write(
        f.main.join("Cargo.toml"),
        "[package]\nname='test'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        f.main.join("Cargo.lock"),
        "version = 3\n[[package]]\nname='test'\nversion='0.1.0'\n",
    )
    .unwrap();
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "-m", "crate"]);
}
fn request(f: &Fixture) -> (Run, Vec<Vec<u8>>) {
    let (mut r, bytes) = f.run("cargo test --offline");
    r.platform = Some(Platform::Windows);
    (r, bytes)
}
fn checkout_notice(commit: &str) -> String {
    format!("motor: this Windows checkout has no .git folder (a plain copy of commit {commit}); run git commands on Linux or locally.\n")
}
async fn phase(agent: &Agent, wanted: u64) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while agent.phase.load(Ordering::SeqCst) != wanted {
            // Preparation and the fake agent run on OS threads. Wait for their
            // progress instead of competing with them for CPU via yield_now.
            // notify_one retains a permit if progress races this single waiter.
            agent.phase_changed.notified().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn windows_backend_phase_wait_does_not_busy_poll() {
    struct WakeCount(AtomicU64);
    impl std::task::Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let wakes = Arc::new(WakeCount(AtomicU64::new(0)));
    let waker = std::task::Waker::from(wakes.clone());
    let mut context = std::task::Context::from_waker(&waker);
    let agent = Agent::default();
    let wait = phase(&agent, 1);
    tokio::pin!(wait);
    assert!(std::future::Future::poll(wait.as_mut(), &mut context).is_pending());
    // Tokio defers yield_now's wake until the scheduler gets another turn.
    tokio::task::yield_now().await;
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        0,
        "phase wait scheduled itself without agent progress"
    );
    agent.reached(1);
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    wait.await;
}
fn job_artifacts(c: &Config, id: Uuid) -> [PathBuf; 3] {
    let vm = c.windows.as_ref().unwrap();
    [
        vm.layout_root
            .join("vm/overlays")
            .join(format!("{id}.qcow2")),
        vm.layout_root.join("vm/sockets").join(id.to_string()),
        vm.layout_root.join("staging").join(id.to_string()),
    ]
}
fn cleaned(c: &Config, id: Uuid, agent: &Agent) {
    for path in job_artifacts(c, id) {
        assert!(!path.exists(), "{} remains", path.display());
    }
    assert_eq!(agent.stops.load(Ordering::SeqCst), 1);
}

/// A setup attempt for a job whose earlier attempt is not cleaned up yet
/// (its staging directory still exists) fails, and must not delete that
/// earlier attempt's overlay, socket directory or staging: its VM may still
/// be using them.
#[test]
fn windows_backend_failed_attempt_keeps_an_earlier_attempt_s_files() {
    let f = Fixture::new();
    let (c, _) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let id = Uuid::now_v7();
    let [overlay, sockets, staging] = job_artifacts(runner.config(), id);
    fs::write(&overlay, b"earlier overlay").unwrap();
    fs::create_dir_all(&sockets).unwrap();
    fs::create_dir_all(&staging).unwrap();
    fs::write(staging.join("tree"), b"earlier staging").unwrap();
    let error =
        crate::windows::prepare_and_drop_resources(runner.config(), id, "workspace").unwrap_err();
    assert!(error.to_string().contains("staging"), "{error}");
    for path in [&overlay, &sockets, &staging] {
        assert!(
            path.exists(),
            "{} of the earlier attempt was deleted",
            path.display()
        );
    }
}

#[test]
fn windows_backend_recovery_notice_describes_only_automatic_retry_policy() {
    let f = Fixture::new();
    let (mut c, _) = configure(&f, Fault::None, 0);
    // No background scheduler tick. A tick holds a strong reference to the
    // runner while it runs; if one is running when the fixture is dropped,
    // the fixture's cleanup can still reach the runner and cancels the
    // hand-inserted Running job, whose missing request then panics in
    // finalization. With no tick thread the runner is gone by then.
    c.manual_tick = true;
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let id = Uuid::now_v7();
    let mut job = Job::new(id, None, 0, 0, 4);
    job.state = JobState::Running;
    fs::create_dir_all(runner.record_path(id).parent().unwrap()).unwrap();
    runner.core.inner.lock().unwrap().jobs.insert(id, job);
    runner.recovery_diagnostic(id, None, false).unwrap();
    let text = runner
        .replay(id, 0)
        .unwrap()
        .iter()
        .filter_map(|frame| match frame {
            Frame::Output(output) => Some(String::from_utf8_lossy(&output.bytes.0).into_owned()),
            _ => None,
        })
        .collect::<String>();
    assert!(text.contains("runner recovery:"), "{text}");
    assert!(
        text.contains("outcome_unknown unit=unrecorded unit_alive=false"),
        "{text}"
    );
    assert!(
        text.contains("runner will not retry the job automatically"),
        "{text}"
    );
    assert!(!text.contains("never rerun"), "{text}");
}

#[tokio::test]
async fn windows_backend_without_lockfile_starts_without_preparing_local_registry() {
    registry_job(false).await;
}

#[tokio::test]
async fn windows_backend_with_lockfile_prepares_local_registry_before_start() {
    registry_job(true).await;
}

async fn registry_job(has_lockfile: bool) {
    let f = Fixture::new();
    source(&f);
    if !has_lockfile {
        git(&f.main, &["rm", "Cargo.lock", "Cargo.toml"]);
        git(&f.main, &["commit", "-m", "non-Cargo job"]);
    } else {
        fs::write(
            f.main.join("Cargo.lock"),
            format!("version = 3\n[[package]]\nname='test'\nversion='0.1.0'\n[[package]]\nname='registry-dependency'\nversion='1.0.0'\nsource='registry+https://github.com/rust-lang/crates.io-index'\nchecksum='{}'\n", "a".repeat(64)),
        ).unwrap();
        git(&f.main, &["add", "Cargo.lock"]);
        git(&f.main, &["commit", "-m", "locked registry dependency"]);
    }
    let (mut c, a) = configure(&f, Fault::None, 0);
    let original = c.windows_command.take().unwrap();
    let registry_calls = Arc::new(AtomicU64::new(0));
    let captured = registry_calls.clone();
    let expected_manifest = prep::mapped(&f.key).unwrap().join("Cargo.toml");
    // Intercept windows-prepare and run execute_with_registry directly. Keep
    // the other mocked host commands and the guest's Started exchange shared.
    c.windows_command = Some(Arc::new(move |program, args| {
        if args.iter().any(|arg| arg == "windows-prepare") {
            let prepared = prep::execute_with_registry(
                Path::new(args.last().unwrap()),
                |staging, strict, optional, routes| {
                    captured.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(strict.len(), 1);
                    assert!(optional.is_empty());
                    let manifest = staging.join(&strict[0].manifest);
                    assert_eq!(manifest, staging.join(&expected_manifest));
                    let lockfile = manifest.with_file_name("Cargo.lock");
                    assert!(lockfile.is_file());
                    assert!(routes.is_empty());
                    let parsed: toml::Value =
                        toml::from_str(&fs::read_to_string(lockfile)?).unwrap();
                    assert_eq!(parsed["package"][0]["name"].as_str(), Some("test"));
                    assert_eq!(strict[0].packages.len(), 1);
                    assert_eq!(strict[0].packages[0].name, "registry-dependency");
                    assert_eq!(strict[0].packages[0].checksum, "a".repeat(64));
                    let registry = staging.join("cargo-home/local-registry");
                    fs::create_dir_all(&registry)?;
                    fs::write(registry.join("prepared"), b"registry fixture")?;
                    Ok(Vec::new())
                },
            );
            return Ok(match prepared {
                Ok(()) => output(0, Vec::new(), Vec::new()),
                Err(error) => output(
                    1,
                    Vec::new(),
                    format!("{}\n", crate::windows::prep_error::error_line(&error)).into_bytes(),
                ),
            });
        }
        original(program, args)
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert_eq!(t.outcome, Outcome::WindowsExit { code: 0 });
    assert!(matches!(
        runner.replay(r.job_id, 0).unwrap()[0],
        Frame::Started { .. }
    ));
    assert_eq!(a.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        registry_calls.load(Ordering::SeqCst),
        u64::from(has_lockfile)
    );
    let tree = a.tree.lock().unwrap();
    let members: Vec<_> = tar::Archive::new(io::Cursor::new(&*tree))
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().into_owned())
        .collect();
    assert_eq!(
        members.contains(&PathBuf::from("cargo-home/local-registry/prepared")),
        has_lockfile
    );
    cleaned(runner.config(), r.job_id, &a);
}

#[tokio::test]
async fn windows_backend_sends_configured_runner_instance_in_job_environment() {
    for instance in ["windows", "ally"] {
        let f = Fixture::new();
        source(&f);
        let (mut c, a) = configure(&f, Fault::None, 0);
        c.instance = instance.into();
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (mut r, bytes) = request(&f);
        r.env
            .insert("MOTOR_RUNNER_INSTANCE".into(), "spoofed".into());
        r.env.insert("RUST_BACKTRACE".into(), "1".into());
        f.submit(&runner, &r, &bytes);
        assert_eq!(
            terminal(&runner, r.job_id).await.outcome,
            Outcome::WindowsExit { code: 0 }
        );
        let env = a.env.lock().unwrap().clone();
        assert_eq!(
            env.get("MOTOR_RUNNER_INSTANCE").map(String::as_str),
            Some(instance)
        );
        assert_eq!(env.get("RUST_BACKTRACE").map(String::as_str), Some("1"));
        cleaned(runner.config(), r.job_id, &a);
    }
}

#[tokio::test]
async fn windows_backend_reports_the_exit_codes_of_a_pipeline_it_asked_for() {
    for (command, expected) in [("false | cat", Some(vec![1, 0])), ("true", None)] {
        let f = Fixture::new();
        source(&f);
        let (c, a) = configure(&f, Fault::None, 0);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (mut r, bytes) = request(&f);
        r.command = command.into();
        f.submit(&runner, &r, &bytes);
        let terminal = terminal(&runner, r.job_id).await;
        assert_eq!(terminal.outcome, Outcome::WindowsExit { code: 0 });
        assert_eq!(terminal.pipestatus, expected, "{command}");
        cleaned(runner.config(), r.job_id, &a);
    }
}

#[tokio::test]
async fn windows_return_reservation_uses_shared_spool_and_releases_only_after_deletion() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::None, 0);
    config.manual_tick = true;
    config.base_commands.clear();
    config.return_chunked_max_bytes = Some(RETURN_LARGE_MAX_BYTES_CAP);
    assert!(
        config.check_options().is_err(),
        "Windows must not advertise 128 MiB without a reservation budget"
    );
    config.return_budget_bytes = Some(Config::return_charge(RETURN_LARGE_MAX_BYTES_CAP));
    config.free_space_probe = Arc::new(|_| Ok(u64::MAX));
    let runner = Runner::open_with_backend(config.clone(), Box::new(FakeHost)).unwrap();
    let (mut first, bytes) = request(&f);
    first.return_paths = vec![format!("{}/artifact", first.workspace_key)];
    first.return_max_bytes = RETURN_LARGE_MAX_BYTES_CAP;
    first.return_chunked = true;
    f.submit(&runner, &first, &bytes);
    runner.tick().unwrap();
    assert_eq!(
        terminal(&runner, first.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    let negotiated = agent.returns.lock().unwrap().clone().unwrap();
    assert_eq!(negotiated.paths, ["artifact"]);
    assert_eq!(negotiated.max_bytes, RETURN_LARGE_MAX_BYTES_CAP);
    // A finished job keeps only what it wrote: 12 bytes in one chunk, plus the
    // per-chunk and fixed filesystem overhead. The budget here is exactly one
    // full charge, so the second job still waits until those bytes are deleted.
    let retained = 12 + 8192 + 64 * 8192;
    let spool = {
        let inner = runner.core.inner.lock().unwrap();
        let job = &inner.jobs[&first.job_id];
        assert_eq!(job.return_reserved_bytes, retained);
        let returned = job.returned.as_ref().unwrap();
        assert_eq!(returned.chunks.len(), 1);
        assert_eq!(
            returned.manifest.files[0].outcome(),
            &ReturnManifestOutcome::Returned {
                size: 12,
                sha256: format!("{:x}", Sha256::digest(b"guest return")),
            }
        );
        runner
            .record_path(first.job_id)
            .parent()
            .unwrap()
            .join(&returned.directory)
    };
    assert_eq!(fs::read(spool.join("chunk-0")).unwrap(), b"guest return");
    drop(runner);
    // The dropped runner's background threads can hold the daemon lock briefly.
    let runner = reopen_with(|| Runner::open_with_backend(config.clone(), Box::new(FakeHost)));
    assert_eq!(
        runner.core.inner.lock().unwrap().jobs[&first.job_id].return_reserved_bytes,
        retained
    );
    let (mut second, bytes) = request(&f);
    second.return_paths = first.return_paths.clone();
    second.return_max_bytes = RETURN_LARGE_MAX_BYTES_CAP;
    second.return_chunked = true;
    second.queue_wait_limit_s = 7200;
    f.submit(&runner, &second, &bytes);
    runner.tick().unwrap();
    assert!(runner.core.inner.lock().unwrap().jobs[&second.job_id]
        .setup_ms
        .is_none());
    let log = runner.job_log(first.job_id);
    let lease = log.lease(Vec::new());
    let finished = runner.core.inner.lock().unwrap().jobs[&first.job_id]
        .finished_ms
        .unwrap();
    f.clock
        .store(finished + RETURN_RETENTION_MS, Ordering::SeqCst);
    runner.maintenance().unwrap();
    assert_eq!(
        runner.core.inner.lock().unwrap().jobs[&first.job_id].return_reserved_bytes,
        retained
    );
    assert!(spool.exists());
    drop(lease);
    runner.maintenance().unwrap();
    assert!(!spool.exists());
    assert_eq!(
        runner.core.inner.lock().unwrap().jobs[&first.job_id].return_reserved_bytes,
        0
    );
    runner.tick().unwrap();
    assert_eq!(
        terminal(&runner, second.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
}

#[tokio::test]
async fn windows_return_version_five_guest_is_refused_before_start() {
    let f = Fixture::new();
    source(&f);
    let (config, agent) = configure(&f, Fault::Version, 0);
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (mut run, bytes) = request(&f);
    run.return_paths = vec![format!("{}/artifact", run.workspace_key)];
    run.return_chunked = true;
    f.submit(&runner, &run, &bytes);
    let result = terminal(&runner, run.job_id).await;
    assert!(matches!(result.outcome, Outcome::RefusedBeforeStart { .. }));
    assert!(result
        .refusal_detail
        .as_deref()
        .unwrap()
        .contains("unsupported agent protocol version 5"));
    assert_eq!(agent.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_hello_only_advertises_explicit_budgeted_large_return_maximum() {
    for maximum in [None, Some(RETURN_LARGE_MAX_BYTES_CAP)] {
        let f = Fixture::new();
        let (mut config, _) = configure(&f, Fault::None, 0);
        config.return_chunked_max_bytes = maximum;
        if maximum.is_some() {
            assert!(config.check_options().is_err());
            config.return_budget_bytes = Some(Config::return_charge(RETURN_LARGE_MAX_BYTES_CAP));
        }
        let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
        let (socket, server) = listener(&f, &runner);
        let mut stream = tokio::net::UnixStream::connect(&*socket).await.unwrap();
        write_frame_async(
            &mut stream,
            &Frame::Hello {
                return_paths: false,
                return_chunked_max_bytes: None,
                job_vm_memory_mib: None,
                return_chunked: false,
                queue_move: false,
                sibling_paths: false,
                dependency_deltas: false,
                protocol_version: PROTOCOL_VERSION,
                started: true,
                default_branch_tip: false,
                gate_jobs: false,
                platforms: Vec::new(),
            },
        )
        .await
        .unwrap();
        let Frame::Hello {
            return_paths,
            return_chunked,
            return_chunked_max_bytes,
            platforms,
            ..
        } = read_next(&mut stream).await
        else {
            panic!("expected hello");
        };
        assert!(return_paths && return_chunked);
        assert_eq!(return_chunked_max_bytes, maximum);
        assert_eq!(platforms, ["windows"]);
        drop(stream);
        server.abort();
    }
}

#[tokio::test]
async fn windows_backend_streams_collects_and_preserves_full_width_status_at_wire_seam() {
    for code in [0, 256, 0x7FFF_FFFF, 0xFFFF_FFFF, 0xC000_0005] {
        let f = Fixture::new();
        source(&f);
        let (c, a) = configure(&f, Fault::None, code);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        let terminal = terminal(&runner, r.job_id).await;
        assert_eq!(terminal.outcome, Outcome::WindowsExit { code });
        assert_eq!(
            terminal.outcome.ntstatus_failure(),
            code & 0xC000_0000 == 0xC000_0000
        );
        let stored: Job = read_json(&runner.record_path(r.job_id)).unwrap();
        assert_eq!(
            stored.terminal.as_ref().unwrap().outcome,
            Outcome::WindowsExit { code }
        );
        assert_eq!(
            stored.started.as_ref().unwrap().path_mapping,
            Some(PathMapping::new("/", r"C:\m"))
        );
        assert_eq!(
            terminal.workspace_changes.unwrap(),
            ["changed.rs", "deleted.rs"]
        );
        let replay = runner.replay(r.job_id, 0).unwrap();
        assert!(
            matches!(&replay[0], Frame::Started { path_mapping: Some(mapping), .. } if mapping == &PathMapping::new("/", r"C:\m"))
        );
        let mut wire = Vec::new();
        for frame in &replay {
            motor_protocol::write_frame(&mut wire, frame).unwrap();
        }
        let mut wire = &wire[..];
        for frame in &replay {
            assert_eq!(
                motor_protocol::read_frame(&mut wire).unwrap().as_ref(),
                Some(frame)
            );
        }
        assert!(
            matches!(replay.last(), Some(Frame::Terminal(t)) if t.outcome == Outcome::WindowsExit { code })
        );
        assert!(replay
            .iter()
            .any(|f| matches!(f, Frame::Output(output) if output.bytes.0 == b"Windows stdout\n")));
        let stderr = replay
            .iter()
            .filter_map(|frame| match frame {
                Frame::Output(output) if output.stream == OutputStream::Stderr => {
                    Some(output.bytes.0.as_slice())
                }
                _ => None,
            })
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(
            stderr,
            format!("{}Windows stderr\n", checkout_notice(&r.snapshot_commit)).as_bytes()
        );
        assert_eq!(
            runner
                .config()
                .windows_runtime
                .cache_timings
                .lock()
                .unwrap()[&r.job_id]
                .disk_selection_ms,
            23
        );
        cleaned(runner.config(), r.job_id, &a);
        assert_eq!(a.starts.load(Ordering::SeqCst), 1);
        assert!(runner
            .config()
            .windows
            .as_ref()
            .unwrap()
            .caches()
            .disk(&r.workspace_key)
            .exists());
        assert!(!Path::new(&r.workspace_key).exists());
    }
}

#[test]
fn windows_backend_reports_workspace_changes_relative_to_checkout_root() {
    let f = Fixture::new();
    let (c, _) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    // Each key is paired with the collection prefix the guest uses for it. The
    // trailing-slash key must not change the result, and the deeper key must
    // not match its shallower neighbour.
    for (key, member) in [
        ("/Users/u/repo", "m/Users/u/repo"),
        ("/Users/u/repo/", "m/Users/u/repo"),
        ("/srv/work/a/b/c/repo", "m/srv/work/a/b/c/repo"),
    ] {
        let id = Uuid::now_v7();
        let mut builder = tar::Builder::new(Vec::new());
        for name in [
            format!("{member}/a.txt"),
            format!("{member}/sub/b.txt"),
            // A sibling checkout beside the workspace, and one whose name
            // only shares the workspace's text prefix.
            format!("{member}-sibling/c.txt"),
            "m/Users/u/sibling/d.txt".into(),
            "m/srv/work/a/b/c/other/e.txt".into(),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(1);
            header.set_cksum();
            builder.append_data(&mut header, name, &b"x"[..]).unwrap();
        }
        let bytes = builder.into_inner().unwrap();
        let job_directory = runner
            .config()
            .state_dir()
            .join("jobs")
            .join(id.to_string());
        fs::create_dir_all(&job_directory).unwrap();
        let archive = job_directory.join("windows-changes.tar");
        fs::write(&archive, bytes).unwrap();
        prep::store_collection(
            runner.config(),
            id,
            &archive,
            &[
                format!("{member}/gone.txt"),
                "m/Users/u/sibling/gone.txt".into(),
            ],
        )
        .unwrap();
        let (mut r, _) = request(&f);
        r.workspace_key = key.into();
        let job = Job::new(id, Some(r), 0, 0, 4);
        assert_eq!(
            WindowsBackend
                .collect_changes(runner.config(), &runner.core.trees, &job)
                .unwrap()
                .unwrap(),
            ["a.txt", "gone.txt", "sub/b.txt"],
            "{key}"
        );
        // The stored collection keeps its guest form for its other readers.
        let stored: Vec<String> = read_json(
            &runner
                .config()
                .state_dir()
                .join("jobs")
                .join(id.to_string())
                .join("windows-changes.json"),
        )
        .unwrap();
        assert!(
            stored.contains(&format!("{member}/sub/b.txt")),
            "{stored:?}"
        );
    }
}

#[tokio::test]
async fn windows_backend_checkout_notice_precedes_all_command_output() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (mut r, bytes) = request(&f);
    r.env
        .insert("CK_REMOTE_SOURCE_COMMIT".into(), "caller-spoof".into());
    f.submit(&runner, &r, &bytes);
    assert_eq!(
        terminal(&runner, r.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    let replay = runner.replay(r.job_id, 0).unwrap();
    let output = replay
        .iter()
        .filter_map(|frame| match frame {
            Frame::Output(output) => Some(output),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(output.len(), 3);
    assert_eq!(output[0].seq, 1);
    assert_eq!(output[0].stream, OutputStream::Stderr);
    assert_eq!(
        output[0].bytes.0,
        checkout_notice(&r.snapshot_commit).as_bytes()
    );
    for command in &output[1..] {
        assert!(command.seq > output[0].seq);
        assert!(command.bytes.0 == b"Windows stdout\n" || command.bytes.0 == b"Windows stderr\n");
    }
    cleaned(runner.config(), r.job_id, &a);
}

#[tokio::test]
async fn windows_backend_slow_output_storage_preserves_exit_and_ordered_streams() {
    let f = Fixture::new();
    source(&f);
    let (mut c, a) = configure(&f, Fault::FloodOutput, 0xC000_0005);
    let (pause, entered) = super::monitoring::IoPause::new();
    let release = super::monitoring::ReleaseIo(pause.clone());
    c.before_job_write = Some(Arc::new(move |path| {
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("chunk-")
            // The host notice is persisted before the guest can start. Stall
            // command output instead, so the guest can fill the output channel.
            && path.file_name().unwrap() != "chunk-1"
        {
            pause.block();
        }
        Ok(())
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !runner.config().windows_runtime.output_blocked(r.job_id) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    // A delay while the host writes storage must not count as the guest failing
    // to reply, even when it exceeds the reply timeout.
    a.clock
        .store(10 * motor_winagent::REPLY_TIMEOUT_MS, Ordering::SeqCst);
    drop(release);
    let result = terminal(&runner, r.job_id).await;
    assert_eq!(result.outcome, Outcome::WindowsExit { code: 0xC000_0005 });
    let mut streams = [Vec::new(), Vec::new()];
    let mut cursor = 0;
    loop {
        let page = runner.replay(r.job_id, cursor).unwrap();
        for frame in &page {
            if let Frame::Started { seq, .. } = frame {
                assert_eq!(*seq, cursor);
                cursor += 1;
            }
            if let Frame::Output(output) = frame {
                assert_eq!(output.seq, cursor);
                cursor += 1;
                let index = usize::from(output.stream == OutputStream::Stderr);
                streams[index].extend_from_slice(&output.bytes.0);
            }
        }
        if matches!(page.last(), Some(Frame::Terminal(_))) {
            break;
        }
        assert!(!page.is_empty());
    }
    let expected: Vec<u8> = (0..96).flat_map(|sequence| [sequence; 256]).collect();
    assert_eq!(result.last_seq(), Some(cursor - 1));
    assert_eq!(streams[0], expected);
    assert_eq!(
        streams[1],
        [
            checkout_notice(&r.snapshot_commit).as_bytes(),
            expected.as_slice()
        ]
        .concat()
    );
    cleaned(runner.config(), r.job_id, &a);
}

#[tokio::test]
async fn windows_backend_launch_transfers_ownership_without_io_and_wait_keeps_all_status_bits() {
    for code in [0, 0xFFFF_FFFF, 0xC000_0005] {
        let f = Fixture::new();
        source(&f);
        let (c, a) = configure(&f, Fault::None, code);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, _) = request(&f);
        for (repo, local) in [
            (&r.repository_root, &f.main),
            (&r.siblings[0].canonical_path, &f.sibling),
        ] {
            let mirror = runner.core.trees.ensure_mirror(repo).unwrap();
            git(&mirror, &["fetch", text(local), "HEAD"]);
        }
        let setup = Setup {
            cache_write_account: None,
            id: r.job_id,
            memory_mib: None,
            cpus: vec![12, 13, 14, 15],
            request: r,
            base: false,
            recorded: BTreeMap::new(),
            snapshots: None,
            #[cfg(target_os = "linux")]
            previous_snapshot: None,
        };
        let prepared = WindowsBackend
            .materialize(runner.config(), &runner.core.trees, &setup)
            .unwrap();
        phase(&a, 3).await;
        assert_eq!(a.starts.load(Ordering::SeqCst), 0);
        let mut launch = WindowsBackend
            .launch(runner.config(), &runner.core.trees, &setup, &prepared, 4)
            .unwrap();
        launch.execution =
            super::windows_instance::direct_execution(runner.config(), setup.id, launch.execution);
        assert!(!launch.durable_output);
        drop(prepared);
        assert_eq!(a.stops.load(Ordering::SeqCst), 0);
        assert_eq!(a.starts.load(Ordering::SeqCst), 0);
        launch.execution.release().unwrap();
        let mut output = launch.execution.output().unwrap();
        let mut stdout = String::new();
        let mut stderr = String::new();
        output.stdout.read_to_string(&mut stdout).unwrap();
        output.stderr.read_to_string(&mut stderr).unwrap();
        let status = launch.execution.wait().unwrap();
        assert!(
            matches!(status, backend::ExecutionOutcome::WindowsExit { code: actual } if actual == code)
        );
        assert_eq!(status.wire(), Outcome::WindowsExit { code });
        assert_eq!(stdout, "Windows stdout\n");
        assert_eq!(stderr, "Windows stderr\n");
        launch.execution.reap();
        launch.execution.reap();
        drop(launch);
        cleaned(runner.config(), setup.id, &a);
        let config = runner.config().clone();
        drop(runner);
        let reopened =
            reopen_with(|| Runner::open_with_backend(config.clone(), Box::new(FakeHost)));
        assert!(
            reopened.core.quarantined.is_empty(),
            "direct backend collections must not become unreadable jobs on restart"
        );
    }
}

#[tokio::test]
async fn windows_backend_drains_final_reply_written_between_read_and_unit_exit() {
    for fault in [Fault::DismountAtUnitExit, Fault::ClosedDismountAtUnitExit] {
        let f = Fixture::new();
        source(&f);
        let code = 0xC000_0005;
        let (c, a) = configure(&f, fault, code);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        assert_eq!(
            terminal(&runner, r.job_id).await.outcome,
            Outcome::WindowsExit { code },
            "{fault:?}"
        );
        assert!(a.exit_reply.lock().unwrap().is_none());
        cleaned(runner.config(), r.job_id, &a);
    }
}

#[tokio::test]
async fn windows_backend_missing_dismount_reply_preserves_command_exit_and_discards_cache() {
    for fault in [Fault::ClosedAtUnitExit, Fault::TruncatedDismountAtUnitExit] {
        let f = Fixture::new();
        source(&f);
        let (c, a) = configure(&f, fault, 0);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        assert_eq!(
            terminal(&runner, r.job_id).await.outcome,
            Outcome::WindowsExit { code: 0 },
            "{fault:?}"
        );
        assert!(!runner
            .config()
            .windows
            .as_ref()
            .unwrap()
            .caches()
            .disk(&r.workspace_key)
            .exists());
        assert!(a.exit_reply.lock().unwrap().is_none());
        cleaned(runner.config(), r.job_id, &a);
    }
}

#[tokio::test]
async fn windows_backend_started_write_failure_destroys_unreleased_vm_and_dispatches_next() {
    let f = Fixture::new();
    source(&f);
    let (mut c, a) = configure(&f, Fault::None, 0);
    let failed = Arc::new(AtomicBool::new(false));
    let fault = failed.clone();
    c.before_job_write = Some(Arc::new(move |path| {
        if let Ok(job) = read_json::<Job>(path) {
            if job.setup_ms.is_some()
                && job.started_ms.is_none()
                && job.terminal.is_none()
                && !fault.swap(true, Ordering::SeqCst)
            {
                return Err(io::Error::other("injected Started write failure"));
            }
        }
        Ok(())
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (first, bytes) = request(&f);
    f.submit(&runner, &first, &bytes);
    let first_terminal = terminal(&runner, first.job_id).await;
    assert!(matches!(
        first_terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::WorkspaceSetupFailed
        }
    ));
    assert_eq!(
        first_terminal.refusal_detail(),
        Some("execution gate was not opened: start_not_persisted")
    );
    assert_eq!(first_terminal.retry_after_ms(), None);
    assert_eq!(first_terminal.ran, Some(Ran::None));
    assert!(failed.load(Ordering::SeqCst));
    tokio::time::timeout(Duration::from_secs(5), async {
        while a.stops.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
    cleaned(runner.config(), first.job_id, &a);
    assert!(runner
        .replay(first.job_id, 0)
        .unwrap()
        .iter()
        .all(|f| !matches!(f, Frame::Started { .. })));
    let (second, bytes) = request(&f);
    f.submit(&runner, &second, &bytes);
    assert_eq!(
        terminal(&runner, second.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    assert_eq!(a.starts.load(Ordering::SeqCst), 1);
    assert_eq!(a.stops.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn windows_backend_missing_exit_is_unknown_but_post_exit_failures_preserve_status() {
    for (fault, stalled) in [
        (Fault::RejectStart, 0),
        (Fault::Start, 4),
        (Fault::Collect, 6),
        (Fault::Dismount, 7),
        (Fault::UnitExit, 8),
        (Fault::CollectOversized, 0),
        (Fault::DirtyDismount, 0),
        (Fault::BadUnitExit, 0),
    ] {
        let f = Fixture::new();
        source(&f);
        let (c, a) = configure(&f, fault, 0);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        if stalled != 0 {
            phase(&a, stalled).await;
            if fault == Fault::UnitExit {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while a.host_phase.load(Ordering::SeqCst) != 8 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .unwrap();
            }
            a.clock.store(59_999, Ordering::SeqCst);
            assert!(runner.job_status(r.job_id).unwrap().terminal.is_none());
            a.clock.store(60_000, Ordering::SeqCst);
        }
        if fault == Fault::CollectOversized {
            tokio::time::timeout(Duration::from_secs(90), async {
                while runner.job_status(r.job_id).unwrap().terminal.is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
        }
        let terminal = terminal(&runner, r.job_id).await;
        if matches!(fault, Fault::RejectStart | Fault::Start) {
            assert_execution_ended_wire(&terminal, false);
        } else {
            assert_execution_ended_wire(&terminal, true);
        }
        assert_eq!(
            terminal.outcome,
            if matches!(fault, Fault::RejectStart | Fault::Start) {
                Outcome::OutcomeUnknown
            } else {
                Outcome::WindowsExit { code: 0 }
            },
            "{fault:?}"
        );
        assert_eq!(
            runner.core.inner.lock().unwrap().jobs[&r.job_id]
                .monitoring_error
                .is_some(),
            matches!(fault, Fault::RejectStart | Fault::Start),
            "{fault:?}"
        );
        if matches!(fault, Fault::RejectStart | Fault::Start) {
            let text = runner
                .replay(r.job_id, 0)
                .unwrap()
                .iter()
                .filter_map(|frame| {
                    if let Frame::Output(output) = frame {
                        Some(String::from_utf8_lossy(&output.bytes.0).into_owned())
                    } else {
                        None
                    }
                })
                .collect::<String>();
            assert!(
                text.contains("runner will not retry the job automatically"),
                "{text}"
            );
            assert!(!text.contains("never rerun"), "{text}");
        }
        assert!(!runner
            .config()
            .windows
            .as_ref()
            .unwrap()
            .caches()
            .disk(&r.workspace_key)
            .exists());
        cleaned(runner.config(), r.job_id, &a);
        assert_eq!(Runner::held_weight(&runner.core.inner.lock().unwrap()), 0);
    }
}

#[tokio::test]
async fn windows_backend_active_transfer_can_exceed_one_reply_timeout() {
    let f = Fixture::new();
    source(&f);
    // Advance simulated time faster instead of serializing a multi-megabyte
    // snapshot just to cross the reply deadline under the terminal poll's bound.
    fs::write(f.main.join("large-snapshot"), vec![42; 1024 * 1024]).unwrap();
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "-m", "large snapshot"]);
    let (c, a) = configure(&f, Fault::SlowTransfer, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    assert_eq!(
        terminal(&runner, r.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    assert!(a.clock.load(Ordering::SeqCst) > motor_winagent::REPLY_TIMEOUT_MS);
    cleaned(runner.config(), r.job_id, &a);
}

#[tokio::test]
async fn windows_backend_failed_dismount_then_immediate_same_workspace_job() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::DismountOnce, 256);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (first, bytes) = request(&f);
    f.submit(&runner, &first, &bytes);
    phase(&a, 7).await;
    a.clock.store(60_000, Ordering::SeqCst);
    assert_eq!(
        terminal(&runner, first.job_id).await.outcome,
        Outcome::WindowsExit { code: 256 }
    );
    cleaned(runner.config(), first.job_id, &a);
    let disk = runner
        .config()
        .windows
        .as_ref()
        .unwrap()
        .caches()
        .disk(&first.workspace_key);
    assert!(!disk.exists());
    let (second, bytes) = request(&f);
    assert_eq!(first.workspace_key, second.workspace_key);
    f.submit(&runner, &second, &bytes);
    assert_eq!(
        terminal(&runner, second.job_id).await.outcome,
        Outcome::WindowsExit { code: 256 }
    );
    assert!(disk.exists());
    assert_eq!(a.starts.load(Ordering::SeqCst), 2);
    for path in job_artifacts(runner.config(), second.job_id) {
        assert!(!path.exists(), "{} remains", path.display());
    }
    assert_eq!(a.stops.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn windows_backend_missing_cache_grant_discards_and_retries_once_before_start() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::CacheGrantMissingOnce, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    let disk = runner
        .config()
        .windows
        .as_ref()
        .unwrap()
        .caches()
        .disk(&request.workspace_key);
    fs::write(&disk, b"untrusted reused cache").unwrap();
    f.submit(&runner, &request, &bytes);
    assert_eq!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    assert_eq!(fs::read(&disk).unwrap(), b"fake qcow2");
    assert_eq!(a.units.lock().unwrap().len(), 2);
    assert_eq!(a.starts.load(Ordering::SeqCst), 1);
    assert_eq!(a.stops.load(Ordering::SeqCst), 2);
    for path in job_artifacts(runner.config(), request.job_id) {
        assert!(!path.exists(), "{} remains", path.display());
    }
}

#[tokio::test]
async fn windows_backend_missing_cache_grant_on_retry_refuses_without_third_boot() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::CacheGrantMissingAlways, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    f.submit(&runner, &request, &bytes);
    assert!(matches!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::RefusedBeforeStart { .. }
    ));
    assert_eq!(a.units.lock().unwrap().len(), 2);
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
    assert_eq!(a.stops.load(Ordering::SeqCst), 2);
    assert!(!runner
        .config()
        .windows
        .as_ref()
        .unwrap()
        .caches()
        .disk(&request.workspace_key)
        .exists());
}

#[tokio::test]
async fn windows_backend_clock_failure_refuses_before_command_without_retry() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::ClockSetFailed, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    f.submit(&runner, &request, &bytes);
    let result = terminal(&runner, request.job_id).await;
    assert!(
        matches!(result.outcome, Outcome::RefusedBeforeStart { .. }),
        "{result:?}"
    );
    let detail = result.refusal_detail().unwrap();
    assert!(
        detail.contains("windows_clock_set_system_time_failed"),
        "{detail}"
    );
    assert_eq!(a.units.lock().unwrap().len(), 1);
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_interrupted_cache_initialization_discards_disk_and_next_job_recreates_it()
{
    // A guest can lose its 30 s initialization budget after the disk got a GPT
    // but before the NTFS volume exists. The guest only initializes RAW disks,
    // so such a disk can never be completed later; it must not stay at the
    // workspace's cache path.
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::CacheInitFailedOnce, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (first, bytes) = request(&f);
    let disk = runner
        .config()
        .windows
        .as_ref()
        .unwrap()
        .caches()
        .disk(&first.workspace_key);
    fs::write(&disk, b"GPT without an NTFS volume").unwrap();
    f.submit(&runner, &first, &bytes);
    assert!(matches!(
        terminal(&runner, first.job_id).await.outcome,
        Outcome::RefusedBeforeStart { .. }
    ));
    assert!(!disk.exists(), "interrupted cache disk was kept");
    assert_eq!(
        a.units.lock().unwrap().len(),
        1,
        "no retry for this failure"
    );
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
    for path in job_artifacts(runner.config(), first.job_id) {
        assert!(!path.exists(), "{} remains", path.display());
    }

    let (second, bytes) = request(&f);
    assert_eq!(first.workspace_key, second.workspace_key);
    f.submit(&runner, &second, &bytes);
    assert_eq!(
        terminal(&runner, second.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    // The fake qemu-img writes this content only when it creates a new disk.
    assert_eq!(fs::read(&disk).unwrap(), b"fake qcow2");
    assert_eq!(a.units.lock().unwrap().len(), 2);
    assert_eq!(a.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn windows_backend_pre_start_bounds_and_untrusted_frames_refuse_and_clean_up() {
    for (fault, stalled, deadline) in [
        (Fault::Hello, 1, 120_000),
        (Fault::Transfer, 2, 60_000),
        (Fault::Oversized, 0, 0),
        (Fault::Malformed, 0, 0),
        (Fault::Nonce, 0, 0),
        (Fault::Version, 0, 0),
        (Fault::Order, 0, 0),
    ] {
        let f = Fixture::new();
        source(&f);
        let (c, a) = configure(&f, fault, 0);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        if stalled != 0 {
            phase(&a, stalled).await;
            a.clock.store(deadline, Ordering::SeqCst);
        }
        let t = terminal(&runner, r.job_id).await;
        assert!(
            matches!(t.outcome, Outcome::RefusedBeforeStart { .. }),
            "{fault:?}: {:?}",
            t.outcome
        );
        assert_eq!(t.ran, Some(Ran::None));
        assert_eq!(a.starts.load(Ordering::SeqCst), 0);
        cleaned(runner.config(), r.job_id, &a);
    }
}

#[tokio::test]
async fn windows_backend_silent_commands_have_no_agent_deadline_and_cancel_never_waits_for_agent() {
    for fault in [Fault::Silent, Fault::Start] {
        let f = Fixture::new();
        source(&f);
        let (mut c, a) = configure(&f, fault, 0);
        c.manual_tick = true;
        let (running_tx, running_rx) = std::sync::mpsc::channel();
        let phase_hook = c.windows_phase.take().unwrap();
        c.windows_phase = Some(Arc::new(move |phase| {
            phase_hook(phase);
            if phase == motor_winagent::Phase::Running {
                running_tx.send(()).unwrap();
            }
        }));
        let (pause, entered) = super::monitoring::IoPause::new();
        let clock_pause = pause.clone();
        let clock = a.clone();
        let advanced_checks = AtomicU64::new(0);
        c.windows_clock = Some(Arc::new(move || {
            let now = clock.clock.load(Ordering::SeqCst);
            let blocked = match fault {
                Fault::Silent => {
                    // Park on the second read of 600_000: the previous
                    // Transport::check already accepted that timestamp.
                    now == 600_000 && advanced_checks.fetch_add(1, Ordering::SeqCst) == 1
                }
                Fault::Start => clock.phase.load(Ordering::SeqCst) == 4,
                _ => unreachable!(),
            };
            if blocked {
                clock_pause.block();
            }
            now
        }));
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let release = super::monitoring::ReleaseIo(pause);
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        runner.tick().unwrap();
        if fault == Fault::Silent {
            running_rx.recv_timeout(Duration::from_secs(15)).unwrap();
            a.clock.store(600_000, Ordering::SeqCst);
        }
        entered
            .recv_timeout(Duration::from_secs(15))
            .expect("agent I/O did not reach the clock rendezvous");
        assert!(runner.job_status(r.job_id).unwrap().terminal.is_none());
        // The clock hook stays blocked until ReleaseIo is dropped below.
        // Receiving cancel's result first proves cancel does not wait for
        // the parked I/O thread to make progress.
        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
        let cancelling = runner.clone();
        let id = r.job_id;
        let cancel = std::thread::spawn(move || {
            let _ = cancel_tx.send(cancelling.cancel(id));
        });
        cancel_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("cancel waited for the parked agent I/O thread")
            .unwrap();
        cancel.join().unwrap();
        assert_eq!(a.stops.load(Ordering::SeqCst), 0);
        assert!(runner.job_status(r.job_id).unwrap().terminal.is_none());
        f.clock.fetch_add(2_000, Ordering::SeqCst);
        runner.tick().unwrap();
        drop(release);
        let t = terminal(&runner, r.job_id).await;
        assert_eq!(t.outcome, Outcome::OutcomeUnknown);
        assert_eq!(t.killed, Some(Killed::Cancel));
        cleaned(runner.config(), r.job_id, &a);
    }
}

#[tokio::test]
async fn windows_backend_deadline_hard_stop_does_not_require_agent_exit() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::Silent, 0);
    config.manual_tick = true;
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (mut request, bytes) = request(&f);
    request.timeout = Some(1);
    f.submit(&runner, &request, &bytes);
    runner.tick().unwrap();
    phase(&agent, 5).await;

    // The guest never answers Cancel. Advance past the command deadline and
    // the soft-stop grace period so one scheduler pass requests a hard stop.
    f.clock.fetch_add(3_000, Ordering::SeqCst);
    runner.enforce_kills(std::time::Instant::now()).unwrap();
    let id = request.job_id;
    let t = terminal(&runner, id).await;
    assert_eq!(t.outcome, Outcome::Cancelled);
    assert_eq!(t.killed, Some(Killed::Deadline));
    assert_eq!(t.refusal_detail(), None);
    let job: Job = read_json(&runner.record_path(id)).unwrap();
    assert_eq!(job.monitoring_error, None);
    assert!(!runner.replay(id, 0).unwrap().iter().any(|frame| {
        matches!(frame, Frame::Output(o) if String::from_utf8_lossy(&o.bytes.0).contains("outcome_unknown"))
    }));
    cleaned(runner.config(), id, &agent);
}

#[tokio::test]
async fn windows_backend_cancel_during_boot_never_releases_command() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::Hello, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    phase(&a, 1).await;
    runner.cancel(r.job_id).unwrap();
    assert_eq!(
        terminal(&runner, r.job_id).await.outcome,
        Outcome::Cancelled
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while a.stops.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // FakeChild represents this job's VM unit and records a stop before joining
    // the fake agent thread. Resources stops that child before deleting the VM
    // files, so the stop counter alone does not prove that file cleanup finished.
    // Wait for the runner to finish setup cleanup before checking the paths.
    tokio::time::timeout(Duration::from_secs(5), async {
        while runner
            .core
            .inner
            .lock()
            .unwrap()
            .starting
            .contains(&r.job_id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cleaned(runner.config(), r.job_id, &a);
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
}

fn detached_setup(runner: &Runner, f: &Fixture, r: Run) -> Setup {
    for (repo, local) in [
        (&r.repository_root, &f.main),
        (&r.siblings[0].canonical_path, &f.sibling),
    ] {
        let mirror = runner.core.trees.ensure_mirror(repo).unwrap();
        git(&mirror, &["fetch", text(local), "HEAD"]);
    }
    let mut job = Job::new(r.job_id, Some(r.clone()), 0, 0, 4);
    job.state = JobState::Queued;
    fs::create_dir_all(runner.record_path(r.job_id).parent().unwrap()).unwrap();
    runner.save(&job).unwrap();
    runner.core.inner.lock().unwrap().jobs.insert(r.job_id, job);
    Setup {
        cache_write_account: None,
        id: r.job_id,
        memory_mib: None,
        cpus: vec![12, 13, 14, 15],
        request: r,
        base: false,
        recorded: BTreeMap::new(),
        snapshots: None,
        #[cfg(target_os = "linux")]
        previous_snapshot: None,
    }
}

#[tokio::test]
async fn windows_backend_cancel_during_staging_reconciles_terminal_owner() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::Transfer, 0);
    config.manual_tick = true;
    config.windows_native_slot = true;
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (r, _) = request(&f);
    let setup = detached_setup(&runner, &f, r.clone());
    // Keep setup in flight with a created VM but no engine process identity.
    // A terminal record must suffice to find this owner even if dispatch no
    // longer lists it in `starting`.
    let worker_runner = runner.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result =
            WindowsBackend.materialize(worker_runner.config(), &worker_runner.core.trees, &setup);
        tx.send(result.is_err()).unwrap();
    });
    phase(&agent, 2).await;
    runner.cancel(r.job_id).unwrap();
    assert_eq!(
        runner.core.inner.lock().unwrap().jobs[&r.job_id].state,
        JobState::Tombstone
    );
    let busy = crate::windows::probe_slot(runner.config())
        .err()
        .unwrap()
        .to_string();
    assert!(busy.contains(&format!("held by {}", r.job_id)), "{busy}");
    runner.maintenance().unwrap();
    let ended = rx.recv_timeout(Duration::from_secs(5));
    // Always reap the fixture worker, including when the regression is red.
    if ended.is_err() {
        WindowsBackend
            .cancel(
                runner.config(),
                &runner.core.inner.lock().unwrap().jobs[&r.job_id],
                true,
            )
            .unwrap();
    }
    worker.join().unwrap();
    assert!(ended.expect("terminal setup owner was not reclaimed by maintenance"));
    cleaned(runner.config(), r.job_id, &agent);
    crate::windows::probe_slot(runner.config()).unwrap();
    assert_eq!(agent.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_tombstone_at_execution_gate_is_reconciled() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::None, 0);
    config.manual_tick = true;
    config.windows_native_slot = true;
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (r, _) = request(&f);
    let setup = detached_setup(&runner, &f, r.clone());
    let prepared = WindowsBackend
        .materialize(runner.config(), &runner.core.trees, &setup)
        .unwrap();
    runner
        .core
        .inner
        .lock()
        .unwrap()
        .jobs
        .get_mut(&r.job_id)
        .unwrap()
        .state = JobState::Tombstone;
    runner.maintenance().unwrap();
    let reclaimed = tokio::time::timeout(Duration::from_secs(5), async {
        while crate::windows::probe_slot(runner.config()).is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let vm = prepared
        .vm
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .take()
        .unwrap();
    vm.reap();
    assert!(
        reclaimed.is_ok(),
        "maintenance did not reclaim the tombstone's slot"
    );
    cleaned(runner.config(), r.job_id, &agent);
    crate::windows::probe_slot(runner.config()).unwrap();
    assert_eq!(agent.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_failed_vm_teardown_keeps_named_slot_until_maintenance() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::Transfer, 0);
    config.manual_tick = true;
    config.windows_native_slot = true;
    let failures = fail_stops(&mut config, 1);
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (r, _) = request(&f);
    let setup = detached_setup(&runner, &f, r.clone());
    let worker_runner = runner.clone();
    let worker = std::thread::spawn(move || {
        WindowsBackend
            .materialize(worker_runner.config(), &worker_runner.core.trees, &setup)
            .is_err()
    });
    phase(&agent, 2).await;
    runner.cancel(r.job_id).unwrap();
    runner.maintenance().unwrap();
    assert!(worker.join().unwrap());
    assert!(runner.config().windows_runtime.cleanup_pending(r.job_id));
    assert_eq!(failures.attempts.load(Ordering::SeqCst), 1);
    let busy = crate::windows::probe_slot(runner.config())
        .err()
        .unwrap()
        .to_string();
    assert!(
        busy.contains(&format!("held by {} (cleanup pending:", r.job_id)),
        "{busy}"
    );
    assert!(busy.contains("injected live unit stop failure"), "{busy}");
    let (next, _) = request(&f);
    let next_setup = detached_setup(&runner, &f, next.clone());
    let prepared = WindowsBackend.materialize(runner.config(), &runner.core.trees, &next_setup);
    assert!(prepared.is_err());
    runner
        .launch_without_dispatch(next_setup, prepared)
        .unwrap();
    let refused = terminal(&runner, next.job_id).await;
    assert_eq!(
        refused.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerFull
        }
    );
    let detail = refused.refusal_detail().unwrap();
    assert!(
        detail.contains(&format!("held by {} (cleanup pending:", r.job_id)),
        "{detail}"
    );
    assert!(
        detail.contains("injected live unit stop failure"),
        "{detail}"
    );
    runner.maintenance().unwrap();
    assert_eq!(failures.attempts.load(Ordering::SeqCst), 2);
    assert!(!runner.config().windows_runtime.cleanup_pending(r.job_id));
    cleaned(runner.config(), r.job_id, &agent);
    crate::windows::probe_slot(runner.config()).unwrap();
}

struct ExitedChild(i32);
impl UnitChild for ExitedChild {
    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        Ok(Some(std::process::ExitStatus::from_raw(self.0 << 8)))
    }
    fn stop(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn memory_limited_runner(f: &Fixture) -> (Runner, Arc<Agent>, Arc<AtomicU64>) {
    let (mut config, agent) = configure(f, Fault::None, 0);
    config.manual_tick = true;
    // The fixture configures a 16 GiB guest. Start one byte below its gate.
    let available = Arc::new(AtomicU64::new(17 * 1024 * 1024 * 1024 - 1));
    let sampled = available.clone();
    *config
        .windows_runtime
        .available_memory_probe
        .lock()
        .unwrap() = Some(Arc::new(move || Ok(sampled.load(Ordering::SeqCst))));
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    (runner, agent, available)
}

fn assert_no_vm_setup(runner: &Runner, agent: &Agent, id: Uuid) {
    let inner = runner.core.inner.lock().unwrap();
    assert!(inner.starting.is_empty());
    assert!(inner.reserved.is_empty());
    assert!(agent.units.lock().unwrap().is_empty());
    assert!(job_artifacts(runner.config(), id)
        .iter()
        .all(|path| !path.exists()));
    let vm = runner.config().windows.as_ref().unwrap();
    assert_eq!(
        fs::read_dir(vm.layout_root.join("vm/caches"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn windows_backend_waits_for_host_memory_before_creating_vm() {
    let f = Fixture::new();
    source(&f);
    let (runner, agent, available) = memory_limited_runner(&f);
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    runner.tick().unwrap();

    let status = runner.job_status(r.job_id).unwrap();
    assert_eq!(status.state, "queued");
    assert_eq!(
        status.waiting_on.as_deref(),
        Some("host_memory (available 17407 MiB, need 17408 MiB)")
    );
    assert_no_vm_setup(&runner, &agent, r.job_id);

    available.fetch_add(1, Ordering::SeqCst);
    runner.tick().unwrap();
    let ended = terminal(&runner, r.job_id).await;
    assert_eq!(ended.outcome, Outcome::WindowsExit { code: 0 });
    assert_eq!(ended.ran, Some(Ran::Remote));
    assert_eq!(agent.units.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn windows_backend_host_memory_wait_expires_before_vm_setup() {
    for recover_before_dispatch in [false, true] {
        let f = Fixture::new();
        source(&f);
        let (runner, agent, available) = memory_limited_runner(&f);
        let (mut r, bytes) = request(&f);
        r.queue_wait_limit_s = 1;
        f.submit(&runner, &r, &bytes);
        runner.tick().unwrap();
        f.clock.fetch_add(1_001, Ordering::SeqCst);
        if recover_before_dispatch {
            available.fetch_add(1, Ordering::SeqCst);
        }
        runner.tick().unwrap();

        let ended = terminal(&runner, r.job_id).await;
        assert_eq!(
            ended.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::QueueWaitExceeded
            }
        );
        assert_eq!(ended.ran, Some(Ran::None));
        let detail = ended.refusal_detail().unwrap();
        assert!(
            detail.contains("waiting_on=host_memory (available 17407 MiB, need 17408 MiB)"),
            "{detail}"
        );
        assert_no_vm_setup(&runner, &agent, r.job_id);
    }
}

#[tokio::test]
async fn windows_backend_start_memory_failure_names_hyperv_error() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::None, 0);
    config.windows_vm = Some(Arc::new(|_, _, _| Ok(Box::new(ExitedChild(1)))));
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    let vm = runner.config().windows.as_ref().unwrap();
    let evidence = vm.layout_root.join("evidence");
    fs::create_dir_all(&evidence).unwrap();
    let record = serde_json::json!({
        "job": r.job_id,
        "event": "start-failed",
        "detail": "Hyper-V Worker 3122: Not enough memory in the system to start the virtual machine (0x8007000E)",
    });
    fs::write(
        evidence.join(format!("{}.jsonl", r.job_id)),
        format!("\u{feff}{record}\r\n"),
    )
    .unwrap();
    f.submit(&runner, &r, &bytes);

    let ended = terminal(&runner, r.job_id).await;
    assert_eq!(
        ended.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::WorkspaceSetupFailed
        }
    );
    assert_eq!(ended.ran, Some(Ran::None));
    let detail = ended.refusal_detail().unwrap();
    assert!(
        detail.contains(
            "Hyper-V could not start the job VM (16384 MiB requested): not enough host memory"
        ),
        "{detail}"
    );
    assert!(
        detail.contains("Hyper-V Worker 3122: Not enough memory in the system"),
        "{detail}"
    );
    assert_eq!(agent.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_slot_busy_comes_from_child_code_75_before_hello_deadline() {
    for code in [75, 74, 1, 0] {
        let f = Fixture::new();
        source(&f);
        let (mut c, a) = configure(&f, Fault::None, 0);
        c.windows_vm = Some(Arc::new(move |_, _, _| Ok(Box::new(ExitedChild(code)))));
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        let t = terminal(&runner, r.job_id).await;
        // The agent link reads the fixture's fake clock, which nothing advances
        // here, so a terminal outcome while it still reads below the reply
        // deadline proves the exit was noticed without waiting for that
        // deadline. Wall time isn't asserted: under a loaded parallel suite,
        // setup alone can take seconds.
        assert!(a.clock.load(Ordering::SeqCst) < motor_winagent::REPLY_TIMEOUT_MS);
        assert_eq!(
            t.outcome,
            Outcome::RefusedBeforeStart {
                reason: if code == 75 {
                    RefusalReason::RunnerFull
                } else {
                    RefusalReason::WorkspaceSetupFailed
                }
            }
        );
        let detail = t.refusal_detail().unwrap();
        if code == 75 {
            assert_eq!(detail, "windows_slot_busy");
        } else {
            assert!(detail.starts_with("prepare job workspace: "), "{detail}");
            assert!(
                detail.contains("Windows VM unit exited before agent reply"),
                "{detail}"
            );
        }
        assert_eq!(t.ran, Some(Ran::None));
        assert_eq!(t.retry_after_ms(), None);
        assert_eq!(a.clock.load(Ordering::SeqCst), 0);
        assert_eq!(a.starts.load(Ordering::SeqCst), 0);
        let vm = runner.config().windows.as_ref().unwrap();
        assert!(!vm
            .layout_root
            .join("vm/overlays")
            .join(format!("{}.qcow2", r.job_id))
            .exists());
    }
}

#[tokio::test]
async fn windows_backend_new_cache_is_100_gib_and_existing_disks_are_not_resized() {
    for existing in [false, true] {
        let f = Fixture::new();
        source(&f);
        let (mut c, a) = configure(&f, Fault::None, 0);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let original = c.windows_command.take().unwrap();
        c.windows_command = Some(Arc::new(move |program, args| {
            if program.ends_with("qemu-img") {
                recorded.lock().unwrap().push(args.to_vec());
            }
            original(program, args)
        }));
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let cache = runner
            .config()
            .windows
            .as_ref()
            .unwrap()
            .caches()
            .disk(&f.key);
        if existing {
            fs::write(&cache, b"smaller existing disk").unwrap();
        }
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        assert_eq!(
            terminal(&runner, r.job_id).await.outcome,
            Outcome::WindowsExit { code: 0 }
        );
        let calls = calls.lock().unwrap();
        let creates = calls
            .iter()
            .filter(|args| {
                args.first().is_some_and(|arg| arg == "create")
                    && args.contains(&cache.to_string_lossy().into_owned())
            })
            .collect::<Vec<_>>();
        assert_eq!(creates.len(), usize::from(!existing), "{calls:?}");
        if !existing {
            assert_eq!(creates[0].last().unwrap(), "100G");
        }
        assert!(!calls.iter().flatten().any(|arg| arg == "resize"));
        assert!(cache.exists());
        cleaned(runner.config(), r.job_id, &a);
    }
}

#[test]
fn windows_backend_hyperv_cache_is_100_gib_and_usage_query_never_mounts() {
    let script = include_str!("../../../../script/windows-runner/hyperv.ps1");
    assert!(script.contains("if (-not (Test-Path -LiteralPath $Cache)) { New-VHD -Path $Cache -Dynamic -SizeBytes 100GB | Out-Null }"));
    assert!(!script.contains("Resize-VHD"));
    let usage = script
        .split("'CacheUsage' {")
        .nth(1)
        .unwrap()
        .split("'Prepare' {")
        .next()
        .unwrap();
    assert!(usage.contains("Get-VHD -Path $Cache"));
    assert!(usage.contains("allocated_bytes=[UInt64]$disk.FileSize"));
    assert!(usage.contains("virtual_bytes=[UInt64]$disk.Size"));
    assert!(usage.contains("throw 'Invalid cache disk'"));
    assert!(usage.contains("throw 'Reparse cache disk refused'"));
    assert!(!usage.contains("Mount-VHD"));
}

#[tokio::test]
async fn windows_backend_nearly_full_cache_is_discarded_and_next_job_recreates_it() {
    let f = Fixture::new();
    source(&f);
    let (mut c, a) = configure(&f, Fault::None, 0);
    let report = Arc::new(Mutex::new(
        br#"{"actual-size":36,"virtual-size":40}"#.to_vec(),
    ));
    let current = report.clone();
    let agent = a.clone();
    let original = c.windows_command.take().unwrap();
    c.windows_command = Some(Arc::new(move |program, args| {
        if program.ends_with("qemu-img") && args.first().is_some_and(|arg| arg == "info") {
            assert!(
                agent.stops.load(Ordering::SeqCst) > 0,
                "only inspect a stopped VM's cache"
            );
            assert_eq!(args[1], "--output=json");
            return Ok(output(0, current.lock().unwrap().clone(), Vec::new()));
        }
        original(program, args)
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let cache = runner
        .config()
        .windows
        .as_ref()
        .unwrap()
        .caches()
        .disk(&f.key);
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    assert_eq!(
        terminal(&runner, r.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    cleaned(runner.config(), r.job_id, &a);
    assert!(
        !cache.exists(),
        "a cache at 90% allocated must be discarded"
    );
    for extension in ["attached", "json", "source-mtimes.json"] {
        assert!(!cache.with_extension(extension).exists());
    }
    *report.lock().unwrap() = br#"{"actual-size":20,"virtual-size":100}"#.to_vec();
    let (next, bytes) = request(&f);
    f.submit(&runner, &next, &bytes);
    assert_eq!(
        terminal(&runner, next.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    assert!(cache.exists());
    assert_eq!(a.starts.load(Ordering::SeqCst), 2);
    for path in job_artifacts(runner.config(), next.job_id) {
        assert!(!path.exists(), "{} remains", path.display());
    }
    assert_eq!(a.stops.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn windows_backend_unreported_cache_size_keeps_clean_disk() {
    for report in [
        Ok(output(0, b"{}".to_vec(), Vec::new())),
        Ok(output(1, Vec::new(), b"unsupported query".to_vec())),
        Err(io::Error::other("size probe unavailable")),
    ] {
        let f = Fixture::new();
        source(&f);
        let (mut c, a) = configure(&f, Fault::None, 0);
        let report = Mutex::new(Some(report));
        let original = c.windows_command.take().unwrap();
        c.windows_command = Some(Arc::new(move |program, args| {
            if program.ends_with("qemu-img") && args.first().is_some_and(|arg| arg == "info") {
                return report.lock().unwrap().take().unwrap();
            }
            original(program, args)
        }));
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let cache = runner
            .config()
            .windows
            .as_ref()
            .unwrap()
            .caches()
            .disk(&f.key);
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        assert_eq!(
            terminal(&runner, r.job_id).await.outcome,
            Outcome::WindowsExit { code: 0 }
        );
        assert!(cache.exists());
        assert!(!cache.with_extension("attached").exists());
        cleaned(runner.config(), r.job_id, &a);
    }
}

#[tokio::test]
async fn windows_backend_qemu_cache_serial_is_a_device_property_not_a_drive_option() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    assert_eq!(
        terminal(&runner, r.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    let units = a.units.lock().unwrap();
    let args = &units[0];
    let drives = args
        .windows(2)
        .filter(|pair| pair[0] == "-drive")
        .map(|pair| &pair[1])
        .collect::<Vec<_>>();
    assert_eq!(drives.len(), 2, "{args:?}");
    assert!(
        drives.iter().all(|drive| !drive.contains("serial=")),
        "serial is not a block backend option: {args:?}"
    );
    assert!(
        drives
            .iter()
            .any(|drive| drive.ends_with("format=qcow2,if=none,id=motor-os")),
        "OS backend must not create an implicit device: {args:?}"
    );
    assert!(
        drives
            .iter()
            .any(|drive| drive.ends_with("format=qcow2,if=none,id=motor-cache")),
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|pair| pair
            == [
                "-device",
                "virtio-blk-pci,drive=motor-cache,serial=motor-cache"
            ]),
        "{args:?}"
    );
    let devices = args
        .windows(2)
        .filter(|pair| pair[0] == "-device")
        .map(|pair| pair[1].as_str())
        .collect::<Vec<_>>();
    assert_eq!(devices, [
        "virtio-blk-pci,drive=motor-os,bootindex=0",
        "virtio-blk-pci,drive=motor-cache,serial=motor-cache",
        "virtio-serial-pci",
        "virtserialport,chardev=agent,name=org.cortexkit.motor.winagent.0",
    ], "only the OS disk may have a bootindex; disk/serial PCI device order must stay stable: {args:?}");
    cleaned(runner.config(), r.job_id, &a);
}

#[tokio::test]
async fn windows_backend_qemu_unit_has_confined_account_fixed_paths_limits_and_offline_devices() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    terminal(&runner, r.job_id).await;
    let units = a.units.lock().unwrap();
    let args = &units[0];
    for property in [
        "--wait",
        "--collect",
        "--property=User=motor-qemu",
        "--property=Slice=motor-jobs.slice",
        "--property=OOMScoreAdjust=900",
        "--property=OOMPolicy=kill",
        "--property=SupplementaryGroups=kvm",
        "--property=ProtectSystem=strict",
        "--property=ProtectHome=yes",
        "--property=NoNewPrivileges=yes",
        "--property=PrivateNetwork=yes",
        "--property=AllowedCPUs=12-15",
        "--property=CPUQuota=400%",
        "--property=TasksMax=256",
    ] {
        assert!(args.iter().any(|a| a == property), "missing {property}");
    }
    assert!(args.windows(2).any(|a| a == ["-nic", "none"]));
    assert!(args.windows(2).any(|a| a == ["-sandbox", "on"]));
    assert!(args.iter().any(|a| a == "-nodefaults"));
    assert!(args.windows(2).any(|a| a == ["-E", "75"]));
    let vm = runner.config().windows.as_ref().unwrap();
    let rw = args
        .iter()
        .find(|a| a.starts_with("--property=ReadWritePaths="))
        .unwrap();
    assert_eq!(
        rw,
        &format!(
            "--property=ReadWritePaths={} {} {}",
            vm.layout_root
                .join("vm/overlays")
                .join(format!("{}.qcow2", r.job_id))
                .display(),
            vm.caches().disk(&r.workspace_key).display(),
            vm.layout_root
                .join("vm/sockets")
                .join(r.job_id.to_string())
                .display()
        )
    );
    assert!(!rw.contains("baselines"));
    assert!(!rw.contains("state"));
    assert!(args.iter().any(|a| a.contains("motor.boot_nonce=")));
    assert!(!args.iter().any(|a| a.contains("motor-job-")));
}

#[tokio::test]
async fn windows_backend_tar_contains_only_m_and_selected_cargo_home_members() {
    let f = Fixture::new();
    source(&f);
    fs::write(f.main.join("Cargo.toml"),"[package]\nname='test'\nversion='0.1.0'\n[dependencies]\nsibling={path='../../source/commons'}\n").unwrap();
    fs::write(
        f.sibling.join("Cargo.toml"),
        "[package]\nname='sibling'\nversion='0.1.0'\n",
    )
    .unwrap();
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "-m", "sibling dependency"]);
    git(&f.sibling, &["add", "."]);
    git(&f.sibling, &["commit", "-m", "sibling crate"]);
    let (c, a) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    assert_eq!(
        terminal(&runner, r.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    let tree = a.tree.lock().unwrap();
    let names = tar::Archive::new(io::Cursor::new(&*tree))
        .entries()
        .unwrap()
        .map(|e| {
            e.unwrap()
                .path()
                .unwrap()
                .to_string_lossy()
                .trim_end_matches('/')
                .to_string()
        })
        .collect::<BTreeSet<_>>();
    assert!(names.contains(&format!("m{}/Cargo.toml", r.workspace_key)));
    assert!(names.contains(&format!("m{}/Cargo.toml", r.siblings[0].canonical_path)));
    let prepared_manifests = "cargo-home/motor-cargo-fetch.json";
    for name in [
        "cargo-home/registry/index/cache/index",
        "cargo-home/registry/cache/crates.io/pkg.crate",
        "cargo-home/git/db/mirror/HEAD",
        "cargo-home/git/checkouts/mirror/src/lib.rs",
    ] {
        assert!(names.contains(name));
    }
    assert!(names.iter().all(|name| name == "m"
        || name == prepared_manifests
        || name.starts_with("m/")
        || name.starts_with("cargo-home/registry/index")
        || name.starts_with("cargo-home/registry/cache")
        || name.starts_with("cargo-home/git/db")
        || name.starts_with("cargo-home/git/checkouts")
        || ["cargo-home/registry", "cargo-home/git", "cargo-home"].contains(&name.as_str())));
    assert!(names.contains(prepared_manifests));
    assert!(names
        .iter()
        .all(|name| !name.contains("/.git/")
            && (!name.ends_with(".json") || name == prepared_manifests)));
}

#[tokio::test]
async fn windows_backend_fetches_all_locked_platforms_including_android_and_arm64_windows() {
    let f = Fixture::new();
    source(&f);
    fs::write(
        f.main.join("Cargo.toml"),
        r#"[package]
name = "test"
version = "0.1.0"
edition = "2021"
[target.'cfg(target_os = "android")'.dependencies]
android_system_properties = "=0.1.6"
[target.aarch64-pc-windows-msvc.dependencies]
windows_aarch64_msvc = "=0.52.6"
"#,
    )
    .unwrap();
    fs::write(
        f.main.join("Cargo.lock"),
        format!(
            r#"version = 3
[[package]]
name = "test"
version = "0.1.0"
dependencies = ["android_system_properties", "windows_aarch64_msvc"]
[[package]]
name = "android_system_properties"
version = "0.1.6"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{}"
[[package]]
name = "windows_aarch64_msvc"
version = "0.52.6"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{}"
"#,
            "a".repeat(64),
            "b".repeat(64)
        ),
    )
    .unwrap();
    git(&f.main, &["add", "Cargo.toml", "Cargo.lock"]);
    git(
        &f.main,
        &["commit", "-m", "locked platform-specific dependencies"],
    );
    let (mut c, _) = configure(&f, Fault::None, 0);
    let original = c.windows_command.take().unwrap();
    let fetches = Arc::new(Mutex::new(Vec::new()));
    let observed = fetches.clone();
    c.windows_command = Some(Arc::new(move |program, args| {
        if args.iter().any(|arg| arg == "windows-prepare") {
            prep::execute_with_fetch(Path::new(args.last().unwrap()), |cmd| {
                let args: Vec<_> = cmd
                    .get_args()
                    .map(|arg| arg.to_str().unwrap().to_owned())
                    .collect();
                let manifest_index = args
                    .iter()
                    .position(|arg| arg == "--manifest-path")
                    .unwrap();
                let manifest = Path::new(&args[manifest_index + 1]);
                let lockfile = fs::read_to_string(manifest.with_file_name("Cargo.lock"))?;
                for package in ["android_system_properties", "windows_aarch64_msvc"] {
                    assert!(lockfile.contains(package), "missing locked {package}");
                }
                observed.lock().unwrap().push(args);
                Ok(())
            })?;
            return Ok(output(0, Vec::new(), Vec::new()));
        }
        original(program, args)
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert_eq!(t.outcome, Outcome::WindowsExit { code: 0 }, "{t:?}");
    let fetches = fetches.lock().unwrap();
    assert_eq!(fetches.len(), 1);
    let args = &fetches[0];
    assert!(
        !args.iter().any(|arg| arg.starts_with("--target")),
        "offline metadata needs all locked platforms, including Android and ARM64 Windows: {args:?}"
    );
    assert_eq!(&args[..3], ["fetch", "--locked", "--manifest-path"]);
}

#[tokio::test]
async fn windows_backend_fetches_tracked_nested_workspaces_and_tolerates_a_failed_nested_fetch() {
    let f = Fixture::new();
    source(&f);
    for name in ["broken", "playground"] {
        fs::create_dir_all(f.main.join(name).join("src")).unwrap();
        fs::write(
            f.main.join(name).join("Cargo.toml"),
            format!("[workspace]\n[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n"),
        )
        .unwrap();
        // A lockfile needs a package entry to reach the nested fetch step.
        fs::write(
            f.main.join(name).join("Cargo.lock"),
            format!("version = 3\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
        )
        .unwrap();
        fs::write(f.main.join(name).join("src/lib.rs"), "").unwrap();
    }
    fs::create_dir_all(f.main.join("malformed")).unwrap();
    fs::write(f.main.join("malformed/Cargo.lock"), "version = 3\n").unwrap();
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "-m", "nested workspaces"]);
    fs::create_dir_all(f.main.join("untracked")).unwrap();
    fs::write(f.main.join("untracked/Cargo.lock"), "version = 3\n").unwrap();
    let (mut c, a) = configure(&f, Fault::None, 0);
    let fetched = Arc::new(Mutex::new(Vec::new()));
    let observed = fetched.clone();
    let original = c.windows_command.take().unwrap();
    c.windows_command = Some(Arc::new(move |program, args| {
        if args.iter().any(|arg| arg == "windows-prepare") {
            prep::execute_with_fetch(Path::new(args.last().unwrap()), |cmd| {
                let args: Vec<_> = cmd.get_args().collect();
                let manifest = Path::new(
                    args[args
                        .iter()
                        .position(|arg| *arg == "--manifest-path")
                        .unwrap()
                        + 1],
                );
                let name = manifest
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                observed.lock().unwrap().push(name.clone());
                if name == "broken" {
                    return Err(io::Error::other("stale optional lockfile"));
                }
                let home = cmd
                    .get_envs()
                    .find(|(key, _)| *key == "CARGO_HOME")
                    .unwrap()
                    .1
                    .unwrap();
                let path = Path::new(home).join(format!("registry/cache/fixture/{name}.crate"));
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, b"fetched dependency")?;
                Ok(())
            })?;
            return Ok(output(0, Vec::new(), Vec::new()));
        }
        original(program, args)
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert_eq!(
        t.outcome,
        Outcome::WindowsExit { code: 0 },
        "{:?}",
        t.refusal_detail
    );
    assert_eq!(*fetched.lock().unwrap(), ["a", "broken", "playground"]);
    let tree = a.tree.lock().unwrap();
    let names: Vec<_> = tar::Archive::new(io::Cursor::new(&*tree))
        .entries()
        .unwrap()
        .map(|entry| {
            entry
                .unwrap()
                .path()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        names.contains(&"cargo-home/registry/cache/fixture/playground.crate".into()),
        "{names:?}"
    );
    assert!(
        names.contains(&"cargo-home/registry/cache/fixture/a.crate".into()),
        "{names:?}"
    );
}

#[tokio::test]
async fn windows_backend_snapshot_io_refusal_names_operation_entry_and_destination() {
    let f = Fixture::new();
    source(&f);
    fs::create_dir_all(f.main.join("blocked")).unwrap();
    fs::write(f.main.join("blocked/source.txt"), b"snapshot bytes").unwrap();
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "-m", "snapshot directory"]);
    let (mut c, a) = configure(&f, Fault::None, 0);
    let original = c.windows_command.take().unwrap();
    c.windows_command = Some(Arc::new(move |program, args| {
        if args.iter().any(|arg| arg == "windows-prepare") {
            let plan = Path::new(args.last().unwrap());
            let value: serde_json::Value = read_json(plan)?;
            let workspace = value["workspace"].as_str().unwrap();
            let blocked = Path::new(value["staging"].as_str().unwrap())
                .join("m")
                .join(workspace.trim_start_matches('/'))
                .join("blocked");
            fs::create_dir_all(blocked.parent().unwrap())?;
            fs::write(&blocked, b"not a directory")?;
            let error = prep::execute_with_registry(plan, |_, _, _, _| {
                panic!("extraction must fail before registry preparation")
            })
            .unwrap_err();
            let detail = error.to_string();
            assert!(detail.contains("create directory"), "{detail}");
            assert!(detail.contains("entry=blocked"), "{detail}");
            assert!(
                detail.contains(value["snapshots"][0]["commit"].as_str().unwrap()),
                "{detail}"
            );
            assert!(detail.contains("/blocked"), "{detail}");
            return Ok(output(
                1,
                Vec::new(),
                format!("{}\n", crate::windows::prep_error::error_line(&error)).into_bytes(),
            ));
        }
        original(program, args)
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert!(matches!(t.outcome, Outcome::RefusedBeforeStart { .. }));
    let detail = t.refusal_detail.unwrap();
    assert!(
        detail.contains("extract snapshots: create directory"),
        "{detail}"
    );
    assert!(detail.contains("entry=blocked"), "{detail}");
    assert!(detail.contains("/blocked"), "{detail}");
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_prep_step_failure_reaches_refusal_without_host_paths() {
    let f = Fixture::new();
    source(&f);
    let (mut c, a) = configure(&f, Fault::None, 0);
    let original = c.windows_command.take().unwrap();
    c.windows_command = Some(Arc::new(move |program, args| {
        if args.iter().any(|arg| arg == "windows-prepare") {
            assert!(args.iter().any(|arg| arg == "--pipe"));
            let error = prep::execute_with_fetch(Path::new(args.last().unwrap()), |cmd| {
                let home = cmd
                    .get_envs()
                    .find(|(key, _)| *key == "CARGO_HOME")
                    .unwrap()
                    .1
                    .unwrap();
                let checkout = Path::new(home).join("git/checkouts/dependency/rev");
                fs::create_dir_all(&checkout)?;
                let path =
                    std::ffi::CString::new(checkout.join("fifo").as_os_str().as_encoded_bytes())
                        .unwrap();
                assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                Ok(())
            })
            .unwrap_err();
            return Ok(output(
                1,
                Vec::new(),
                format!(
                    "Running as unit: motor-prep.service\n{}\nFinished with result: exit-code\n",
                    crate::windows::prep_error::error_line(&error)
                )
                .into_bytes(),
            ));
        }
        original(program, args)
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert!(matches!(t.outcome, Outcome::RefusedBeforeStart { .. }));
    let detail = t.refusal_detail.unwrap();
    assert!(
        detail.contains("windows prep: stage dependencies: special file: cargo-home/git/checkouts/dependency/rev/fifo"),
        "{detail}"
    );
    assert!(detail.contains("exit status: 1"), "{detail}");
    assert!(
        !detail.contains(f.scratch.path().to_str().unwrap()),
        "{detail}"
    );
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
    assert!(a.units.lock().unwrap().is_empty());
}

#[tokio::test]
async fn windows_backend_every_invalid_path_refuses_before_start_and_a_symlink_never_follows() {
    for name in [
        "CON",
        "nul.txt",
        "COM1.rs",
        "lpt9.x",
        "trailing.",
        "trailing ",
        "ads:stream",
        "back\\slash",
        "control\u{1}",
        "bad<",
        "bad>",
        "bad\"",
        "bad|",
        "bad?",
        "bad*",
    ] {
        let f = Fixture::new();
        source(&f);
        fs::write(f.main.join(name), b"invalid").unwrap();
        git(&f.main, &["add", "."]);
        git(&f.main, &["commit", "-m", "invalid path"]);
        let (c, a) = configure(&f, Fault::None, 0);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        let t = terminal(&runner, r.job_id).await;
        assert!(
            matches!(t.outcome, Outcome::RefusedBeforeStart { .. }),
            "{name}"
        );
        let detail = t.refusal_detail.unwrap();
        let quoted = format!("{name:?}");
        assert!(
            detail.contains(&quoted[1..quoted.len() - 1]),
            "{name}: {detail}"
        );
        assert_eq!(a.starts.load(Ordering::SeqCst), 0);
        assert!(a.units.lock().unwrap().is_empty());
    }
    // A symlink pointing outside the repository is staged as a file holding
    // the target's path text; the target itself is never read.
    let f = Fixture::new();
    source(&f);
    std::os::unix::fs::symlink("/etc/passwd", f.main.join("link")).unwrap();
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "-m", "link"]);
    let (c, a) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert_eq!(
        t.outcome,
        Outcome::WindowsExit { code: 0 },
        "{:?}",
        t.refusal_detail
    );
    let tree = a.tree.lock().unwrap();
    let mut staged = None;
    for entry in tar::Archive::new(io::Cursor::new(&*tree))
        .entries()
        .unwrap()
    {
        let mut entry = entry.unwrap();
        if entry.path().unwrap().to_string_lossy().ends_with("/link") {
            assert!(entry.header().entry_type().is_file());
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            staged = Some(text);
        }
    }
    assert_eq!(staged.as_deref(), Some("/etc/passwd"));
}

#[tokio::test]
async fn windows_backend_rejects_unsupported_manifests_but_accepts_cargo_config() {
    // An undeclared Git source is refused even when its scheme is allowed;
    // only a declared Git source backed by an uploaded Git bundle is accepted.
    // A password-bearing URL is refused before the job starts.
    for (file,body,offender) in [("Cargo.toml","[dependencies]\noutside={path='../../../../outside'}\n","outside"),("Cargo.toml","[dependencies]\nundeclared={git='https://unroutable.invalid/undeclared.git'}\n","undeclared"),("Cargo.lock","version=3\n[[package]]\nname='bad'\nversion='0.1.0'\nsource='registry+https://other.example/index'\n","https://other.example/index")] {
        let f = Fixture::new(); source(&f);
        fs::write(f.main.join(file),body).unwrap();
        git(&f.main,&["add","."]); git(&f.main,&["commit","-m","refusal"]);
        let (c,a) = configure(&f,Fault::None,0); let runner = Runner::open_with_backend(c,Box::new(FakeHost)).unwrap();
        let (r,bytes) = request(&f); f.submit(&runner,&r,&bytes); let t = terminal(&runner,r.job_id).await;
        assert!(matches!(t.outcome,Outcome::RefusedBeforeStart { .. })); assert!(t.refusal_detail.unwrap().contains(offender));
        assert_eq!(a.starts.load(Ordering::SeqCst),0); assert!(a.units.lock().unwrap().is_empty());
    }
    // A password-bearing URL is refused before the job starts, and the
    // credential never appears in the refusal detail.
    {
        let f = Fixture::new();
        source(&f);
        fs::write(
            f.main.join("Cargo.toml"),
            "[dependencies]\nsecret={git='https://user:secret@unroutable.invalid/private.git'}\n",
        )
        .unwrap();
        git(&f.main, &["add", "."]);
        git(&f.main, &["commit", "-m", "refusal"]);
        let (c, a) = configure(&f, Fault::None, 0);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, bytes) = request(&f);
        f.submit(&runner, &r, &bytes);
        let t = terminal(&runner, r.job_id).await;
        assert!(matches!(t.outcome, Outcome::RefusedBeforeStart { .. }));
        let detail = t.refusal_detail.unwrap();
        assert!(!detail.contains("secret"), "credential leaked: {detail}");
        assert!(
            detail.contains("undeclared")
                || detail.contains("unsupported")
                || detail.contains("redacted"),
            "{detail}"
        );
        assert_eq!(a.starts.load(Ordering::SeqCst), 0);
        assert!(a.units.lock().unwrap().is_empty());
    }

    let f = Fixture::new();
    source(&f);
    fs::create_dir_all(f.main.join(".cargo")).unwrap();
    fs::write(
        f.main.join(".cargo/config.toml"),
        "[build]\ntarget-dir='sentinel-target'\n[source.crates-io]\nreplace-with='evil'\n[source.evil]\nregistry='sparse+https://example.invalid/'\n",
    )
    .unwrap();
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "-m", "repository cargo config"]);
    let (c, a) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert_eq!(
        t.outcome,
        Outcome::WindowsExit { code: 0 },
        "{:?}",
        t.refusal_detail
    );
    cleaned(runner.config(), r.job_id, &a);
    assert_eq!(a.starts.load(Ordering::SeqCst), 1);
    assert_eq!(a.units.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn windows_backend_case_collisions_are_detected_before_case_insensitive_extraction() {
    let f = Fixture::new();
    source(&f);
    let oid = git(&f.main, &["hash-object", "-w", "Cargo.toml"]);
    let mut child = Command::new("git")
        .current_dir(&f.main)
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("100644 {oid}\tA.rs\n100644 {oid}\ta.rs\n").as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    let tree = git(&f.main, &["write-tree"]);
    let parent = git(&f.main, &["rev-parse", "HEAD"]);
    let commit = git(
        &f.main,
        &["commit-tree", &tree, "-p", &parent, "-m", "case collision"],
    );
    git(&f.main, &["update-ref", "HEAD", &commit]);
    let (c, a) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert!(matches!(t.outcome, Outcome::RefusedBeforeStart { .. }));
    let detail = t.refusal_detail.unwrap();
    assert!(
        detail.contains("case collision") && detail.contains("A.rs") && detail.contains("a.rs"),
        "unexpected refusal detail: {detail}"
    );
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_stages_a_tracked_symlink_as_a_file_holding_its_target() {
    let f = Fixture::new();
    source(&f);
    // Commit `link.txt` as a symlink (mode 120000) pointing at `Cargo.toml`.
    let mut child = Command::new("git")
        .current_dir(&f.main)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Cargo.toml")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let target = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    let mut child = Command::new("git")
        .current_dir(&f.main)
        .args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("120000 {target}\tlink.txt\n").as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    let tree = git(&f.main, &["write-tree"]);
    let parent = git(&f.main, &["rev-parse", "HEAD"]);
    let commit = git(
        &f.main,
        &["commit-tree", &tree, "-p", &parent, "-m", "tracked symlink"],
    );
    git(&f.main, &["update-ref", "HEAD", &commit]);
    let (c, a) = configure(&f, Fault::None, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert_eq!(
        t.outcome,
        Outcome::WindowsExit { code: 0 },
        "{:?}",
        t.refusal_detail
    );
    let tree = a.tree.lock().unwrap();
    let mut found = false;
    for entry in tar::Archive::new(io::Cursor::new(&*tree))
        .entries()
        .unwrap()
    {
        let mut entry = entry.unwrap();
        if entry
            .path()
            .unwrap()
            .to_string_lossy()
            .ends_with("/link.txt")
        {
            assert!(entry.header().entry_type().is_file());
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            assert_eq!(text, "Cargo.toml");
            found = true;
        }
    }
    assert!(found, "link.txt missing from the transferred tree");
    let selected = a.sealed.lock().unwrap();
    assert!(!selected.iter().any(|path| path.ends_with("/link.txt")));
    assert!(selected.iter().any(|path| path.ends_with("/Cargo.toml")));
    let sibling_prefix = format!("{}/", r.siblings[0].canonical_path.trim_start_matches('/'));
    assert!(selected
        .iter()
        .any(|path| path.starts_with(&sibling_prefix)));
    assert_eq!(t.source_read_only(), Some(true));
}

#[tokio::test]
async fn windows_backend_skipped_primary_or_sibling_files_report_false_without_refusal() {
    for sibling in [false, true] {
        let f = Fixture::new();
        source(&f);
        let repository = if sibling { &f.sibling } else { &f.main };
        fs::create_dir(repository.join("node_modules")).unwrap();
        fs::write(
            repository.join("node_modules/tracked"),
            b"tracked dependency input",
        )
        .unwrap();
        git(repository, &["add", "."]);
        git(repository, &["commit", "-m", "tracked dependency input"]);
        let (config, agent) = configure(&f, Fault::None, 0);
        let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
        let (request, bytes) = request(&f);
        f.submit(&runner, &request, &bytes);
        let result = terminal(&runner, request.job_id).await;
        assert_eq!(
            result.outcome,
            Outcome::WindowsExit { code: 0 },
            "{result:?}"
        );
        assert_eq!(result.source_read_only(), Some(false));
        assert_eq!(agent.starts.load(Ordering::SeqCst), 1);
        assert!(!agent
            .sealed
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.ends_with("/node_modules/tracked")));
    }
}

#[tokio::test]
async fn windows_backend_bad_source_ack_refuses_without_start_or_protection_claim() {
    let f = Fixture::new();
    source(&f);
    let (config, agent) = configure(&f, Fault::SealAck, 0);
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    f.submit(&runner, &request, &bytes);
    let result = terminal(&runner, request.job_id).await;
    assert!(matches!(result.outcome, Outcome::RefusedBeforeStart { .. }));
    assert_eq!(result.source_read_only(), None);
    assert_eq!(agent.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_unreleased_prepared_and_execution_drop_each_clean_once() {
    for transfer in [false, true] {
        let f = Fixture::new();
        source(&f);
        let (c, a) = configure(&f, Fault::None, 0);
        let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
        let (r, _) = request(&f);
        for (repo, local) in [
            (&r.repository_root, &f.main),
            (&r.siblings[0].canonical_path, &f.sibling),
        ] {
            let mirror = runner.core.trees.ensure_mirror(repo).unwrap();
            git(&mirror, &["fetch", text(local), "HEAD"]);
        }
        let setup = Setup {
            cache_write_account: None,
            id: r.job_id,
            memory_mib: None,
            request: r,
            cpus: vec![12, 13, 14, 15],
            base: false,
            recorded: BTreeMap::new(),
            snapshots: None,
            #[cfg(target_os = "linux")]
            previous_snapshot: None,
        };
        let prepared = WindowsBackend
            .materialize(runner.config(), &runner.core.trees, &setup)
            .unwrap();
        if transfer {
            let launch = WindowsBackend
                .launch(runner.config(), &runner.core.trees, &setup, &prepared, 4)
                .unwrap();
            drop(prepared);
            assert_eq!(a.stops.load(Ordering::SeqCst), 0);
            drop(launch);
        } else {
            drop(prepared);
        }
        let vm = runner.config().windows.as_ref().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while vm
                .layout_root
                .join("staging")
                .join(setup.id.to_string())
                .exists()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cleaned(runner.config(), setup.id, &a);
        assert_eq!(a.starts.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn windows_backend_failed_refusal_persistence_retries_at_maintenance_without_holding_slot() {
    let f = Fixture::new();
    source(&f);
    let (mut c, a) = configure(&f, Fault::None, 0);
    let writes_restored = Arc::new(AtomicBool::new(false));
    let restored = writes_restored.clone();
    c.before_job_write = Some(Arc::new(move |path| {
        if !restored.load(Ordering::SeqCst)
            && read_json::<Job>(path)
                .is_ok_and(|job| job.setup_ms.is_some() && job.started_ms.is_none())
        {
            return Err(io::Error::other("injected storage outage"));
        }
        Ok(())
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    let t = terminal(&runner, r.job_id).await;
    assert!(matches!(
        t.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::WorkspaceSetupFailed
        }
    ));
    assert_eq!(
        t.refusal_detail(),
        Some("execution gate was not opened: start_not_persisted")
    );
    assert_eq!(t.ran, Some(Ran::None));
    assert_eq!(t.retry_after_ms(), None);
    cleaned(runner.config(), r.job_id, &a);
    assert!(!runner
        .core
        .inner
        .lock()
        .unwrap()
        .pending_start_refusals
        .is_empty());
    assert_eq!(Runner::held_weight(&runner.core.inner.lock().unwrap()), 0);
    writes_restored.store(true, Ordering::SeqCst);
    runner.maintenance().unwrap();
    assert!(runner
        .core
        .inner
        .lock()
        .unwrap()
        .pending_start_refusals
        .is_empty());
    let durable: Job = read_json(&runner.record_path(r.job_id)).unwrap();
    assert!(matches!(
        durable.terminal.unwrap().outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::WorkspaceSetupFailed
        }
    ));
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_private_git_routes_verified_mirror_with_or_without_bundle() {
    private_git_routes(false, "https://unroutable.invalid/private.git").await;
}

#[tokio::test]
async fn windows_backend_reuses_git_dependency_shared_by_root_and_nested_lockfiles() {
    private_git_routes(true, "https://unroutable.invalid/private.git").await;
}

#[tokio::test]
async fn windows_backend_bundled_ssh_git_source_is_accepted() {
    // A private repo over ssh, identified by an ssh URL with a username, is
    // fetched from its uploaded bundle through the local mirror.
    private_git_routes(false, "ssh://git@unroutable.invalid/private.git").await;
}

async fn private_git_routes(nested: bool, url: &str) {
    let url = url.to_owned();
    let f = Fixture::new();
    source(&f);
    let commit = git(&f.sibling, &["rev-parse", "HEAD"]);
    let reference = format!("refs/ck-motor/dep/{commit}");
    git(&f.sibling, &["update-ref", &reference, &commit]);
    let bundle = f.scratch.join("dep.bundle");
    git(&f.sibling, &["bundle", "create", text(&bundle), &reference]);
    let dependency_bytes = fs::read(bundle).unwrap();
    fs::write(f.main.join("Cargo.toml"),format!("[package]\nname='test'\nversion='0.1.0'\n[dependencies]\nprivate={{git='{url}',rev='{commit}'}}\n")).unwrap();
    fs::write(f.main.join("Cargo.lock"),format!("version=3\n[[package]]\nname='private'\nversion='0.1.0'\nsource='git+{url}?rev={commit}#{commit}'\n")).unwrap();
    if nested {
        for name in ["nested", "second-nested"] {
            let directory = f.main.join("tools").join(name);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("Cargo.toml"), format!("[package]\nname='{name}'\nversion='0.1.0'\n[dependencies]\nprivate={{git='{url}',rev='{commit}'}}\n")).unwrap();
            fs::copy(f.main.join("Cargo.lock"), directory.join("Cargo.lock")).unwrap();
        }
    }
    git(&f.main, &["add", "."]);
    git(&f.main, &["commit", "-m", "private dependency"]);
    let (mut c, a) = configure(&f, Fault::None, 0);
    let fetches = Arc::new(AtomicU64::new(0));
    let captured = fetches.clone();
    let original = c.windows_command.take().unwrap();
    let asserted_url = url.clone();
    c.windows_command = Some(Arc::new(move |program, args| {
        if args.iter().any(|a| a == "windows-prepare") {
            prep::execute_with_fetch(Path::new(args.last().unwrap()), |cmd| {
                captured.fetch_add(1, Ordering::SeqCst);
                let env = cmd
                    .get_envs()
                    .filter_map(|(k, v)| {
                        v.map(|v| {
                            (
                                k.to_string_lossy().to_string(),
                                v.to_string_lossy().to_string(),
                            )
                        })
                    })
                    .collect::<BTreeMap<_, _>>();
                assert_eq!(env["GIT_CONFIG_COUNT"], "2");
                assert!(env["GIT_CONFIG_KEY_0"].starts_with("url.file://"));
                assert!(env["GIT_CONFIG_KEY_0"].ends_with(".insteadOf"));
                assert_eq!(env["GIT_CONFIG_VALUE_0"], asserted_url);
                assert_eq!(env["GIT_CONFIG_KEY_1"], "safe.directory");
                assert!(env["GIT_CONFIG_VALUE_1"].contains("/git-deps/"));
                fs::create_dir_all(Path::new(&env["CARGO_HOME"]).join("git/checkouts/private"))?;
                fs::write(
                    Path::new(&env["CARGO_HOME"]).join("git/checkouts/private/source"),
                    b"verified mirror source",
                )?;
                Ok(())
            })?;
            return Ok(output(0, Vec::new(), Vec::new()));
        }
        original(program, args)
    }));
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    for with_bundle in [true, false] {
        let (mut r, bytes) = request(&f);
        r.git_dependencies = vec![GitDependency {
            url: url.clone(),
            commits: vec![commit.clone()],
            bundle: with_bundle.then(|| BundleManifest {
                index: 2,
                repository: url.clone(),
                length: dependency_bytes.len() as u64,
                sha256: format!("{:x}", Sha256::digest(&dependency_bytes)),
            }),
        }];
        if nested {
            r.git_dependencies.push(GitDependency {
                url: url.clone(),
                commits: vec![commit.clone()],
                bundle: None,
            });
        }
        assert!(matches!(
            runner.accept(r.clone()).unwrap(),
            Admission::Accepted(_)
        ));
        let mut manifests = r.bundles.clone();
        if let Some(bundle) = r.git_dependencies[0].bundle.clone() {
            manifests.push(bundle);
        }
        let mut upload = Upload::new(runner.spool_dir(r.job_id), &manifests).unwrap();
        for (index, data) in bytes.iter().enumerate() {
            upload
                .chunk(Frame::BundleChunk {
                    index: index as u32,
                    offset: 0,
                    data: BytePayload(data.clone()),
                })
                .unwrap();
        }
        if with_bundle {
            upload
                .chunk(Frame::BundleChunk {
                    index: 2,
                    offset: 0,
                    data: BytePayload(dependency_bytes.clone()),
                })
                .unwrap();
        }
        runner.fetch_run(&r, &upload.directory, true).unwrap();
        assert_eq!(
            terminal(&runner, r.job_id).await.outcome,
            Outcome::WindowsExit { code: 0 }
        );
    }
    assert_eq!(a.starts.load(Ordering::SeqCst), 2);
    assert_eq!(fetches.load(Ordering::SeqCst), if nested { 6 } else { 2 });
    assert!(tar::Archive::new(io::Cursor::new(&*a.tree.lock().unwrap()))
        .entries()
        .unwrap()
        .any(|e| e
            .unwrap()
            .path()
            .unwrap()
            .to_string_lossy()
            .contains("cargo-home/git/checkouts/private/source")));
}

#[tokio::test]
async fn windows_backend_withdrawal_during_boot_destroys_prepared_vm() {
    let f = Fixture::new();
    source(&f);
    let (c, a) = configure(&f, Fault::Hello, 0);
    let runner = Runner::open_with_backend(c, Box::new(FakeHost)).unwrap();
    let (r, bytes) = request(&f);
    f.submit(&runner, &r, &bytes);
    phase(&a, 1).await;
    f.clock
        .fetch_add(r.queue_wait_limit_s * 1000 + 1, Ordering::SeqCst);
    assert!(matches!(
        runner.withdraw(r.job_id).unwrap(),
        WithdrawOutcome::Withdrawn
    ));
    let t = terminal(&runner, r.job_id).await;
    assert!(matches!(t.outcome, Outcome::RefusedBeforeStart { .. }));
    assert_eq!(t.ran, Some(Ran::None));
    tokio::time::timeout(Duration::from_secs(5), async {
        while runner
            .core
            .inner
            .lock()
            .unwrap()
            .starting
            .contains(&r.job_id)
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    cleaned(runner.config(), r.job_id, &a);
    assert_eq!(a.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_backend_cleanup_failure_discards_cache_after_known_exit() {
    struct FailedCleanup(Box<dyn UnitChild>);
    impl UnitChild for FailedCleanup {
        fn agent_stream(&mut self) -> Option<UnixStream> {
            self.0.agent_stream()
        }
        fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
            self.0.try_wait()
        }
        fn stop(&mut self) -> io::Result<()> {
            self.0.stop()?;
            Err(io::Error::other("injected cleanup failure"))
        }
    }
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::None, 0);
    let spawn = config.windows_vm.take().unwrap();
    config.windows_vm = Some(Arc::new(move |args, nonce, path| {
        Ok(Box::new(FailedCleanup(spawn(args, nonce, path)?)))
    }));
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    f.submit(&runner, &request, &bytes);
    assert_eq!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::WindowsExit { code: 0 }
    );
    assert_eq!(agent.stops.load(Ordering::SeqCst), 1);
    let disk = runner
        .config()
        .windows
        .as_ref()
        .unwrap()
        .caches()
        .disk(&request.workspace_key);
    assert!(!disk.exists());
    runner.maintenance().unwrap();
    cleaned(runner.config(), request.job_id, &agent);
    assert_eq!(unit_alive(&runner, request.job_id), Some(false));
}

fn unit_alive(runner: &Runner, id: Uuid) -> Option<bool> {
    runner
        .unit_alive(Some(platform::ProcessIdentity {
            pid: 0,
            start: 0,
            unit: Some(id),
        }))
        .unwrap()
}

struct StopFailures {
    remaining: AtomicU64,
    attempts: AtomicU64,
    alive: AtomicBool,
}
struct FailingStop {
    child: Box<dyn UnitChild>,
    failures: Arc<StopFailures>,
}
impl UnitChild for FailingStop {
    fn agent_stream(&mut self) -> Option<UnixStream> {
        self.child.agent_stream()
    }
    fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        // The guest protocol can finish while the QEMU unit is still alive.
        if self.failures.alive.load(Ordering::SeqCst) {
            Ok(None)
        } else {
            self.child.try_wait()
        }
    }
    fn stop(&mut self) -> io::Result<()> {
        self.failures.attempts.fetch_add(1, Ordering::SeqCst);
        if self.failures.remaining.load(Ordering::SeqCst) > 0 {
            self.failures.remaining.fetch_sub(1, Ordering::SeqCst);
            return Err(io::Error::other("injected live unit stop failure"));
        }
        self.child.stop()?;
        self.failures.alive.store(false, Ordering::SeqCst);
        Ok(())
    }
}
fn fail_stops(config: &mut Config, remaining: u64) -> Arc<StopFailures> {
    let failures = Arc::new(StopFailures {
        remaining: AtomicU64::new(remaining),
        attempts: AtomicU64::new(0),
        alive: AtomicBool::new(false),
    });
    let spawn = config.windows_vm.take().unwrap();
    let first = AtomicBool::new(true);
    let captured = failures.clone();
    config.windows_vm = Some(Arc::new(move |args, nonce, path| {
        let child = spawn(args, nonce, path)?;
        if first.swap(false, Ordering::SeqCst) {
            captured.alive.store(true, Ordering::SeqCst);
            Ok(Box::new(FailingStop {
                child,
                failures: captured.clone(),
            }))
        } else {
            Ok(child)
        }
    }));
    let captured = failures.clone();
    config.systemd_command = Some(Arc::new(move |args| {
        Ok(output(
            0,
            if args.first() == Some(&"show") {
                if captured.alive.load(Ordering::SeqCst) {
                    b"LoadState=loaded\nActiveState=active\nSubState=running\n".to_vec()
                } else {
                    b"LoadState=not-found\nActiveState=inactive\nSubState=dead\n".to_vec()
                }
            } else {
                Vec::new()
            },
            Vec::new(),
        ))
    }));
    failures
}

#[tokio::test]
async fn windows_backend_stop_failure_once_is_retried_at_maintenance() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::RejectStart, 0);
    let failures = fail_stops(&mut config, 1);
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    f.submit(&runner, &request, &bytes);
    assert_eq!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::OutcomeUnknown
    );
    assert_eq!(failures.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(unit_alive(&runner, request.job_id), Some(true));
    for path in job_artifacts(runner.config(), request.job_id) {
        assert!(path.exists(), "live unit lost {}", path.display());
    }
    runner.maintenance().unwrap();
    assert_eq!(failures.attempts.load(Ordering::SeqCst), 2);
    assert!(!failures.alive.load(Ordering::SeqCst));
    assert_eq!(unit_alive(&runner, request.job_id), Some(false));
    cleaned(runner.config(), request.job_id, &agent);
    let caches = runner.config().windows.as_ref().unwrap().caches();
    let disk = caches.disk(&request.workspace_key);
    assert!(!disk.exists());
    assert!(!caches.marker(&disk).exists());
    runner.maintenance().unwrap();
    assert_eq!(failures.attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn windows_backend_repeated_stop_failure_preserves_live_unit_files() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::RejectStart, 0);
    let failures = fail_stops(&mut config, u64::MAX);
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (first, bytes) = request(&f);
    f.submit(&runner, &first, &bytes);
    assert_eq!(
        terminal(&runner, first.job_id).await.outcome,
        Outcome::OutcomeUnknown
    );
    for expected in 2..=3 {
        runner.maintenance().unwrap();
        assert_eq!(failures.attempts.load(Ordering::SeqCst), expected);
        assert_eq!(unit_alive(&runner, first.job_id), Some(true));
        assert!(failures.alive.load(Ordering::SeqCst));
        assert_eq!(agent.stops.load(Ordering::SeqCst), 0);
        for path in job_artifacts(runner.config(), first.job_id) {
            assert!(path.exists(), "live unit lost {}", path.display());
        }
        let caches = runner.config().windows.as_ref().unwrap().caches();
        let disk = caches.disk(&first.workspace_key);
        assert!(disk.exists());
        assert!(caches.marker(&disk).exists());
    }
    let (mut second, bytes) = request(&f);
    second.workspace_key = Path::new(&first.workspace_key)
        .with_file_name("cleanup-next")
        .to_string_lossy()
        .into_owned();
    second.cwd = second.workspace_key.clone();
    f.submit(&runner, &second, &bytes);
    assert_eq!(
        terminal(&runner, second.job_id).await.outcome,
        Outcome::OutcomeUnknown
    );
    assert_eq!(agent.units.lock().unwrap().len(), 2);
    assert_eq!(agent.stops.load(Ordering::SeqCst), 1);
    assert!(failures.alive.load(Ordering::SeqCst));
    failures.remaining.store(0, Ordering::SeqCst);
    runner.maintenance().unwrap();
    for path in job_artifacts(runner.config(), first.job_id) {
        assert!(!path.exists(), "{} remains", path.display());
    }
    assert_eq!(agent.stops.load(Ordering::SeqCst), 2);
    assert_eq!(unit_alive(&runner, first.job_id), Some(false));
}

#[tokio::test]
async fn windows_backend_reclaim_preserves_terminal_staging_held_by_live_unit() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::RejectStart, 0);
    let failures = fail_stops(&mut config, u64::MAX);
    let pressure = Arc::new(AtomicBool::new(false));
    let probe = pressure.clone();
    config.free_space_floor_bytes = 1;
    config.free_space_probe =
        Arc::new(move |_| Ok(if probe.load(Ordering::SeqCst) { 0 } else { 100 }));
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    f.submit(&runner, &request, &bytes);
    assert_eq!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::OutcomeUnknown
    );
    pressure.store(true, Ordering::SeqCst);
    assert!(runner.ensure_disk_space().unwrap().is_some());
    assert!(failures.alive.load(Ordering::SeqCst));
    assert_eq!(unit_alive(&runner, request.job_id), Some(true));
    for path in job_artifacts(runner.config(), request.job_id) {
        assert!(
            path.exists(),
            "reclaim removed live unit's {}",
            path.display()
        );
    }
    failures.remaining.store(0, Ordering::SeqCst);
    runner.maintenance().unwrap();
    cleaned(runner.config(), request.job_id, &agent);
    assert_eq!(unit_alive(&runner, request.job_id), Some(false));
}

#[tokio::test]
async fn windows_backend_cleanup_accepts_collected_unit_only_after_confirmed_exit() {
    for (kill_code, stop_code) in [(1, 0), (0, 1), (1, 1)] {
        let f = Fixture::new();
        source(&f);
        let (mut config, agent) = configure(&f, Fault::RejectStart, 0);
        let probes = Arc::new(AtomicU64::new(0));
        let captured = probes.clone();
        config.systemd_command = Some(Arc::new(move |args| {
            let (code, stdout) = match args[0] {
                "kill" => (kill_code, Vec::new()),
                "stop" => (stop_code, Vec::new()),
                "show" => {
                    captured.fetch_add(1, Ordering::SeqCst);
                    (
                        0,
                        b"LoadState=not-found\nActiveState=inactive\nSubState=dead\n".to_vec(),
                    )
                }
                _ => (0, Vec::new()),
            };
            Ok(output(code, stdout, b"unit already collected".to_vec()))
        }));
        let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
        let (request, bytes) = request(&f);
        f.submit(&runner, &request, &bytes);
        assert_eq!(
            terminal(&runner, request.job_id).await.outcome,
            Outcome::OutcomeUnknown
        );
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert!(!runner
            .config()
            .windows_runtime
            .cleanup_pending(request.job_id));
        cleaned(runner.config(), request.job_id, &agent);
        assert!(!runner
            .config()
            .windows
            .as_ref()
            .unwrap()
            .caches()
            .disk(&request.workspace_key)
            .exists());
    }
}

#[tokio::test]
async fn windows_backend_failed_systemctl_stop_retains_live_files_until_maintenance() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::RejectStart, 0);
    let live = Arc::new(AtomicBool::new(true));
    let captured = live.clone();
    config.systemd_command = Some(Arc::new(move |args| {
        Ok(output(
            if args[0] == "stop" { 1 } else { 0 },
            if args[0] == "show" {
                if captured.load(Ordering::SeqCst) {
                    b"LoadState=loaded\nActiveState=active\nSubState=running\n".to_vec()
                } else {
                    b"LoadState=not-found\nActiveState=inactive\nSubState=dead\n".to_vec()
                }
            } else {
                Vec::new()
            },
            b"injected systemctl stop failure".to_vec(),
        ))
    }));
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    f.submit(&runner, &request, &bytes);
    assert_eq!(
        terminal(&runner, request.job_id).await.outcome,
        Outcome::OutcomeUnknown
    );
    assert_eq!(agent.stops.load(Ordering::SeqCst), 0);
    assert_eq!(unit_alive(&runner, request.job_id), Some(true));
    for path in job_artifacts(runner.config(), request.job_id) {
        assert!(path.exists(), "live unit lost {}", path.display());
    }
    let caches = runner.config().windows.as_ref().unwrap().caches();
    let disk = caches.disk(&request.workspace_key);
    assert!(disk.exists());
    assert!(caches.marker(&disk).exists());
    assert!(caches
        .attach(&request.workspace_key, (runner.config().clock)())
        .is_err());
    live.store(false, Ordering::SeqCst);
    runner.maintenance().unwrap();
    cleaned(runner.config(), request.job_id, &agent);
    assert!(!disk.exists());
    assert!(!caches.marker(&disk).exists());
    assert_eq!(unit_alive(&runner, request.job_id), Some(false));
}

#[tokio::test]
async fn windows_backend_hard_cancel_discards_collected_unit_cache_before_reuse() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::Silent, 0);
    config.systemd_command = Some(Arc::new(|args| {
        Ok(output(
            if args[0] == "stop" { 1 } else { 0 },
            if args[0] == "show" {
                b"LoadState=not-found\nActiveState=inactive\nSubState=dead\n".to_vec()
            } else {
                Vec::new()
            },
            b"unit already collected".to_vec(),
        ))
    }));
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let caches = runner.config().windows.as_ref().unwrap().caches();
    for attempt in 0..2 {
        let (request, bytes) = request(&f);
        f.submit(&runner, &request, &bytes);
        tokio::time::timeout(Duration::from_secs(5), async {
            while agent.starts.load(Ordering::SeqCst) != attempt + 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let disk = caches.disk(&request.workspace_key);
        assert_eq!(
            fs::read(&disk).unwrap(),
            b"fake qcow2",
            "a later VM saw the cancelled cache"
        );
        fs::write(&disk, b"cancelled cache canary").unwrap();
        runner.cancel(request.job_id).unwrap();
        f.clock.fetch_add(2_000, Ordering::SeqCst);
        runner.tick().unwrap();
        let terminal = terminal(&runner, request.job_id).await;
        assert_eq!(terminal.outcome, Outcome::OutcomeUnknown);
        assert_eq!(terminal.killed, Some(Killed::Cancel));
        for path in job_artifacts(runner.config(), request.job_id) {
            assert!(!path.exists(), "{} remains", path.display());
        }
        assert_eq!(agent.stops.load(Ordering::SeqCst), attempt + 1);
        assert!(
            !disk.exists(),
            "hard cancel retained its disk before maintenance"
        );
        assert!(!caches.marker(&disk).exists());
        assert!(!runner
            .config()
            .windows_runtime
            .cleanup_pending(request.job_id));
    }
}

#[tokio::test]
async fn windows_backend_start_failure_with_never_loaded_unit_discards_all_files() {
    let f = Fixture::new();
    source(&f);
    let (mut config, agent) = configure(&f, Fault::None, 0);
    config.windows_vm = Some(Arc::new(|_, _, _| {
        Err(io::Error::other(
            "injected VM start failure before unit creation",
        ))
    }));
    let probes = Arc::new(Mutex::new(Vec::new()));
    let captured = probes.clone();
    config.systemd_command = Some(Arc::new(move |args| {
        let (code, stdout) = match args[0] {
            "kill" | "stop" => {
                captured.lock().unwrap().push(args[0].to_string());
                (1, Vec::new())
            }
            "show" => {
                captured.lock().unwrap().push(args[0].to_string());
                (
                    1,
                    b"LoadState=not-found\nActiveState=inactive\nSubState=dead\n".to_vec(),
                )
            }
            _ => (0, Vec::new()),
        };
        Ok(output(code, stdout, b"Unit was never loaded".to_vec()))
    }));
    let runner = Runner::open_with_backend(config, Box::new(FakeHost)).unwrap();
    let (request, bytes) = request(&f);
    f.submit(&runner, &request, &bytes);
    let terminal = terminal(&runner, request.job_id).await;
    assert!(matches!(
        terminal.outcome,
        Outcome::RefusedBeforeStart { .. }
    ));
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(*probes.lock().unwrap(), ["kill", "stop", "show"]);
    assert_eq!(agent.starts.load(Ordering::SeqCst), 0);
    assert!(!runner
        .config()
        .windows_runtime
        .cleanup_pending(request.job_id));
    for path in job_artifacts(runner.config(), request.job_id) {
        assert!(!path.exists(), "failed start retained {}", path.display());
    }
    let caches = runner.config().windows.as_ref().unwrap().caches();
    let disk = caches.disk(&request.workspace_key);
    assert!(!disk.exists());
    assert!(!caches.marker(&disk).exists());
    runner.maintenance().unwrap();
    assert_eq!(*probes.lock().unwrap(), ["kill", "stop", "show"]);
    assert!(!runner
        .config()
        .windows_runtime
        .cleanup_pending(request.job_id));
}
