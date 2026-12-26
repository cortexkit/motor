use super::*;
use crate::caller_paths::{settle_with, Caller};
use crate::hosted_salt::tests::{motor as test_motor, storage as test_storage};
use motor_protocol::{Frame, ReturnFailureCause, ReturnPathsFailed, ReturnedFile};
use sha2::{Digest, Sha256};

/// Paths as the runner gets them, with the system's own separator.
fn native<const N: usize>(paths: [&str; N]) -> [String; N] {
    paths.map(|path| path.replace('/', std::path::MAIN_SEPARATOR_STR))
}

fn request() -> RunRequest {
    RunRequest::new("/w/key", "/w/main", "/w/key/sub", "true")
}

#[test]
fn over_cap_return_max_bytes_is_invalid_params_with_or_without_paths() {
    for paths in [Vec::new(), vec!["out".to_string()]] {
        let mut request = request()
            .with_return_paths(paths)
            .with_return_max_bytes(shared::RETURN_MAX_BYTES_CAP + 1);
        let Err(ReturnRequestError::InvalidParams(message)) = take_return_request(&mut request)
        else {
            panic!("over-cap request was not refused as invalid_params");
        };
        assert!(message.contains("return_max_bytes"), "{message}");
    }
}

#[test]
fn return_paths_join_cwd_and_the_fields_leave_the_request() {
    let mut request = request()
        .with_return_paths(vec!["out".into(), "nested/file.txt".into()])
        .with_return_max_bytes(shared::RETURN_MAX_BYTES_CAP);
    let ReturnRequest {
        options: returns,
        cwd,
        requested,
    } = take_return_request(&mut request).unwrap().unwrap();
    // Every request keeps them: files get their names only from there.
    assert_eq!(requested.unwrap(), ["out", "nested/file.txt"]);
    assert!(!returns.return_chunked);
    assert_eq!(
        returns.return_paths,
        native(["/w/key/sub/out", "/w/key/sub/nested/file.txt"])
    );
    assert_eq!(returns.return_max_bytes, shared::RETURN_MAX_BYTES_CAP);
    assert_eq!(cwd, "/w/key/sub");
    assert!(request.return_paths.is_empty());
    assert_eq!(request.return_max_bytes, None);
}

#[test]
fn absent_cap_defaults_and_empty_paths_request_nothing() {
    let mut with_paths = request().with_return_paths(vec!["out".into()]);
    let returns = take_return_request(&mut with_paths)
        .unwrap()
        .unwrap()
        .options;
    assert_eq!(returns.return_max_bytes, RETURN_MAX_BYTES);
    let mut without = request().with_return_max_bytes(10);
    assert_eq!(take_return_request(&mut without), Ok(None));
    assert_eq!(without.return_max_bytes, None);
}

#[test]
fn chunked_request_raises_the_cap_to_ten_mib_and_keeps_the_paths_as_sent() {
    let mut chunked = request()
        .with_return_paths(vec!["./out".into(), "nested/file.txt".into()])
        .with_return_chunked(true);
    let ReturnRequest {
        options,
        cwd,
        requested,
    } = take_return_request(&mut chunked).unwrap().unwrap();
    assert!(options.return_chunked);
    assert!(!chunked.return_chunked, "the flag leaves the request");
    assert_eq!(
        options.return_max_bytes,
        shared::RETURN_CHUNKED_MAX_BYTES_CAP
    );
    // The runner gets resolved paths; the caller's spelling is kept separately.
    assert_eq!(
        options.return_paths,
        native(["/w/key/sub/out", "/w/key/sub/nested/file.txt"])
    );
    assert_eq!(cwd, "/w/key/sub");
    assert_eq!(
        requested.as_deref(),
        Some(&["./out".to_string(), "nested/file.txt".to_string()][..])
    );
    let mut at_cap = request()
        .with_return_paths(vec!["out".into()])
        .with_return_chunked(true)
        .with_return_max_bytes(shared::RETURN_CHUNKED_MAX_BYTES_CAP);
    assert_eq!(
        take_return_request(&mut at_cap)
            .unwrap()
            .unwrap()
            .options
            .return_max_bytes,
        shared::RETURN_CHUNKED_MAX_BYTES_CAP
    );
    for paths in [Vec::new(), vec!["out".to_string()]] {
        let mut over = request()
            .with_return_paths(paths)
            .with_return_chunked(true)
            .with_return_max_bytes(shared::RETURN_LARGE_MAX_BYTES_CAP + 1);
        assert!(matches!(
            take_return_request(&mut over),
            Err(ReturnRequestError::InvalidParams(message)) if message.contains("return_max_bytes")
        ));
    }
    // Above 256 KiB is allowed only with the opt-in.
    let mut unchunked = request()
        .with_return_paths(vec!["out".into()])
        .with_return_max_bytes(shared::RETURN_MAX_BYTES_CAP + 1);
    assert!(matches!(
        take_return_request(&mut unchunked),
        Err(ReturnRequestError::InvalidParams(_))
    ));
}

