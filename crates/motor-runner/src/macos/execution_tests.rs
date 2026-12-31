use super::super::tests::{build_disk_marker, write_build_disk, write_build_disk_marker};
use super::*;
use crate::test_helpers::CanonicalScratchDir as ScratchDir;
const NONCE: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn macos_job_command_reports_source_cleanliness_without_caller_overrides() {
    crate::workspace::source_env_tests::assert_job_source_env(job_command);
}

fn transport(root: &Path, running: bool) -> (Transport, UnixStream) {
    let runtime = Runtime::default();
    let entry = runtime
        .begin(root, Uuid::now_v7(), "/Users/test/repo")
        .unwrap();
    transport_for_entry(entry, running)
}

pub(crate) fn running_test_session(
    config: &Config,
    request: &motor_protocol::Run,
) -> (impl FnOnce() -> io::Result<ExecutionOutcome>, UnixStream) {
    let entry = config
        .macos_runtime
        .begin(&config.state_root, request.job_id, &request.workspace_key)
        .unwrap();
    let (mut transport, peer) = transport_for_entry(entry, true);
    let wait = move || {
        let (tx, _rx) = mpsc::sync_channel(4);
        run_output(&mut transport, &tx, &tx).map(|(outcome, _)| outcome)
    };
    (wait, peer)
}

fn transport_for_entry(entry: Arc<Entry>, running: bool) -> (Transport, UnixStream) {
    let (socket, peer) = UnixStream::pair().unwrap();
    socket.set_nonblocking(true).unwrap();
    let mut protocol = Protocol::with_profile(Profile::Macos, NONCE).unwrap();
    if running {
        protocol
            .accept(
                Peer::Agent,
                &Frame::Hello {
                    version: motor_winagent::MACOS_PROTOCOL_VERSION,
                    nonce: NONCE.into(),
                },
            )
            .unwrap();
        protocol
            .accept(
                Peer::Host,
                &Frame::TreeEnd {
                    command: motor_winagent::Command {
                        command: "true".into(),
                        cwd: "/Users/test/repo".into(),
                        workspace: "/Users/test/repo".into(),
                        source_commit: "a".repeat(40),
                        env: Default::default(),
                    },
                },
            )
            .unwrap();
        protocol.accept(Peer::Agent, &Frame::Started {}).unwrap();
    }
    (
        Transport {
            socket,
            input: Vec::new(),
            protocol,
            entry,
            deadline: None,
            acceptor: None,
        },
        peer,
    )
}
#[test]
fn signal_is_preserved_and_output_precedes_terminal_status() {
    for terminal in [Frame::exit(7), Frame::Signal { signal: 11 }] {
        let scratch = ScratchDir::new("macos-output");
        let (mut transport, mut peer) = transport(&scratch.join("state"), true);
        for (stream, bytes) in [
            (Stream::Stdout, b"one".to_vec()),
            (Stream::Stderr, b"error".to_vec()),
            (Stream::Stdout, b"two".to_vec()),
        ] {
            motor_winagent::write_frame(&mut peer, &Frame::Output { stream, bytes }).unwrap();
        }
        motor_winagent::write_frame(&mut peer, &terminal).unwrap();
        let (stdout_tx, stdout_rx) = mpsc::sync_channel(4);
        let (stderr_tx, stderr_rx) = mpsc::sync_channel(4);
        let outcome = run_output(&mut transport, &stdout_tx, &stderr_tx)
            .unwrap()
            .0
            .wire();
        drop(stdout_tx);
        drop(stderr_tx);
        assert_eq!(
            stdout_rx.into_iter().flatten().collect::<Vec<_>>(),
            b"onetwo"
        );
        assert_eq!(
            stderr_rx.into_iter().flatten().collect::<Vec<_>>(),
            b"error"
        );
        assert_eq!(
            outcome,
            if matches!(terminal, Frame::Exit { .. }) {
                motor_protocol::Outcome::Exit { code: 7 }
            } else {
                motor_protocol::Outcome::Signal { signal: 11 }
            }
        );
    }
}
#[test]
fn an_exit_frames_pipeline_report_is_kept_only_when_plausible() {
    for (sent, kept) in [
        (Some(vec![1, 0]), Some(vec![1, 0])),
        (None, None),
        (Some(vec![1]), None),
        (Some(vec![1, 999]), None),
        (Some(vec![0; 65]), None),
    ] {
        let scratch = ScratchDir::new("macos-pipestatus");
        let (mut transport, mut peer) = transport(&scratch.join("state"), true);
        let exit = Frame::Exit {
            code: 0,
            pipestatus: sent,
        };
        motor_winagent::write_frame(&mut peer, &exit).unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let outcome = run_output(&mut transport, &tx, &tx).unwrap().0.wire();
        assert_eq!(outcome, motor_protocol::Outcome::Exit { code: 0 });
        assert_eq!(*transport.entry.pipestatus.lock().unwrap(), kept);
    }
}
#[test]
fn missing_exit_or_signal_names_output_incomplete() {
    let scratch = ScratchDir::new("macos-incomplete");
    let (mut transport, peer) = transport(&scratch.join("state"), true);
    drop(peer);
    let (tx, _) = mpsc::sync_channel(1);
    let error = run_output(&mut transport, &tx, &tx).unwrap_err();
    assert!(error.to_string().contains("output_incomplete"));
}
#[derive(Clone, Default)]
struct LogBytes(Arc<Mutex<Vec<u8>>>);
impl Write for LogBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn boot_and_hello_share_a_five_minute_deadline() {
    assert_eq!(BOOT_HELLO_TIMEOUT, Duration::from_secs(300));
}