#[test]
fn caller_manifest_echoes_requested_paths_by_position() {
    let manifest = shared::ReturnManifest::new(
        Uuid::nil(),
        7,
        vec![
            shared::ReturnManifestEntry::returned("/w/key/sub/./out", 1, "digest")
                .with_chunks(1)
                .with_executable(true),
            shared::ReturnManifestEntry::failed(
                "/w/key/sub/missing",
                shared::ReturnPathsFailureCause::Missing,
            )
            .with_chunks(0),
        ],
        1,
        10,
    );
    let requested = ["./out".to_string(), "missing".to_string()];
    let caller = caller_manifest(manifest.clone(), Some(&requested));
    assert_eq!(caller.files[0].path(), "./out");
    assert_eq!(caller.files[1].path(), "missing");
    assert_eq!(caller.files[0].sha256(), Some("digest"));
    assert_eq!(caller.files[0].chunks(), Some(1));
    assert_eq!(caller.files[0].executable(), Some(true));
    assert_eq!(caller.files[1].chunks(), Some(0));
    assert_eq!(
        (caller.seq, caller.total_bytes, caller.cap_bytes),
        (7, 1, 10)
    );
    // What goes beyond the request has no name there, and gets none from the runner.
    let shorter = caller_manifest(manifest.clone(), Some(&requested[..1]));
    assert_eq!(shorter.files.len(), 1);
    assert_eq!(shorter.files[0].path(), "./out");
    assert_eq!(caller_manifest(manifest.clone(), None), manifest);
}

#[test]
fn return_paths_may_climb_out_of_cwd_and_come_back_relative_to_it() {
    let mut climbing = request().with_return_paths(vec![
        "../.cortexkit/x/a.png".into(),
        "./out/../out/b".into(),
    ]);
    let returns = take_return_request(&mut climbing).unwrap().unwrap();
    assert_eq!(
        returns.options.return_paths,
        native(["/w/key/.cortexkit/x/a.png", "/w/key/sub/out/b"])
    );
    // Leaving the workspace is refused later by the submission check, which
    // knows the workspace root; climbing above `/` can never resolve.
    let mut above_root = request().with_return_paths(vec!["../../../../../etc/passwd".into()]);
    assert_eq!(
        take_return_request(&mut above_root),
        Err(ReturnRequestError::Rejected("return_paths_exceeded"))
    );

    let record = return_record(
        stored(
            Some(vec![ReturnedFile {
                path: "/w/key/.cortexkit/x/a.png".into(),
                sha256: "digest".into(),
                data: "eA==".into(),
                executable: None,
            }]),
            None,
        ),
        "/w/key/sub",
    )
    .unwrap();
    assert_eq!(
        record.returned_files().unwrap()[0].path(),
        "../.cortexkit/x/a.png"
    );
}

#[test]
fn absolute_return_paths_are_rejected_before_start() {
    let paths: &[&str] = if cfg!(windows) {
        &["/w/key/sub/out", r"C:\w\key\sub\out", "C:out"]
    } else {
        &["/w/key/sub/out"]
    };
    for path in paths {
        let mut request = request().with_return_paths(vec![(*path).into()]);
        assert_eq!(
            take_return_request(&mut request),
            Err(ReturnRequestError::Rejected("return_paths_exceeded")),
            "{path}"
        );
    }
}

fn stored(
    files: Option<Vec<ReturnedFile>>,
    failed: Option<ReturnPathsFailed>,
) -> motor_protocol::ReturnResult {
    motor_protocol::ReturnResult {
        job_id: Uuid::nil(),
        seq: 4,
        returned_files: files,
        return_paths_failed: failed,
    }
}

#[test]
fn returned_files_become_cwd_relative_decoded_bytes() {
    let record = return_record(
        stored(
            Some(vec![ReturnedFile {
                path: "/w/key/sub/nested/out".into(),
                sha256: "digest".into(),
                data: "eA==".into(),
                executable: None,
            }]),
            None,
        ),
        "/w/key/sub",
    )
    .unwrap();
    assert_eq!(record.seq(), 4);
    assert_eq!(record.return_paths_failed(), None);
    let files = record.returned_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path(), "nested/out");
    assert_eq!(files[0].sha256(), "digest");
    assert_eq!(files[0].data(), b"x");
    assert!(
        return_record(
            stored(
                Some(vec![ReturnedFile {
                    path: "/w/key/sub/out".into(),
                    sha256: "digest".into(),
                    data: "not base64!".into(),
                    executable: None,
                }]),
                None,
            ),
            "/w/key/sub",
        )
        .is_none(),
        "invalid stored data must not be forwarded"
    );
}

#[test]
fn plain_return_forwarding_preserves_true_false_and_absent_executable_flags() {
    let modes = [Some(true), Some(false), None];
    let files = modes
        .into_iter()
        .enumerate()
        .map(|(index, executable)| ReturnedFile {
            path: format!("/w/key/sub/{index}"),
            sha256: "digest".into(),
            data: "eA==".into(),
            executable,
        })
        .collect();
    let record = return_record(stored(Some(files), None), "/w/key/sub").unwrap();
    assert_eq!(
        record
            .returned_files()
            .unwrap()
            .iter()
            .map(shared::ReturnedFile::executable)
            .collect::<Vec<_>>(),
        modes
    );
}

#[test]
fn collection_failures_keep_their_cause_and_byte_counts() {
    for (cause, expected) in [
        (
            ReturnFailureCause::OverCap,
            shared::ReturnPathsFailureCause::OverCap,
        ),
        (
            ReturnFailureCause::Missing,
            shared::ReturnPathsFailureCause::Missing,
        ),
        (
            ReturnFailureCause::Escape,
            shared::ReturnPathsFailureCause::Escape,
        ),
        (
            ReturnFailureCause::NotRegular,
            shared::ReturnPathsFailureCause::NotRegular,
        ),
        (
            ReturnFailureCause::FrameLimit,
            shared::ReturnPathsFailureCause::FrameLimit,
        ),
        (
            ReturnFailureCause::ReadError,
            shared::ReturnPathsFailureCause::ReadError,
        ),
    ] {
        let record = return_record(
            stored(
                None,
                Some(ReturnPathsFailed {
                    measured_bytes: 9,
                    cap_bytes: 1,
                    cause,
                }),
            ),
            "/w/key/sub",
        )
        .unwrap();
        assert_eq!(record.returned_files(), None);
        let failed = record.return_paths_failed().unwrap();
        assert_eq!(
            (failed.measured_bytes(), failed.cap_bytes(), failed.cause()),
            (9, 1, &expected)
        );
    }
    assert!(return_record(stored(None, None), "/w").is_none());
}

fn route(run_sent: bool, billing: crate::BillingStatus, billed: Option<u64>) -> HostedJobState {
    HostedJobState {
        placement: Some(motor_lease::Placement {
            host: "boat:bx_1".into(),
            vm: Some("bx_1".into()),
        }),
        run_delivery: if run_sent {
            crate::hosted::RunDelivery::Sent
        } else {
            crate::hosted::RunDelivery::Unsent
        },
        billing,
        billed_vcpu_ms: billed,
        ..HostedJobState::default()
    }
}

#[test]
fn hosted_usage_needs_a_sent_run_and_reports_only_settled_billing() {
    use crate::BillingStatus::*;
    assert_eq!(hosted_usage(None, false), None);
    assert_eq!(
        hosted_usage(Some(&route(false, Available, Some(5))), false),
        None
    );
    assert_eq!(
        hosted_usage(
            Some(&HostedJobState {
                placement: None,
                ..route(true, Pending, None)
            }),
            false
        ),
        None
    );
    assert_eq!(
        hosted_usage(Some(&route(true, Pending, None)), false),
        Some(HostedUsage::new("boat:bx_1"))
    );
    assert_eq!(
        hosted_usage(Some(&route(true, Unavailable, None)), false),
        Some(HostedUsage::new("boat:bx_1"))
    );
    assert_eq!(
        hosted_usage(Some(&route(true, Available, Some(1234))), false),
        Some(HostedUsage::new("boat:bx_1").with_billed_vcpu_ms(1234))
    );
}