#[test]
fn setup_phases_log_one_timed_line_for_success_or_failure_without_paths() {
    let job_id = Uuid::now_v7();
    let logs = LogBytes::default();
    let phases = [
        "workspace_staging",
        "vm_slot_wait",
        "source_seal",
        "disk_preparation",
        "vm_boot_service_report",
        "service_report_to_hello",
        "tree_end_to_started",
    ];
    tracing::subscriber::with_default(
        motor_protocol::logging::LineSubscriber::new("[runner]", logs.clone()),
        || {
            for phase in phases {
                SetupPhase::new(job_id, phase).run(|| Ok(())).unwrap();
                let error = SetupPhase::new(job_id, phase)
                    .run(|| Err::<(), _>(io::Error::other("/secret/path")))
                    .unwrap_err();
                assert!(error.to_string().contains(phase), "{error}");
            }
        },
    );
    let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(lines.len(), phases.len() * 2, "{output}");
    for (pair, phase) in lines.as_chunks::<2>().0.iter().zip(phases) {
        for line in pair {
            assert!(line.contains(" INFO "), "{line}");
            assert!(line.contains(&format!("job_id={job_id}")), "{line}");
            assert!(line.contains(&format!("phase={phase}")), "{line}");
            assert!(line.contains("elapsed_ms="), "{line}");
            assert!(line.contains("macOS setup phase finished"), "{line}");
        }
        assert!(pair[0].contains("success=true"), "{}", pair[0]);
        assert!(pair[1].contains("success=false"), "{}", pair[1]);
    }
    assert!(!output.contains("/secret/path"), "{output}");
}

#[test]
fn hello_timeout_refusal_names_its_phase_and_elapsed_time() {
    let scratch = ScratchDir::new("macos-hello-timeout-phase");
    let (transport, _peer) = transport(&scratch.join("state"), false);
    let mut config = Config::new(scratch.join("state"), "macos");
    let tool = super::super::Tool {
        path: "/unused".into(),
        sha256: String::new(),
    };
    config.macos = Some(Arc::new(lifecycle::VmConfig {
        job_vms: 2,
        build_disk_reserve_gib: 128,
        image: "/sealed-image".into(),
        helper: "/unused".into(),
        tools: super::super::Tools {
            cargo: tool.clone(),
            rustc: tool.clone(),
            bun: tool.clone(),
            git: tool,
        },
        toolchain_version: "sealed".into(),
        hold_window: None,
    }));
    let error = agent_hello(
        &config,
        &transport.entry,
        NONCE.into(),
        transport.socket,
        &mut io::empty(),
        Instant::now(),
    )
    .err()
    .unwrap()
    .to_string();
    assert!(error.contains("service_report_to_hello"), "{error}");
    assert!(
        error.contains("failed after ") && error.contains(" ms:"),
        "{error}"
    );
    assert!(error.contains("macOS agent timed out"), "{error}");
}

#[test]
fn agent_reason_for_a_missing_exit_is_logged_with_the_job_id() {
    let scratch = ScratchDir::new("macos-agent-reason");
    let (mut transport, mut peer) = transport(&scratch.join("state"), true);
    let job_id = transport.entry.owned.lock().unwrap().record.id;
    for bytes in [
        b"warning: from the job\n".to_vec(),
        b"motor: the build disk could not be released: Resource busy\n".to_vec(),
    ] {
        motor_winagent::write_frame(
            &mut peer,
            &Frame::Output {
                stream: Stream::Stderr,
                bytes,
            },
        )
        .unwrap();
    }
    drop(peer);
    let logs = LogBytes::default();
    let (tx, rx) = mpsc::sync_channel(4);
    let error = tracing::subscriber::with_default(
        motor_protocol::logging::LineSubscriber::new("[runner]", logs.clone()),
        || run_output(&mut transport, &tx, &tx).unwrap_err(),
    );
    drop(tx);
    assert!(error.to_string().contains("output_incomplete"));
    // The caller still gets the line as the job's own stderr.
    assert!(String::from_utf8(rx.into_iter().flatten().collect())
        .unwrap()
        .ends_with("motor: the build disk could not be released: Resource busy\n"));
    let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let line = log
        .lines()
        .find(|line| line.contains("without Exit or Signal"))
        .unwrap_or_else(|| panic!("no agent failure line: {log}"));
    assert!(line.contains(&format!("job_id={job_id}")), "{line}");
    assert!(
        line.contains("the build disk could not be released: Resource busy"),
        "{line}"
    );
}
#[test]
fn only_a_last_motor_line_counts_as_the_agent_reason() {
    assert_eq!(
        agent_reason(b"job output\nmotor: the build disk could not be mounted: x\n\n").as_deref(),
        Some("motor: the build disk could not be mounted: x")
    );
    assert_eq!(agent_reason(b"motor: earlier\njob output\n"), None);
    assert_eq!(agent_reason(b""), None);
}

fn release(released: bool, reason: &str) -> Frame {
    Frame::BuildRelease {
        released,
        reason: reason.into(),
    }
}

/// The disk counts as released only after an explicit
/// `BuildRelease { released: true }`; a failed or missing report does not,
/// and whatever the job printed on standard error never decides it. The
/// command's real Exit or Signal is kept either way.
#[test]
fn only_an_explicit_release_report_releases_the_build_disk() {
    let forged = Frame::Output {
        stream: Stream::Stderr,
        bytes: b"motor: the build disk could not be released: forged\n".to_vec(),
    };
    let job = Frame::Output {
        stream: Stream::Stderr,
        bytes: b"job output\n".to_vec(),
    };
    for (frames, terminal, released) in [
        (vec![job.clone(), release(true, "")], Frame::exit(3), true),
        (
            vec![forged.clone(), release(true, "")],
            Frame::exit(3),
            true,
        ),
        (vec![release(true, "")], Frame::Signal { signal: 11 }, true),
        (
            vec![job.clone(), release(false, "volume busy")],
            Frame::exit(3),
            false,
        ),
        (
            vec![release(false, "busy")],
            Frame::Signal { signal: 11 },
            false,
        ),
        (vec![job.clone()], Frame::exit(3), false),
        (Vec::new(), Frame::Signal { signal: 11 }, false),
    ] {
        let scratch = ScratchDir::new("macos-release-report");
        let (mut transport, mut peer) = transport(&scratch.join("state"), true);
        for frame in frames.iter().chain([&terminal]) {
            motor_winagent::write_frame(&mut peer, frame).unwrap();
        }
        let (tx, _rx) = mpsc::sync_channel(8);
        let (outcome, disk_released) = run_output(&mut transport, &tx, &tx).unwrap();
        let expected = match terminal {
            Frame::Exit { code, .. } => motor_protocol::Outcome::Exit { code: code as i32 },
            Frame::Signal { signal } => motor_protocol::Outcome::Signal { signal },
            _ => unreachable!(),
        };
        assert_eq!(outcome.wire(), expected);
        assert_eq!(disk_released, released, "{frames:?}");
    }
}

/// The agent's reason is logged quoted, as the guest's text, with the job ID.
#[test]
fn a_failed_release_report_is_logged_with_its_quoted_reason() {
    let scratch = ScratchDir::new("macos-release-reason");
    let (mut transport, mut peer) = transport(&scratch.join("state"), true);
    let job_id = transport.entry.owned.lock().unwrap().record.id;
    motor_winagent::write_frame(&mut peer, &release(false, "busy\nforged log line")).unwrap();
    motor_winagent::write_frame(&mut peer, &Frame::exit(0)).unwrap();
    let logs = LogBytes::default();
    let (tx, _rx) = mpsc::sync_channel(8);
    tracing::subscriber::with_default(
        motor_protocol::logging::LineSubscriber::new("[runner]", logs.clone()),
        || assert!(!run_output(&mut transport, &tx, &tx).unwrap().1),
    );
    let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let line = log
        .lines()
        .find(|line| line.contains("could not release the build disk"))
        .unwrap_or_else(|| panic!("no release line: {log}"));
    assert!(line.contains(&format!("job_id={job_id}")), "{line}");
    assert!(line.contains("busy\\nforged log line"), "{line}");
    assert!(!log.lines().any(|line| line.starts_with("forged")), "{log}");
}

/// Lines with the diagnostic prefix come from the job's standard error,
/// where the job can print them too: they are logged as job output, and at
/// most `BUILD_DIAGNOSTIC_MAX_LINES` per job.
#[test]
fn diagnostic_prefixed_lines_are_bounded_and_logged_as_job_output() {
    let scratch = ScratchDir::new("macos-diagnostic-bound");
    let (mut transport, mut peer) = transport(&scratch.join("state"), true);
    let mut bytes = Vec::new();
    for index in 0..20 {
        bytes.extend(format!("motor: build-volume diagnostic watch: forged {index}\n").bytes());
    }
    motor_winagent::write_frame(
        &mut peer,
        &Frame::Output {
            stream: Stream::Stderr,
            bytes,
        },
    )
    .unwrap();
    motor_winagent::write_frame(&mut peer, &Frame::exit(0)).unwrap();
    let logs = LogBytes::default();
    let (tx, rx) = mpsc::sync_channel(8);
    tracing::subscriber::with_default(
        motor_protocol::logging::LineSubscriber::new("[runner]", logs.clone()),
        || run_output(&mut transport, &tx, &tx).unwrap(),
    );
    drop(tx);
    // The caller still gets every line.
    assert_eq!(
        String::from_utf8(rx.into_iter().flatten().collect())
            .unwrap()
            .lines()
            .count(),
        20
    );
    let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let logged: Vec<_> = log.lines().filter(|line| line.contains("forged")).collect();
    assert_eq!(logged.len(), BUILD_DIAGNOSTIC_MAX_LINES, "{log}");
    assert!(
        logged
            .iter()
            .all(|line| line.contains("job standard error")),
        "{log}"
    );
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("are not logged"))
            .count(),
        1,
        "{log}"
    );
}

#[test]
fn build_volume_diagnostics_survive_split_frames_and_are_logged_with_the_job_id() {
    let scratch = ScratchDir::new("macos-diagnostics");
    let (mut transport, mut peer) = transport(&scratch.join("state"), true);
    let job_id = transport.entry.owned.lock().unwrap().record.id;
    for bytes in [
        b"job-private-output\nmotor: build-vol".as_slice(),
        b"ume diagnostic after-attach: inode=2\n",
        b"motor: build-volume diagnostic before-detach: f_mntonname=share\n",
        b"motor: build-volume diagnostic detach-failed: f_fsid=[3,4]\n",
    ] {
        motor_winagent::write_frame(
            &mut peer,
            &Frame::Output {
                stream: Stream::Stderr,
                bytes: bytes.to_vec(),
            },
        )
        .unwrap();
    }
    drop(peer);
    let logs = LogBytes::default();
    let (tx, _rx) = mpsc::sync_channel(8);
    tracing::subscriber::with_default(
        motor_protocol::logging::LineSubscriber::new("[runner]", logs.clone()),
        || assert!(run_output(&mut transport, &tx, &tx).is_err()),
    );
    let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    for phase in ["after-attach", "before-detach", "detach-failed"] {
        let line = log
            .lines()
            .find(|line| line.contains(phase))
            .unwrap_or_else(|| panic!("missing {phase}: {log}"));
        assert!(line.contains(&format!("job_id={job_id}")), "{line}");
    }
    assert!(!log.contains("job-private-output"));
}