#[test]
fn memory_result_fields_survive_caller_forwarding_and_hosted_usage() {
    let scratch = crate::hosted::tests::harness::Scratch::new();
    let storage = test_storage(&scratch.0.join("state")).unwrap();
    let id = Uuid::now_v7();
    storage
        .create(id, 30, None, Some("test".into()), false)
        .unwrap();
    storage
        .hosted_route(id, route(true, crate::BillingStatus::Available, Some(6000)))
        .unwrap();
    let terminal = TerminalRecord::new(
        id,
        motor_protocol::Outcome::Signal { signal: 9 },
        3000,
        0,
        0,
    )
    .with_ran(motor_protocol::Ran::Remote)
    .with_memory_stated_mib(8192)
    .with_memory_peak_working_mib(8100)
    .with_memory_over_s(0)
    .with_oom_kill(motor_protocol::OomKill::new("job_limit"));
    let records = agent_records(&storage, id, 0, StreamRecord::Terminal(terminal.clone()));
    let expected = terminal.with_hosted(HostedUsage::new("boat:bx_1").with_billed_vcpu_ms(6000));
    assert_eq!(records, vec![StreamRecord::Terminal(expected)]);
}

/// Hosted jobs, against the fake broker and hosted runner of the hosted tests.
mod hosted {
    use super::*;
    use crate::hosted::{
        tests::harness::{Behavior, Harness, NoSsh, Scratch},
        Client,
    };
    use motor_protocol::{AttachRequest, Outcome, StreamRecord};
    use std::sync::{atomic::AtomicUsize, Arc};

    /// A hosted job whose Run frame was sent, left for `attach` to follow.
    /// `return_cwd` marks it as an agent job that asked for returned files.
    async fn seed_sent(h: &Harness, scratch: &Scratch, id: Uuid, return_cwd: Option<&str>) {
        let storage = Arc::new(test_storage(&scratch.0.join("state")).unwrap());
        storage
            .create(id, 30, None, Some("test".into()), false)
            .unwrap();
        storage.hosted_route(id, h.route.clone()).unwrap();
        let (_, lease) = Client::new(h.route.clone())
            .run(id, &Harness::request(&scratch.0), &storage)
            .await
            .unwrap();
        storage
            .hosted_update(id, |s| {
                s.lease(&lease);
                s.mark_run_sent();
            })
            .unwrap();
        if let Some(cwd) = return_cwd {
            storage.return_cwd(id, cwd.into()).unwrap();
        }
    }

    /// Open the module state `seed_sent` wrote. A task spawned while seeding
    /// can hold the storage lease a moment longer, so wait for it.
    async fn motor(h: &Harness, scratch: &Scratch) -> crate::Motor {
        crate::tests::reopen_motor(|| {
            test_motor(
                h.config(),
                &scratch.0.join("state"),
                Arc::new(NoSsh(AtomicUsize::new(0))),
            )
        })
        .await
    }