#[test]
fn diagnostic_line_buffer_is_bounded_and_recovers_after_overlong_job_output() {
    let mut lines = DiagnosticLines::default();
    let mut reported = Vec::new();
    lines.push(&vec![b'x'; BUILD_DIAGNOSTIC_MAX_BYTES * 2], |_| {
        panic!("not a diagnostic")
    });
    assert_eq!(lines.line.len(), BUILD_DIAGNOSTIC_MAX_BYTES);
    lines.push(
        b"\nmotor: build-volume diagnostic before-detach: ok\n",
        |line| reported.push(line.unwrap().to_owned()),
    );
    assert_eq!(
        reported,
        ["motor: build-volume diagnostic before-detach: ok"]
    );
}

#[test]
fn staged_target_log_uses_lstat_type_and_inode() {
    use std::os::unix::fs::{symlink, MetadataExt};
    let scratch = ScratchDir::new("macos-stage-log");
    let target = scratch.join("target");
    let logs = LogBytes::default();
    let job_id = Uuid::now_v7();
    std::fs::create_dir(&target).unwrap();
    let inode = std::fs::symlink_metadata(&target).unwrap().ino();
    tracing::subscriber::with_default(
        motor_protocol::logging::LineSubscriber::new("[runner]", logs.clone()),
        || log_staged_target(job_id, &target),
    );
    std::fs::remove_dir(&target).unwrap();
    symlink("absent", &target).unwrap();
    tracing::subscriber::with_default(
        motor_protocol::logging::LineSubscriber::new("[runner]", logs.clone()),
        || log_staged_target(job_id, &target),
    );
    let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains(&format!("job_id={job_id}")), "{log}");
    assert!(log.contains(&format!("inode={inode}")), "{log}");
    assert!(log.contains("path_type=directory"), "{log}");
    assert!(log.contains("path_type=symlink"), "{log}");
}
#[test]
fn wrong_agent_version_refuses_with_image_name_before_command() {
    let scratch = ScratchDir::new("macos-agent-version");
    let (mut transport, mut peer) = transport(&scratch.join("state"), false);
    let mut acceptor =
        motor_macvm::SessionAcceptor::new(NONCE.into(), "sealed-image-27".into()).unwrap();
    acceptor.claim().unwrap();
    transport.acceptor = Some(acceptor);
    motor_winagent::write_frame(
        &mut peer,
        &Frame::Hello {
            version: 99,
            nonce: NONCE.into(),
        },
    )
    .unwrap();
    let error = transport.receive().unwrap_err().to_string();
    assert!(
        error.contains("guest_agent_version") && error.contains("sealed-image-27"),
        "{error}"
    );
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        peer.read(&mut [0; 1]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}
#[test]
fn blocked_output_and_unresponsive_agent_both_observe_cancel_within_two_seconds() {
    for blocked in [false, true] {
        let scratch = ScratchDir::new("macos-cancel-io");
        let (mut transport, mut peer) = transport(&scratch.join("state"), true);
        let entry = transport.entry.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        if blocked {
            for _ in 0..3 {
                motor_winagent::write_frame(
                    &mut peer,
                    &Frame::Output {
                        stream: Stream::Stdout,
                        bytes: vec![1; 1024],
                    },
                )
                .unwrap();
            }
        }
        let worker = std::thread::spawn(move || run_output(&mut transport, &tx, &tx));
        if blocked {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !entry.output_blocked.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
        }
        let now = Instant::now();
        entry.cancel_job(false);
        let error = worker.join().unwrap().unwrap_err();
        assert!(backend::VmInterruption::from_error(&error).is_none());
        assert!(now.elapsed() < Duration::from_secs(2));
        drop(rx);
        drop(peer);
    }
}
fn staged(root: &Path, id: Uuid) -> Staged {
    let tree = root.join("jobs").join(id.to_string());
    let workspace = tree.join("Users/test/repo");
    std::fs::create_dir_all(&workspace).unwrap();
    Staged {
        tree: tree.clone(),
        workspace,
        cargo_home: tree.join("cargo-home"),
        siblings: vec![],
        prepared_javascript_directories: vec![],
        warnings: String::new(),
        source_files: vec![],
    }
}

#[test]
fn linked_worktree_sibling_alias_shares_the_read_only_snapshot() {
    let scratch = ScratchDir::new("macos-sibling-alias");
    let mut staged = staged(&scratch, Uuid::now_v7());
    let host = staged.tree.join("Users/test/subconscious");
    staged
        .siblings
        .push(("/Users/test/subconscious".into(), host.clone()));
    let workspace = "/Users/test/worktrees/branch";
    let siblings = sibling_shares(workspace, &staged).unwrap();
    assert_eq!(
        siblings,
        vec![
            ShareLocation {
                host: host.clone(),
                tag: "sibling-0".into(),
                guest: "/Users/test/subconscious".into(),
            },
            ShareLocation {
                host,
                tag: "sibling-1".into(),
                guest: "/Users/test/worktrees/subconscious".into(),
            },
        ]
    );
    let job = JobVmConfig::new(JobVmRequest {
        clone: scratch.join("clone"),
        nonce_disk: scratch.join("nonce"),
        workspace: ShareLocation {
            host: staged.workspace,
            tag: "workspace".into(),
            guest: workspace.into(),
        },
        siblings: siblings.clone(),
        cargo_home: ShareLocation {
            host: staged.cargo_home,
            tag: "cargo-home".into(),
            guest: motor_macvm::CARGO_HOME.into(),
        },
    })
    .unwrap();
    assert_eq!(job.shares().len(), 4);
    for (share, location) in job.shares()[1..3].iter().zip(siblings) {
        assert_eq!(share.location, location);
        assert!(share.read_only);
    }
}

#[test]
#[cfg(unix)]
fn sibling_alias_map_uses_existing_guest_roles_in_canonical_then_alias_order() {
    let scratch = ScratchDir::new("macos-sibling-agent-compatibility");
    let mut staged = staged(&scratch, Uuid::now_v7());
    staged.siblings = [
        "/Users/test/subconscious",
        "/Users/test/worktrees/adjacent",
        "/Users/other/third",
    ]
    .into_iter()
    .map(|canonical| {
        (
            canonical.to_owned(),
            staged.tree.join(canonical.trim_start_matches('/')),
        )
    })
    .collect();
    let workspace = "/Users/test/worktrees/branch";
    let siblings = sibling_shares(workspace, &staged).unwrap();
    assert_eq!(
        siblings
            .iter()
            .map(|share| (share.tag.as_str(), share.guest.to_str().unwrap()))
            .collect::<Vec<_>>(),
        vec![
            ("sibling-0", "/Users/test/subconscious"),
            ("sibling-1", "/Users/test/worktrees/adjacent"),
            ("sibling-2", "/Users/other/third"),
            ("sibling-3", "/Users/test/worktrees/subconscious"),
            ("sibling-4", "/Users/test/worktrees/third"),
        ]
    );
    assert_eq!(siblings[0].host, siblings[3].host);
    assert_eq!(siblings[2].host, siblings[4].host);
    let job = JobVmConfig::new(JobVmRequest {
        clone: scratch.join("clone"),
        nonce_disk: scratch.join("nonce"),
        workspace: ShareLocation {
            host: staged.workspace,
            tag: "workspace".into(),
            guest: workspace.into(),
        },
        siblings,
        cargo_home: ShareLocation {
            host: staged.cargo_home,
            tag: "cargo-home".into(),
            guest: motor_macvm::CARGO_HOME.into(),
        },
    })
    .unwrap();
    let mounts = job.mounts();
    assert!(mounts[1..6].iter().all(|mount| mount.read_only));
    motor_macagent::mounts::validate(&mounts).unwrap();
}

#[test]
fn adjacent_workspace_sibling_has_no_alias_share() {
    let scratch = ScratchDir::new("macos-sibling-adjacent");
    let mut staged = staged(&scratch, Uuid::now_v7());
    let host = staged.tree.join("Users/test/subconscious");
    staged
        .siblings
        .push(("/Users/test/subconscious".into(), host.clone()));
    assert_eq!(
        sibling_shares("/Users/test/repo", &staged).unwrap(),
        vec![ShareLocation {
            host,
            tag: "sibling-0".into(),
            guest: "/Users/test/subconscious".into(),
        }]
    );
}

/// A job's runtime entry with its workspace lock and an empty job clone
/// directory holding the blank build disk that `clone_image` creates.
fn job(root: &Path, runtime: &Runtime) -> Arc<Entry> {
    let entry = runtime
        .begin(root, Uuid::now_v7(), "/Users/test/repo")
        .unwrap();
    runtime.workspace(root, &entry).unwrap();
    let clone = entry.owned.lock().unwrap().record.paths.clone.clone();
    std::fs::create_dir_all(&clone).unwrap();
    motor_macvm::create_blank_build_disk(&clone.join(motor_macvm::BUILD_DISK)).unwrap();
    entry
}
fn kept(root: &Path) -> std::path::PathBuf {
    root.join("targets")
        .join(lifecycle::image("/Users/test/repo"))
}
fn job_disk(entry: &Entry) -> std::path::PathBuf {
    entry
        .owned
        .lock()
        .unwrap()
        .record
        .paths
        .clone
        .join(motor_macvm::BUILD_DISK)
}
fn finish(runtime: &Runtime, root: &Path, entry: &Entry) {
    entry.owned.lock().unwrap().record.stop_proven = true;
    runtime.finish(root, entry);
}

#[test]
fn kept_build_disk_is_cloned_per_job_and_replaced_only_after_stop_proof() {
    let scratch = ScratchDir::new("macos-build-disk-swap");
    let root = scratch.join("state");
    let config = Config::new(&root, "macos");
    let runtime = Runtime::default();
    let entry = job(&root, &runtime);
    write_build_disk(&kept(&root), b"old");
    build_disk_in(&config, &entry).unwrap();
    assert_eq!(build_disk_marker(&job_disk(&entry), 3), b"old");
    // The job writes its own clone; the kept disk is a different file.
    write_build_disk_marker(&job_disk(&entry), b"new");
    assert_eq!(build_disk_marker(&kept(&root), 3), b"old");
    assert!(
        target_out(&config, &entry).is_err(),
        "publication requires the stop proof"
    );
    assert_eq!(build_disk_marker(&kept(&root), 3), b"old");
    runtime.stop(&root, &entry).unwrap();
    target_out(&config, &entry).unwrap();
    assert_eq!(build_disk_marker(&kept(&root), 3), b"new");
    assert_eq!(
        std::fs::metadata(kept(&root)).unwrap().len(),
        motor_macvm::BUILD_DISK_SIZE
    );
    assert!(!job_disk(&entry).exists());
    finish(&runtime, &root, &entry);
    assert_eq!(build_disk_marker(&kept(&root), 3), b"new");
}

#[test]
fn publishing_a_kept_build_disk_records_only_its_own_workspace_key() {
    let scratch = ScratchDir::new("macos-build-disk-affinity");
    let root = scratch.join("state");
    let mut config = Config::new(&root, "macos");
    config.vm_tenant_channels = Some(scratch.join("channels"));
    let runtime = Runtime::default();
    let entry = job(&root, &runtime);
    let id = entry.owned.lock().unwrap().record.id;
    let path = config.state_dir().join("jobs").join(id.to_string());
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(
        path.join("record.json"),
        br#"{"workspace_key_hash":"broker-affinity-key"}"#,
    )
    .unwrap();
    assert!(lifecycle::warm_disks(&config).unwrap().is_empty());
    runtime.stop(&root, &entry).unwrap();
    target_out(&config, &entry).unwrap();
    assert_eq!(
        lifecycle::warm_disks(&config).unwrap()[0].1,
        "broker-affinity-key"
    );
    finish(&runtime, &root, &entry);

    let direct = job(&root, &runtime);
    let id = direct.owned.lock().unwrap().record.id;
    let path = config.state_dir().join("jobs").join(id.to_string());
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("record.json"), b"{}").unwrap();
    runtime.stop(&root, &direct).unwrap();
    target_out(&config, &direct).unwrap();
    assert!(kept(&root).is_file());
    assert!(lifecycle::warm_disks(&config).unwrap().is_empty());
    finish(&runtime, &root, &direct);
}
#[test]
fn nearly_full_kept_disk_is_set_aside_at_ninety_percent_allocated() {
    let size = motor_macvm::BUILD_DISK_SIZE;
    let threshold = size / 100 * 90;
    for (allocated, full) in [
        (0, false),
        (threshold - 1, false),
        (threshold, true),
        (size, true),
    ] {
        assert_eq!(build_disk_nearly_full(allocated), full, "{allocated}");
    }
    // A kept disk well below the threshold is still cloned in.
    let scratch = ScratchDir::new("macos-build-disk-allocated");
    let root = scratch.join("state");
    let config = Config::new(&root, "macos");
    let runtime = Runtime::default();
    let entry = job(&root, &runtime);
    write_build_disk(&kept(&root), b"old");
    build_disk_in(&config, &entry).unwrap();
    assert_eq!(build_disk_marker(&job_disk(&entry), 3), b"old");
    runtime.stop(&root, &entry).unwrap();
    finish(&runtime, &root, &entry);
}
#[test]
fn first_job_formats_a_blank_disk_and_its_publication_creates_the_kept_disk() {
    let scratch = ScratchDir::new("macos-build-disk-first");
    let root = scratch.join("state");
    let config = Config::new(&root, "macos");
    let runtime = Runtime::default();
    let entry = job(&root, &runtime);
    build_disk_in(&config, &entry).unwrap();
    // The blank disk stays: all zero, so the guest formats it.
    assert_eq!(build_disk_marker(&job_disk(&entry), 4096), vec![0; 4096]);
    assert!(!kept(&root).exists());
    runtime.stop(&root, &entry).unwrap();
    target_out(&config, &entry).unwrap();
    assert_eq!(
        std::fs::metadata(kept(&root)).unwrap().len(),
        motor_macvm::BUILD_DISK_SIZE
    );
    finish(&runtime, &root, &entry);
}
#[test]
fn old_build_folder_is_deleted_only_after_the_first_build_disk_is_published() {
    let scratch = ScratchDir::new("macos-build-disk-migration");
    let root = scratch.join("state");
    let config = Config::new(&root, "macos");
    let runtime = Runtime::default();
    let legacy = root
        .join("targets")
        .join(lifecycle::key("/Users/test/repo"));
    std::fs::create_dir_all(legacy.join("debug")).unwrap();
    std::fs::write(legacy.join("debug/app"), "old build").unwrap();
    // A job that never publishes leaves the old folder alone.
    let failed = job(&root, &runtime);
    build_disk_in(&config, &failed).unwrap();
    failed.cancel.cancel();
    runtime.stop(&root, &failed).unwrap();
    assert!(target_out(&config, &failed).is_err());
    finish(&runtime, &root, &failed);
    assert!(legacy.join("debug/app").exists());
    assert!(!kept(&root).exists());
    let entry = job(&root, &runtime);
    build_disk_in(&config, &entry).unwrap();
    // The old folder is never cloned into the disk: the first job builds cold.
    assert_eq!(build_disk_marker(&job_disk(&entry), 4096), vec![0; 4096]);
    runtime.stop(&root, &entry).unwrap();
    target_out(&config, &entry).unwrap();
    assert!(kept(&root).exists());
    assert!(!legacy.exists());
    finish(&runtime, &root, &entry);
}
#[test]
fn nothing_is_published_without_terminal_status_stop_proof_or_with_cancel() {
    assert!(publishable(false, true, true));
    for (cancelled, stop_proven, terminal) in [
        (true, true, true),
        (false, false, true),
        (false, true, false),
        (true, false, false),
    ] {
        assert!(!publishable(cancelled, stop_proven, terminal));
    }
    let scratch = ScratchDir::new("macos-build-disk-cancel");
    let root = scratch.join("state");
    let config = Config::new(&root, "macos");
    let runtime = Runtime::default();
    write_build_disk(&kept(&root), b"old");
    let entry = job(&root, &runtime);
    build_disk_in(&config, &entry).unwrap();
    write_build_disk_marker(&job_disk(&entry), b"new");
    runtime.stop(&root, &entry).unwrap();
    entry.cancel.cancel();
    assert!(target_out(&config, &entry).is_err());
    assert_eq!(build_disk_marker(&kept(&root), 3), b"old");
    finish(&runtime, &root, &entry);
    assert_eq!(build_disk_marker(&kept(&root), 3), b"old");
}
#[test]
fn kept_disk_of_another_size_is_not_cloned_and_a_resized_job_disk_is_not_published() {
    let scratch = ScratchDir::new("macos-build-disk-size");
    let root = scratch.join("state");
    let config = Config::new(&root, "macos");
    let runtime = Runtime::default();
    std::fs::create_dir_all(root.join("targets")).unwrap();
    std::fs::write(kept(&root), "short").unwrap();
    let entry = job(&root, &runtime);
    build_disk_in(&config, &entry).unwrap();
    assert_eq!(build_disk_marker(&job_disk(&entry), 5), vec![0; 5]);
    std::fs::OpenOptions::new()
        .write(true)
        .open(job_disk(&entry))
        .unwrap()
        .set_len(4096)
        .unwrap();
    runtime.stop(&root, &entry).unwrap();
    assert!(target_out(&config, &entry).is_err());
    assert_eq!(std::fs::read(kept(&root)).unwrap(), b"short");
    finish(&runtime, &root, &entry);
}
#[test]
fn staged_target_becomes_the_link_to_the_build_mount_without_following_a_link() {
    use std::os::unix::fs::symlink;
    let scratch = ScratchDir::new("macos-target-link");
    let root = scratch.join("state");
    let staged = staged(&root, Uuid::now_v7());
    let sentinel = scratch.join("sentinel");
    std::fs::create_dir(&sentinel).unwrap();
    std::fs::write(sentinel.join("whole"), "unchanged").unwrap();
    symlink(&sentinel, staged.workspace.join("target")).unwrap();
    target_in(&staged).unwrap();
    let target = staged.workspace.join("target");
    assert_eq!(
        std::fs::read_link(&target).unwrap(),
        Path::new("/private/var/motor/build")
    );
    assert_eq!(
        std::fs::read_to_string(sentinel.join("whole")).unwrap(),
        "unchanged"
    );
    assert!(target_link_kept(&staged));
    // A snapshot's own target/ directory is replaced too.
    std::fs::remove_file(&target).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("stale"), "from the checkout").unwrap();
    assert!(!target_link_kept(&staged));
    target_in(&staged).unwrap();
    assert!(target_link_kept(&staged));
}

/// After the job, only the very link the runner made counts as kept, and any
/// link at `target` is removed before the change scan, never followed.
#[test]
fn a_replaced_target_link_is_not_kept_and_every_link_is_removed_unfollowed() {
    use std::os::unix::fs::symlink;
    let scratch = ScratchDir::new("macos-target-kept");
    let staged = staged(&scratch.join("state"), Uuid::now_v7());
    let target = staged.workspace.join("target");
    assert!(!target_link_kept(&staged));
    remove_target_link(&staged).unwrap();
    let sentinel = scratch.join("sentinel");
    std::fs::create_dir(&sentinel).unwrap();
    std::fs::write(sentinel.join("whole"), "unchanged").unwrap();
    for link in [
        sentinel.as_path(),
        Path::new("/private/var/motor/build/"),
        Path::new("/private/var/motor/other"),
    ] {
        symlink(link, &target).unwrap();
        assert!(!target_link_kept(&staged), "{link:?}");
        remove_target_link(&staged).unwrap();
        assert!(std::fs::symlink_metadata(&target).is_err());
    }
    assert_eq!(
        std::fs::read_to_string(sentinel.join("whole")).unwrap(),
        "unchanged"
    );
    target_in(&staged).unwrap();
    remove_target_link(&staged).unwrap();
    assert!(std::fs::symlink_metadata(&target).is_err());
    // A directory or file the job left there is its own output: kept.
    std::fs::create_dir(&target).unwrap();
    assert!(!target_link_kept(&staged));
    remove_target_link(&staged).unwrap();
    assert!(target.is_dir());
}
/// A chunked-return request in `/Users/test/repo` for these paths and cap.
fn request(paths: &[&str], cap: u64) -> motor_protocol::Run {
    motor_protocol::Run {
        return_paths: paths.iter().map(|path| path.to_string()).collect(),
        return_max_bytes: cap,
        return_chunked: true,
        gate_job: false,
        network: None,
        platform: Some(motor_protocol::Platform::Macos),
        workspace_kind: None,
        job_id: Uuid::now_v7(),
        workspace_key: "/Users/test/repo".into(),
        repository_root: "/Users/test/repo".into(),
        cwd: "/Users/test/repo".into(),
        command: "true".into(),
        env: Default::default(),
        weight_hint: None,
        timeout: None,
        queue_wait_limit_s: 300,
        snapshot_commit: "a".repeat(40),
        tree_hash: String::new(),
        integration_tip: "a".repeat(40),
        siblings: vec![],
        bundles: vec![],
        git_dependencies: vec![],
        base_commit: None,
    }
}
#[test]
fn only_return_paths_inside_target_reach_the_guest_relative_to_target() {
    let mut request = request(
        &[
            "/Users/test/repo/target/debug/app",
            "/Users/test/repo/Target/doc/index.html",
            "/Users/test/repo/src/main.rs",
            "/Users/test/repo/target",
            "/Users/test/repo/target/../src/lib.rs",
            "/Users/test/repo/target/./release/app",
            "/Users/test/repo/targets/x",
        ],
        1234,
    );
    assert_eq!(
        build_config(&request).unwrap(),
        motor_macvm::BuildConfig {
            returns: vec![
                "debug/app".into(),
                "doc/index.html".into(),
                "release/app".into()
            ],
            return_max_bytes: 1234,
        }
    );
    request.return_paths.clear();
    assert!(build_config(&request).unwrap().returns.is_empty());
}