    fn terminal(records: &[StreamRecord]) -> &TerminalRecord {
        match records.last() {
            Some(StreamRecord::Terminal(terminal)) => terminal,
            other => panic!("expected a terminal record last, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hosted_terminal_carries_placement_and_settled_billing() {
        let h = Harness::new(Behavior::Normal).await;
        let scratch = Scratch::new();
        let id = Uuid::now_v7();
        seed_sent(&h, &scratch, id, None).await;
        let motor = motor(&h, &scratch).await;
        let records = agent_stream(motor.attach(AttachRequest::new(id, 0)).unwrap(), 0).await;
        assert_eq!(records.len(), 1, "{records:?}");
        let terminal = terminal(&records);
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
        assert_eq!(
            terminal.hosted(),
            Some(&HostedUsage::new("test-host").with_billed_vcpu_ms(6001))
        );
        let status = status_with_hosted(
            motor.job_status(id).await.unwrap(),
            motor.hosted_state(id).as_ref(),
            false,
        );
        assert_eq!(
            status.terminal.unwrap().hosted(),
            Some(&HostedUsage::new("test-host").with_billed_vcpu_ms(6001))
        );
    }

    #[tokio::test]
    async fn pending_billing_sends_placement_without_waiting_for_it() {
        let h = Harness::new(Behavior::DropTerminal).await;
        let scratch = Scratch::new();
        let id = Uuid::now_v7();
        seed_sent(&h, &scratch, id, None).await;
        let motor = motor(&h, &scratch).await;
        let records = agent_stream(motor.attach(AttachRequest::new(id, 0)).unwrap(), 0).await;
        assert_eq!(
            motor.hosted_state(id).unwrap().billing,
            crate::BillingStatus::Pending
        );
        assert_eq!(
            terminal(&records).hosted(),
            Some(&HostedUsage::new("test-host"))
        );
    }

    #[tokio::test]
    async fn hosted_return_result_reaches_only_a_caller_that_asked_for_files() {
        for asked in [true, false] {
            let h = Harness::new(Behavior::ReturnCapFailure).await;
            let scratch = Scratch::new();
            let id = Uuid::now_v7();
            let cwd = scratch.0.to_str().unwrap().to_owned();
            seed_sent(&h, &scratch, id, asked.then_some(cwd.as_str())).await;
            let motor = motor(&h, &scratch).await;
            let records = agent_stream(motor.attach(AttachRequest::new(id, 0)).unwrap(), 0).await;
            assert_eq!(terminal(&records).outcome, Outcome::Exit { code: 23 });
            assert!(
                terminal(&records).hosted().is_some(),
                "a hosted terminal reports its placement"
            );
            let results: Vec<_> = records
                .iter()
                .filter_map(|record| match record {
                    StreamRecord::ReturnResult(result) => Some(result),
                    _ => None,
                })
                .collect();
            if asked {
                assert_eq!(records.len(), 2, "{records:?}");
                assert!(matches!(records[0], StreamRecord::ReturnResult(_)));
                let failed = results[0].return_paths_failed().unwrap();
                assert_eq!(failed.cause(), &shared::ReturnPathsFailureCause::OverCap);
                assert_eq!((failed.measured_bytes(), failed.cap_bytes()), (2, 1));
                assert_eq!(results[0].job_id(), id);
            } else {
                assert!(results.is_empty(), "{records:?}");
                // The server sent one all the same, and it isn't even kept.
                assert!(motor.return_result(id).is_none());
            }
        }
    }
}

/// What an agent caller on Windows sends and receives, kept as samples for the
/// programs that call ck-motor there. Set `MOTOR_RECORD_WINDOWS_CALLER=1` to
/// write the files again after a deliberate change.
#[test]
fn recorded_samples_of_a_windows_caller_are_current() {
    let id = Uuid::parse_str("0192a64a-1234-7000-8000-000000000001").unwrap();
    let submitted = RunRequest::new(
        r"\\?\C:\Users\Ana\shop",
        r"\\?\C:\Users\Ana\shop",
        r"C:\Users\Ana\shop",
        "cargo build --release",
    )
    .with_timeout(600)
    .with_return_paths(vec!["dist/shop.txt".into()])
    .with_return_chunked(true);
    let mut request = submitted.clone();
    settle_with(&mut request, &mut [], |path| Some(path.to_owned()));
    assert_eq!(request.workspace_key, request.cwd);

    // The runner knows only the stand-in.
    let runner = Caller::Windows.wire_path(&request.cwd).unwrap();
    let mut terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 4200, 1300, 2048)
        .with_ran(motor_protocol::Ran::Remote)
        .with_tree_hash("3".repeat(40))
        .with_last_seq(3);
    terminal.workspace_changes = Some(vec!["Cargo.lock".into(), "dist/shop.txt".into()]);
    let file = b"ready\n";
    let frames = [
        Frame::Accepted(motor_protocol::Accepted::new(id, 0).with_env_not_forwarded(Vec::new())),
        Frame::Started {
            job_id: id,
            seq: 0,
            queue_wait_ms: 1300,
            started_at_ms: 1_780_000_000_000,
            path_mapping: None,
        },
        Frame::Output(motor_protocol::Output::new(
            1,
            motor_protocol::OutputStream::Stderr,
            BytePayload(
                format!("warning: unused variable: `total`\n --> {runner}/src/main.rs:3:9\n")
                    .into_bytes(),
            ),
        )),
        Frame::ReturnChunk(shared::ReturnChunk::new(
            id,
            2,
            0,
            0,
            BytePayload(file.to_vec()),
        )),
        Frame::ReturnManifest(shared::ReturnManifest::new(
            id,
            3,
            vec![shared::ReturnManifestEntry::returned(
                format!("{runner}/dist/shop.txt"),
                file.len() as u64,
                format!("{:x}", Sha256::digest(file)),
            )
            .with_chunks(1)
            .with_executable(false)],
            file.len() as u64,
            shared::RETURN_CHUNKED_MAX_BYTES_CAP,
        )),
        Frame::Terminal(terminal),
    ];
    let scratch = cortexkit_test_support::ScratchDir::new("windows-caller");
    let storage = test_storage(&scratch).unwrap();
    storage.create(id, 1800, None, None, false).unwrap();
    storage
        .return_requested(id, submitted.return_paths.clone())
        .unwrap();
    let records: Vec<_> = frames
        .into_iter()
        .flat_map(|mut frame| {
            Caller::Windows.incoming(&mut frame).unwrap();
            let record = match frame {
                Frame::Accepted(record) => StreamRecord::Accepted(record),
                Frame::Started {
                    seq,
                    queue_wait_ms,
                    started_at_ms,
                    ..
                } => StreamRecord::Started(motor_protocol::Started::new(
                    seq,
                    queue_wait_ms,
                    started_at_ms,
                )),
                Frame::Output(record) => StreamRecord::Output(record),
                Frame::ReturnChunk(record) => StreamRecord::ReturnChunk(record),
                Frame::ReturnManifest(record) => StreamRecord::ReturnManifest(record),
                Frame::Terminal(record) => StreamRecord::Terminal(record),
                other => panic!("no record for {other:?}"),
            };
            agent_records(&storage, id, 0, record)
        })
        .collect();
    let StreamRecord::Output(output) = &records[2] else {
        panic!("{records:?}")
    };
    assert_eq!(
        output.bytes.0,
        b"warning: unused variable: `total`\n --> C:/Users/Ana/shop/src/main.rs:3:9\n"
    );
    assert!(!serde_json::to_string(&records).unwrap().contains("win-c"));
    check_sample("run", &submitted, &records);

    let folder = r"\\nas\builds\shop";
    let submitted = RunRequest::new(folder, folder, folder, "cargo build").with_timeout(600);
    let error = crate::hosted::Error::Path;
    let refused = TerminalRecord::new(
        id,
        Outcome::RefusedBeforeStart {
            reason: error.reason(),
        },
        0,
        0,
        0,
    )
    .with_ran(motor_protocol::Ran::None)
    .with_refusal_detail(crate::hosted::validation_detail(
        &submitted,
        error,
        Caller::Windows,
    ));
    check_sample(
        "refused-network-folder",
        &submitted,
        &[StreamRecord::Terminal(refused)],
    );
}

/// Compare `test-vectors/windows-caller/<name>` in the three forms that the
/// other corpus has: readable, RFC 8785, and the latter's SHA-256.
fn check_sample(name: &str, request: &RunRequest, records: &[StreamRecord]) {
    let sample = serde_json::json!({"request": request, "records": records});
    let jcs = serde_json_canonicalizer::to_vec(&sample).unwrap();
    // Read back, so that the members are in the same order in every build.
    let sorted: serde_json::Value = serde_json::from_slice(&jcs).unwrap();
    let mut pretty = serde_json::to_vec_pretty(&sorted).unwrap();
    pretty.push(b'\n');
    let digest = format!("{:x}", Sha256::digest(&jcs)).into_bytes();
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/windows-caller");
    for (form, bytes) in [("json", pretty), ("jcs", jcs), ("sha256", digest)] {
        let path = folder.join(format!("{name}.{form}"));
        if std::env::var_os("MOTOR_RECORD_WINDOWS_CALLER").is_some() {
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(&path, &bytes).unwrap();
        }
        assert!(
            std::fs::read(&path).unwrap() == bytes,
            "{} is not current",
            path.display()
        );
    }
}