/// The host admits returned files in request order across every path, while
/// the guest budgets only those under `target/`. With a cap of 100, a 50-byte
/// file outside `target/`, then target files of 60 and 45 bytes: the guest
/// copies the 60 and leaves a placeholder for the 45, while the host refuses
/// the 60 and has 50 left. The placeholder must still be refused, never
/// returned as 45 zero bytes.
#[test]
fn guest_placeholder_is_never_returned_as_content() {
    use motor_macagent::build_volume::{place_returns, stage_returns};
    use motor_protocol::{ReturnManifestOutcome, ReturnPathsFailureCause};
    let scratch = ScratchDir::new("macos-placeholder");
    let staged = staged(&scratch.join("state"), Uuid::now_v7());
    let volume = scratch.join("volume");
    std::fs::create_dir_all(volume.join("debug")).unwrap();
    std::fs::write(volume.join("debug/large"), vec![6; 60]).unwrap();
    std::fs::write(volume.join("debug/small"), vec![4; 45]).unwrap();
    std::fs::create_dir_all(staged.workspace.join("src")).unwrap();
    std::fs::write(staged.workspace.join("src/outside"), vec![5; 50]).unwrap();
    target_in(&staged).unwrap();
    let request = request(
        &[
            "/Users/test/repo/src/outside",
            "/Users/test/repo/target/debug/large",
            "/Users/test/repo/target/debug/small",
        ],
        100,
    );
    let copies = scratch.join("copies");
    std::fs::create_dir(&copies).unwrap();
    let placed = stage_returns(
        &std::fs::File::open(&volume).unwrap(),
        &build_config(&request).unwrap(),
        &copies,
    )
    .unwrap();
    // The agent places them in the directory it creates in the cargo-home
    // share, which the host reads for target/ paths.
    std::fs::create_dir_all(&staged.cargo_home).unwrap();
    let share = std::fs::File::open(&staged.cargo_home).unwrap();
    place_returns(
        &motor_macagent::build_volume::returns_directory(&share).unwrap(),
        &placed,
        &copies,
    )
    .unwrap();
    let job = scratch.join("job");
    std::fs::create_dir(&job).unwrap();
    let returns = staged.cargo_home.join(motor_macvm::TARGET_RETURNS);
    let crate::return_paths::Collection::Chunked(collection) =
        crate::return_paths::collect_staged_with_target(
            &request,
            &staged.workspace,
            Some(&returns),
            &job,
        )
    else {
        panic!("chunked request collected without chunks");
    };
    assert!(matches!(
        collection.files[0].outcome(),
        ReturnManifestOutcome::Returned { size: 50, .. }
    ));
    for file in &collection.files[1..] {
        assert!(
            matches!(
                file.outcome(),
                ReturnManifestOutcome::Failed {
                    cause: ReturnPathsFailureCause::OverCap,
                    ..
                }
            ),
            "{:?}",
            file.outcome()
        );
    }
    assert_eq!(collection.total_bytes, 50);
}

/// A cancel that arrives while the build disk is being renamed into place
/// waits for the rename, and the job is then recorded as published; one that
/// arrives before it publishes nothing (see the cancel test above).
#[test]
fn a_cancel_during_publication_waits_for_it_and_finds_the_job_published() {
    let scratch = ScratchDir::new("macos-publish-cancel");
    let root = scratch.join("state");
    let runtime = Arc::new(Runtime::default());
    let entry = job(&root, &runtime);
    let id = entry.owned.lock().unwrap().record.id;
    runtime.stop(&root, &entry).unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_during_commit = Arc::new(AtomicBool::new(false));
    let canceller = Arc::new(Mutex::new(None));
    let mut config = Config::new(&root, "macos");
    {
        let (runtime, cancelled, during, canceller) = (
            runtime.clone(),
            cancelled.clone(),
            cancelled_during_commit.clone(),
            canceller.clone(),
        );
        config.long_work = Some(Arc::new(move |phase| {
            if phase != "macos-target-publishing" {
                return;
            }
            let (runtime, flag) = (runtime.clone(), cancelled.clone());
            *canceller.lock().unwrap() = Some(std::thread::spawn(move || {
                runtime.cancel(id);
                flag.store(true, Ordering::Release);
            }));
            std::thread::sleep(Duration::from_millis(300));
            during.store(cancelled.load(Ordering::Acquire), Ordering::Release);
        }));
    }
    target_out(&config, &entry).unwrap();
    canceller.lock().unwrap().take().unwrap().join().unwrap();
    assert!(
        !cancelled_during_commit.load(Ordering::Acquire),
        "a cancel must not complete inside the publication commit"
    );
    assert!(cancelled.load(Ordering::Acquire));
    assert!(entry.published());
    assert!(runtime.cancelled(id));
    assert!(kept(&root).exists());
    finish(&runtime, &root, &entry);
}
