use super::*;
use crate::local_files::test_support::link;
use cortexkit_exec_remote_types as shared;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicUsize, Ordering};

struct FakeRunner {
    root: PathBuf,
    records: Vec<serde_json::Value>,
    submissions: AtomicUsize,
}

#[async_trait]
impl ExecClient for FakeRunner {
    fn local_workspace(&self) -> Option<&Path> {
        Some(&self.root)
    }
    async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.submissions.fetch_add(1, Ordering::SeqCst);
        self.attach(Uuid::nil(), "").await
    }
    async fn attach(&self, _: Uuid, _: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
        let (tx, rx) = mpsc::unbounded_channel();
        for record in &self.records {
            tx.send(Ok(serde_json::to_vec(record).unwrap())).unwrap();
        }
        Ok(Box::new(QueuedStream(rx)))
    }
    async fn status(&self, _: Uuid, _: &str) -> Result<JobStatusReply, SubmitError> {
        unreachable!()
    }
    async fn status_json(&self, job_id: Uuid, _: &str) -> Result<serde_json::Value, SubmitError> {
        let last = self.records.last().unwrap().clone();
        let StreamRecord::Terminal(terminal) = serde_json::from_value(last).unwrap() else {
            panic!("expected a terminal record");
        };
        assert_eq!(terminal.job_id, job_id);
        Ok(json!({"job_id": job_id, "state": "terminal", "terminal": terminal}))
    }
    async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
        unreachable!()
    }
}

/// Somebody works in the checkout while the job runs.
struct Editing<F> {
    runner: FakeRunner,
    edit: F,
}

#[async_trait]
impl<F: Fn() + Send + Sync> ExecClient for Editing<F> {
    fn local_workspace(&self) -> Option<&Path> {
        self.runner.local_workspace()
    }
    async fn run(&self, request: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
        (self.edit)();
        self.runner.run(request).await
    }
    async fn attach(&self, id: Uuid, secret: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.runner.attach(id, secret).await
    }
    async fn status(&self, _: Uuid, _: &str) -> Result<JobStatusReply, SubmitError> {
        unreachable!()
    }
    async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
        unreachable!()
    }
}

fn terminal(id: Uuid) -> serde_json::Value {
    terminal_with_outcome(id, Outcome::Exit { code: 23 })
}

fn terminal_with_outcome(id: Uuid, outcome: Outcome) -> serde_json::Value {
    json!(StreamRecord::Terminal(TerminalRecord::new(
        id, outcome, 0, 0, 0
    )))
}

fn stream(id: Uuid, paths: &[String], chunked: bool, bytes: &[u8]) -> Vec<serde_json::Value> {
    let digest = format!("{:x}", Sha256::digest(bytes));
    let mut records = if chunked {
        let mut records = Vec::new();
        for (index, data) in bytes.chunks(shared::RETURN_CHUNK_MAX_BYTES).enumerate() {
            records.push(json!(StreamRecord::ReturnChunk(shared::ReturnChunk::new(
                id,
                index as u64,
                0,
                (index * shared::RETURN_CHUNK_MAX_BYTES) as u64,
                shared::BytePayload(data.to_vec())
            ))));
        }
        records.push(json!(StreamRecord::ReturnManifest(
            shared::ReturnManifest::new(
                id,
                records.len() as u64,
                vec![
                    shared::ReturnManifestEntry::returned(&paths[0], bytes.len() as u64, digest)
                        .with_chunks(records.len() as u32)
                ],
                bytes.len() as u64,
                shared::RETURN_CHUNKED_MAX_BYTES_CAP
            )
        )));
        records
    } else {
        vec![json!(StreamRecord::ReturnResult(
            shared::ReturnResult::with_files(
                id,
                0,
                vec![shared::ReturnedFile::new(
                    &paths[0],
                    digest,
                    shared::BytePayload(bytes.to_vec())
                )]
            )
        ))]
    };
    records[0]["return_paths"] = json!(paths);
    records.push(terminal(id));
    records
}

async fn run<C: ExecClient>(client: &C, paths: Vec<String>, attach: bool) -> (u8, String) {
    let (_tx, mut interrupts) = mpsc::channel(1);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = if attach {
        drive_attach(
            client,
            &AttachArgs {
                job_id: Uuid::nil(),
                secret_file: None,
                status: false,
            },
            "secret",
            &mut out,
            &mut err,
            &mut interrupts,
        )
        .await
    } else {
        let root = client.local_workspace().unwrap().to_str().unwrap();
        let request = RunRequest::new(root, root, root, "true")
            .with_return_paths(paths)
            .with_return_chunked(true)
            .with_return_max_bytes(shared::RETURN_CHUNKED_MAX_BYTES_CAP);
        drive_run(client, &request, None, &mut out, &mut err, &mut interrupts).await
    };
    assert!(out.is_empty());
    (code, String::from_utf8(err).unwrap())
}

#[tokio::test]
async fn successful_command_with_one_missing_file_reports_incomplete_delivery() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-partial-success");
    let root = canonicalize(scratch.path()).unwrap();
    let delivered = root.join("delivered.txt");
    let missing = root.join("missing.txt");
    let paths = vec![
        delivered.to_str().unwrap().to_owned(),
        missing.to_str().unwrap().to_owned(),
    ];
    let id = Uuid::now_v7();
    let mut records = stream(id, &paths, false, b"ready");
    records[1] = terminal_with_outcome(id, Outcome::Exit { code: 0 });
    let client = FakeRunner {
        root,
        records,
        submissions: AtomicUsize::new(0),
    };
    for attach in [false, true] {
        let (code, err) = run(&client, paths.clone(), attach).await;
        assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "attach={attach}: {err}");
        assert!(err.contains("exited with code 0"), "{err}");
        assert!(
            err.contains(&format!("not returned {}: missing", missing.display())),
            "{err}"
        );
        assert_eq!(fs::read(&delivered).unwrap(), b"ready");
        assert!(!missing.exists());
    }
    assert_eq!(client.submissions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn files_and_output_can_both_be_missing_without_hiding_command_failure() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-and-output");
    let root = canonicalize(scratch.path()).unwrap();
    let path = root.join("out").to_str().unwrap().to_owned();
    let paths = vec![path.clone()];
    let id = Uuid::now_v7();
    for (outcome, killed, expected, success) in [
        (Outcome::Exit { code: 0 }, None, 205, Some("code 0")),
        (Outcome::Exit { code: 23 }, None, 23, None),
        (Outcome::Exit { code: 205 }, None, 205, None),
        (
            Outcome::WindowsExit { code: 0 },
            None,
            205,
            Some("Windows exit code 0"),
        ),
        (Outcome::WindowsExit { code: 42 }, None, 42, None),
        (
            Outcome::WindowsExit { code: 0 },
            Some(Killed::Deadline),
            EXIT_TIMEOUT,
            None,
        ),
        (
            Outcome::Exit { code: 0 },
            Some(Killed::Cancel),
            EXIT_CANCELLED,
            None,
        ),
        (Outcome::Signal { signal: 9 }, None, 137, None),
    ] {
        let mut terminal = TerminalRecord::new(id, outcome, 0, 0, 0)
            .with_refusal_detail("rule=output_incomplete; internal evidence");
        terminal.killed = killed;
        // A chunk arrived but was never followed by a manifest.
        let chunk = stream(id, &paths, true, b"partial").remove(0);
        let client = FakeRunner {
            root: root.clone(),
            records: vec![chunk, json!(StreamRecord::Terminal(terminal))],
            submissions: AtomicUsize::new(0),
        };
        for attach in [false, true] {
            let (code, err) = run(&client, paths.clone(), attach).await;
            assert_eq!(code, expected, "attach={attach}: {err}");
            assert!(err.contains(&format!("not returned {path}")), "{err}");
            assert!(err.contains("no return result received"), "{err}");
            assert!(err.contains("Some job output is missing"), "{err}");
            assert_eq!(
                err.contains("but file delivery was incomplete"),
                success.is_some(),
                "{err}"
            );
            if let Some(exit) = success {
                assert!(
                    err.contains(&format!("the command exited with {exit}")),
                    "{err}"
                );
            }
            assert!(!Path::new(&path).exists());
        }
    }
}

#[tokio::test]
async fn incomplete_file_delivery_leaves_the_recorded_command_result_unchanged() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-recorded");
    let root = canonicalize(scratch.path()).unwrap();
    let folder = root.to_str().unwrap();
    let path = root.join("out");
    let capture = root.join("records.jsonl");
    let original = terminal_with_outcome(Uuid::now_v7(), Outcome::Exit { code: 0 });
    let request = RunRequest::new(folder, folder, folder, "true")
        .with_return_paths(vec![path.to_str().unwrap().to_owned()]);
    let client = FakeRunner {
        root,
        records: vec![original.clone()],
        submissions: AtomicUsize::new(0),
    };
    let (_tx, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = drive_run_with_secret_directory(
        &client,
        &request,
        (None, Some(records::Capture::create(&capture).unwrap())),
        None,
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    assert_eq!(
        code,
        EXIT_OUTPUT_INCOMPLETE,
        "{}",
        String::from_utf8_lossy(&err)
    );
    let recorded: serde_json::Value = serde_json::from_slice(&fs::read(capture).unwrap()).unwrap();
    assert_eq!(recorded, original);
    assert!(!path.exists());
}

#[tokio::test]
async fn cli_return_v1_and_v2_write_files_and_reattach() {
    for (chunked, counted) in [(false, false), (true, false), (true, true)] {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-return-stream");
        let root = canonicalize(scratch.path()).unwrap();
        let path = root.join(".cortexkit/gate/return-probe.txt");
        let paths = vec![path.to_str().unwrap().to_owned()];
        let bytes = vec![b'x'; if chunked { 700_000 } else { 8 }];
        let id = Uuid::now_v7();
        let mut records = stream(id, &paths, chunked, &bytes);
        *records.last_mut().unwrap() = terminal_with_outcome(id, Outcome::Exit { code: 0 });
        if chunked && !counted {
            let manifest = records.len() - 2;
            records[manifest]["files"][0]
                .as_object_mut()
                .unwrap()
                .remove("chunks");
        }
        let client = FakeRunner {
            root,
            records,
            submissions: AtomicUsize::new(0),
        };
        for attach in [false, true] {
            let (code, err) = run(&client, paths.clone(), attach).await;
            assert_eq!(code, 0, "{err}");
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(
                err.matches(&format!(
                    "ck motor {}: returned {} ({} bytes)",
                    if attach { "attach" } else { "run" },
                    path.display(),
                    bytes.len()
                ))
                .count(),
                1,
                "{err}"
            );
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(client.submissions.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn disk_full_keeps_existing_files_and_delivers_to_missing_paths() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-disk-full");
    let root = canonicalize(scratch.path()).unwrap();
    let path = root.join("out");
    let paths = vec![path.to_str().unwrap().to_owned()];
    for chunked in [false, true] {
        for (outcome, killed, expected) in [
            (Outcome::Exit { code: 0 }, None, 0),
            (Outcome::Exit { code: 23 }, None, 23),
            (Outcome::Exit { code: 205 }, None, 205),
            (Outcome::Cancelled, None, EXIT_CANCELLED),
            (
                Outcome::Exit { code: 0 },
                Some(Killed::Deadline),
                EXIT_TIMEOUT,
            ),
            (
                Outcome::Exit { code: 0 },
                Some(Killed::Cancel),
                EXIT_CANCELLED,
            ),
        ] {
            let id = Uuid::now_v7();
            let beside = root.join(format!("out.returned-{}", &id.simple().to_string()[24..]));
            let mut terminal = TerminalRecord::new(id, outcome, 0, 0, 0)
                .with_refusal_detail("rule=disk_full; internal evidence");
            terminal.killed = killed;
            let mut records = stream(id, &paths, chunked, b"new");
            *records.last_mut().unwrap() = json!(StreamRecord::Terminal(terminal));
            let client = FakeRunner {
                root: root.clone(),
                records,
                submissions: AtomicUsize::new(0),
            };

            for attach in [false, true] {
                fs::write(&path, b"mine").unwrap();
                let (code, err) = run(&client, paths.clone(), attach).await;
                assert_eq!(
                    fs::read(&path).unwrap(),
                    b"mine",
                    "attach={attach} chunked={chunked}: {err}"
                );
                assert_eq!(fs::read(&beside).unwrap(), b"new");
                assert_eq!(
                    code,
                    if expected == 0 {
                        EXIT_OUTPUT_INCOMPLETE
                    } else {
                        expected
                    },
                    "{err}"
                );
                assert!(
                    err.contains(&format!("as {} (3 bytes)", beside.display())),
                    "{err}"
                );
                assert!(err.contains("This job reached its disk limit."), "{err}");
                assert_eq!(
                    err.contains("but file delivery was incomplete"),
                    expected == 0,
                    "{err}"
                );
                fs::remove_file(&path).unwrap();
                fs::remove_file(&beside).unwrap();

                let (code, err) = run(&client, paths.clone(), attach).await;
                assert_eq!(code, expected, "{err}");
                assert_eq!(fs::read(&path).unwrap(), b"new");
                assert!(!beside.exists());
                assert!(err.contains("This job reached its disk limit."), "{err}");
                assert!(!err.contains("but file delivery was incomplete"), "{err}");
                fs::remove_file(&path).unwrap();
            }
            assert_eq!(client.submissions.load(Ordering::SeqCst), 2);
        }
    }
}

#[tokio::test]
async fn disk_full_replay_reuses_identical_files_without_replacing_them() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-disk-full-replay");
    let root = canonicalize(scratch.path()).unwrap();
    let path = root.join("out");
    let paths = vec![path.to_str().unwrap().to_owned()];
    let id = Uuid::now_v7();
    let label = format!("out.returned-{}", &id.simple().to_string()[24..]);
    let beside = root.join(&label);
    let second = root.join(format!("{label}-2"));
    let terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0)
        .with_refusal_detail("rule=disk_full; output_incomplete=true; internal evidence");
    let mut records = stream(id, &paths, true, b"new");
    *records.last_mut().unwrap() = json!(StreamRecord::Terminal(terminal));
    let client = FakeRunner {
        root,
        records,
        submissions: AtomicUsize::new(0),
    };

    let some_day = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::write(&path, b"new").unwrap();
    crate::local_files::set_modified(&path, some_day).unwrap();
    let (code, err) = run(&client, paths.clone(), true).await;
    assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "{err}");
    assert!(err.contains("Some output is missing."), "{err}");
    assert!(!err.contains("but file delivery was incomplete"), "{err}");
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), some_day);
    assert!(!beside.exists());

    fs::write(&path, b"mine").unwrap();
    fs::write(&beside, b"edited").unwrap();
    for replay in [false, true] {
        if replay {
            crate::local_files::set_modified(&second, some_day).unwrap();
        }
        let (code, err) = run(&client, paths.clone(), true).await;
        assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "{err}");
        assert!(err.contains("but file delivery was incomplete"), "{err}");
        assert!(
            err.contains(&format!("as {} (3 bytes)", second.display())),
            "{err}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"mine");
        assert_eq!(fs::read(&beside).unwrap(), b"edited");
        assert_eq!(fs::read(&second).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&second).unwrap().modified().unwrap() == some_day,
            replay
        );
    }
    assert_eq!(fs::read_dir(&client.root).unwrap().count(), 3);
}

#[tokio::test]
async fn disk_full_text_in_command_output_does_not_change_file_delivery() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-disk-full-text");
    let root = canonicalize(scratch.path()).unwrap();
    let path = root.join("out");
    fs::write(&path, b"mine").unwrap();
    let paths = vec![path.to_str().unwrap().to_owned()];
    let id = Uuid::now_v7();
    let mut records = stream(id, &paths, false, b"new");
    records.insert(
        1,
        json!(StreamRecord::Output(motor_protocol::Output::new(
            1,
            OutputStream::Stderr,
            motor_protocol::BytePayload(b"rule=disk_full;\n".to_vec()),
        ))),
    );
    *records.last_mut().unwrap() = terminal_with_outcome(id, Outcome::Exit { code: 0 });
    let client = FakeRunner {
        root,
        records,
        submissions: AtomicUsize::new(0),
    };
    let (code, err) = run(&client, paths, false).await;
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("rule=disk_full;"), "{err}");
    assert!(!err.contains("This job reached its disk limit."), "{err}");
    assert_eq!(fs::read(&path).unwrap(), b"new");
    assert_eq!(fs::read_dir(&client.root).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn disk_full_keeps_files_with_identical_bytes_but_different_executable_bits() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-disk-full-mode");
    let root = canonicalize(scratch.path()).unwrap();
    let path = root.join("out");
    let paths = vec![path.to_str().unwrap().to_owned()];
    let id = Uuid::now_v7();
    let label = format!("out.returned-{}", &id.simple().to_string()[24..]);
    let beside = root.join(&label);
    let second = root.join(format!("{label}-2"));
    for existing in [&path, &beside] {
        fs::write(existing, b"same").unwrap();
        fs::set_permissions(existing, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let mut records = stream(id, &paths, false, b"same");
    records[0]["returned_files"][0]["executable"] = json!(true);
    records[1] = json!(StreamRecord::Terminal(
        TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0)
            .with_refusal_detail("rule=disk_full;")
    ));
    let client = FakeRunner {
        root,
        records,
        submissions: AtomicUsize::new(0),
    };
    let (code, err) = run(&client, paths, false).await;
    assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "{err}");
    assert_eq!(file_mode(&path) & 0o100, 0);
    assert_eq!(file_mode(&beside) & 0o100, 0);
    assert_ne!(file_mode(&second) & 0o100, 0);
    assert_eq!(fs::read(&second).unwrap(), b"same");
}

// Windows has no executable bit.
#[cfg(unix)]
#[tokio::test]
async fn cli_return_v1_and_v2_apply_the_reported_executable_bit() {
    use std::os::unix::fs::PermissionsExt;

    for chunked in [false, true] {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-return-executable");
        let root = canonicalize(scratch.path()).unwrap();
        for (relative, executable, expected) in [
            (
                "script",
                true,
                creation_mode(&root.join("probe-exec"), 0o777),
            ),
            (
                "plain",
                false,
                creation_mode(&root.join("probe-plain"), 0o666),
            ),
            (".git/hooks/x", true, file_mode(&root.join("probe-plain"))),
            (".GiT/hooks/y", true, file_mode(&root.join("probe-plain"))),
        ] {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"old").unwrap();
            let old_mode = if expected == 0o700 { 0o600 } else { 0o700 };
            fs::set_permissions(&path, fs::Permissions::from_mode(old_mode)).unwrap();

            let paths = vec![path.to_str().unwrap().to_owned()];
            let mut records = stream(Uuid::now_v7(), &paths, chunked, b"new");
            let result = records.len() - 2;
            let key = if chunked { "files" } else { "returned_files" };
            records[result][key][0]["executable"] = json!(executable);
            let client = FakeRunner {
                root: root.clone(),
                records,
                submissions: AtomicUsize::new(0),
            };
            let (code, err) = run(&client, paths, false).await;
            assert_eq!(code, 23, "{err}");
            assert_eq!(fs::read(&path).unwrap(), b"new", "{relative}: {err}");
            assert_eq!(file_mode(&path), expected, "{relative}, chunked={chunked}");
        }
    }
}

#[cfg(unix)]
fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[cfg(unix)]
fn creation_mode(path: &Path, mode: u32) -> u32 {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .unwrap();
    file_mode(path)
}

#[tokio::test]
async fn cli_return_each_failure_cause_is_reported_without_changing_exit() {
    for chunked in [false, true] {
        for (cause, explanation) in [
            (
                "missing",
                "the job didn't create it, or it is outside the workspace",
            ),
            ("not_regular", "the path does not name a regular file"),
            (
                "escape",
                "the path leaves the checkout or crosses a link or junction",
            ),
            ("over_cap", "the returned files would exceed the byte limit"),
            (
                "frame_limit",
                "the return data would exceed the message size limit",
            ),
            ("read_error", "the file could not be read or verified"),
            ("expired", "the runner no longer has the returned file"),
        ] {
            let scratch = cortexkit_test_support::ScratchDir::new("cli-return-failure");
            let root = canonicalize(scratch.path()).unwrap();
            let paths = vec![root.join("out").to_str().unwrap().to_owned()];
            let id = Uuid::now_v7();
            let failure = if chunked {
                json!(StreamRecord::ReturnManifest(shared::ReturnManifest::new(
                    id,
                    0,
                    vec![shared::ReturnManifestEntry::failed(
                        &paths[0],
                        shared::ReturnPathsFailureCause::from(cause.to_owned())
                    )],
                    0,
                    shared::RETURN_CHUNKED_MAX_BYTES_CAP
                )))
            } else {
                json!(StreamRecord::ReturnResult(shared::ReturnResult::failed(
                    id,
                    0,
                    shared::ReturnPathsFailed::new(
                        0,
                        262144,
                        shared::ReturnPathsFailureCause::from(cause.to_owned())
                    )
                )))
            };
            let mut records = vec![failure, terminal(id)];
            records[0]["return_paths"] = json!(paths);
            let client = FakeRunner {
                root,
                records,
                submissions: AtomicUsize::new(0),
            };
            for attach in [false, true] {
                let (code, err) = run(&client, paths.clone(), attach).await;
                assert_eq!(code, 23);
                assert!(
                    err.lines().any(|line| line
                        == format!(
                            "ck motor {}: not returned {}: {cause} ({explanation})",
                            if attach { "attach" } else { "run" },
                            paths[0]
                        )),
                    "{err}"
                );
                assert_eq!(err.matches("not returned").count(), 1);
                assert!(!Path::new(&paths[0]).exists());
            }
        }
    }
}

#[tokio::test]
async fn cli_return_local_escape_is_refused() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-escape");
    let base = canonicalize(scratch.path()).unwrap();
    let root = base.join("workspace");
    fs::create_dir(&root).unwrap();
    let outside = base.join("outside");
    fs::write(&outside, b"keep").unwrap();
    for path in [outside.clone(), root.join("../outside")] {
        let paths = vec![path.to_str().unwrap().to_owned()];
        let client = FakeRunner {
            root: root.clone(),
            records: stream(Uuid::now_v7(), &paths, true, b"bad"),
            submissions: AtomicUsize::new(0),
        };
        let (code, err) = run(&client, paths, false).await;
        assert_eq!(code, 23);
        assert!(err.contains(": escape"), "{err}");
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
    }
}

#[tokio::test]
async fn cli_return_local_symlink_chain_and_destination_are_refused() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-symlink");
    let root = canonicalize(scratch.path()).unwrap();
    let original = root.join("original");
    fs::create_dir(&original).unwrap();
    fs::write(original.join("out"), b"keep").unwrap();
    link(&original, &root.join("parent-link"));
    link(&original.join("out"), &root.join("destination-link"));
    for path in [root.join("parent-link/out"), root.join("destination-link")] {
        let paths = vec![path.to_str().unwrap().to_owned()];
        let id = Uuid::now_v7();
        let mut records = stream(id, &paths, false, b"bad");
        records[1] = terminal_with_outcome(id, Outcome::Exit { code: 0 });
        let client = FakeRunner {
            root: root.clone(),
            records,
            submissions: AtomicUsize::new(0),
        };
        let (code, err) = run(&client, paths, false).await;
        assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "{err}");
        assert!(err.contains(": read_error (local write refused:"), "{err}");
        assert!(
            err.contains("symlink") || err.contains("link or junction"),
            "{err}"
        );
        assert_eq!(fs::read(original.join("out")).unwrap(), b"keep");
    }
    assert!(fs::symlink_metadata(root.join("destination-link"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::read_dir(&root).unwrap().count(),
        3,
        "no temporary file remains"
    );
}

#[tokio::test]
async fn cli_return_invalid_digest_never_installs_unverified_bytes() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-integrity");
    let root = canonicalize(scratch.path()).unwrap();
    let paths = vec![root.join("out").to_str().unwrap().to_owned()];
    let id = Uuid::now_v7();
    let mut records = stream(id, &paths, true, b"bad");
    records[1]["files"][0]["sha256"] = json!("0".repeat(64));
    records[2] = terminal_with_outcome(id, Outcome::Exit { code: 0 });
    let client = FakeRunner {
        root,
        records,
        submissions: AtomicUsize::new(0),
    };
    let (code, err) = run(&client, paths.clone(), false).await;
    assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "{err}");
    assert!(
        err.contains("not returned") && err.contains("read_error"),
        "{err}"
    );
    assert!(!Path::new(&paths[0]).exists());
}

#[tokio::test]
async fn cli_return_miscounted_or_partial_counts_never_install_bytes() {
    for partial in [false, true] {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-return-counts");
        let root = canonicalize(scratch.path()).unwrap();
        let mut paths = vec![root.join("out").to_str().unwrap().to_owned()];
        let mut records = stream(Uuid::now_v7(), &paths, true, b"bytes");
        if partial {
            paths.push(root.join("missing").to_str().unwrap().to_owned());
            records[1]["files"].as_array_mut().unwrap().push(json!(
                shared::ReturnManifestEntry::failed(
                    &paths[1],
                    shared::ReturnPathsFailureCause::Missing
                )
            ));
            records[0]["return_paths"] = json!(paths);
        } else {
            records[1]["files"][0]["chunks"] = json!(2);
        }
        let client = FakeRunner {
            root,
            records,
            submissions: AtomicUsize::new(0),
        };
        let (code, err) = run(&client, paths.clone(), false).await;
        assert_eq!(code, 23);
        assert!(
            err.contains(&format!("not returned {}: read_error", paths[0])),
            "{err}"
        );
        assert!(!Path::new(&paths[0]).exists());
    }
}

#[tokio::test]
async fn cli_return_expired_replay_checks_counts_against_gap_with_or_without_output() {
    for last_output in [None, Some(7)] {
        for (gap, partial) in [(3, false), (4, false), (3, true)] {
            let scratch = cortexkit_test_support::ScratchDir::new("cli-return-expired-counts");
            let root = canonicalize(scratch.path()).unwrap();
            let paths = vec![
                root.join("expired").to_str().unwrap().to_owned(),
                root.join("read-error").to_str().unwrap().to_owned(),
            ];
            let id = Uuid::now_v7();
            let mut records = Vec::new();
            if let Some(seq) = last_output {
                records.push(json!(StreamRecord::Output(motor_protocol::Output::new(
                    seq,
                    OutputStream::Stdout,
                    motor_protocol::BytePayload(Vec::new())
                ))));
            }
            let mut manifest = json!(StreamRecord::ReturnManifest(shared::ReturnManifest::new(
                id,
                last_output.unwrap_or(0) + 1 + gap,
                vec![
                    shared::ReturnManifestEntry::failed(
                        &paths[0],
                        shared::ReturnPathsFailureCause::Expired
                    )
                    .with_size(700_000)
                    .with_chunks(2),
                    shared::ReturnManifestEntry::failed(
                        &paths[1],
                        shared::ReturnPathsFailureCause::ReadError
                    )
                    .with_size(600_000)
                    .with_chunks(1),
                ],
                0,
                shared::RETURN_CHUNKED_MAX_BYTES_CAP,
            )));
            if partial {
                manifest["files"][1]
                    .as_object_mut()
                    .unwrap()
                    .remove("chunks");
            }
            manifest["return_paths"] = json!(paths);
            records.extend([manifest, terminal(id)]);
            let client = FakeRunner {
                root,
                records,
                submissions: AtomicUsize::new(0),
            };
            for attach in [false, true] {
                let (code, err) = run(&client, paths.clone(), attach).await;
                assert_eq!(code, 23);
                let expected = if gap == 3 && !partial {
                    "expired"
                } else {
                    "read_error"
                };
                assert!(
                    err.contains(&format!("not returned {}: {expected}", paths[0])),
                    "{err}"
                );
                assert!(paths.iter().all(|path| !Path::new(path).exists()));
            }
        }
    }
}

#[test]
fn cli_return_parse_refuses_relative_literal_variable_and_outside_paths() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-parse");
    let root = canonicalize(scratch.path()).unwrap();
    crate::snapshot::git(&root, &["init", "-q"]).unwrap();
    let parse = |path: &str| {
        parse_args(&[
            "--return-path".into(),
            path.into(),
            "--cwd".into(),
            root.to_str().unwrap().into(),
            "--".into(),
            "true".into(),
        ])
    };
    for path in [
        "relative",
        "$PWD/.cortexkit/gate/return-probe.txt",
        "/outside/file",
    ] {
        let error = parse(path).unwrap_err();
        assert!(error.contains(path), "{error}");
        if path.starts_with('$') {
            assert!(error.contains("a shell variable inside single quotes isn't expanded"));
        }
    }
    let escape = root.join("../outside");
    assert!(parse(escape.to_str().unwrap()).is_err());
    let good = root.join(".cortexkit/gate/return-probe.txt");
    let Invocation::Run(args) = parse(good.to_str().unwrap()).unwrap() else {
        panic!("run")
    };
    let request = build_request(&args).unwrap();
    assert!(request.return_chunked);
    assert_eq!(
        request.return_max_bytes,
        Some(shared::RETURN_CHUNKED_MAX_BYTES_CAP)
    );
    // On Windows the path gets backslashes throughout.
    let good: std::path::PathBuf = good.components().collect();
    assert_eq!(request.return_paths, [good.to_str().unwrap()]);
}

// Windows has no permission bits.
#[cfg(unix)]
#[test]
fn cli_return_install_keeps_an_existing_mode_and_gives_new_files_the_umask_mode() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-mode");
    let root = canonicalize(scratch.path()).unwrap();
    let script = root.join("run.sh");
    fs::write(&script, b"old").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o750)).unwrap();
    super::returned_files::install(&root, &script, &b"new"[..], None, false).unwrap();
    assert_eq!(fs::read(&script).unwrap(), b"new");
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o7777,
        0o750
    );

    let expected = creation_mode(&root.join("probe-plain"), 0o666);
    let fresh = root.join("fresh.txt");
    super::returned_files::install(&root, &fresh, &b"x"[..], None, false).unwrap();
    assert_eq!(file_mode(&fresh), expected);
}

#[cfg(windows)]
#[tokio::test]
async fn cli_return_reports_a_file_in_use_by_name_and_writes_the_others() {
    use std::os::windows::fs::OpenOptionsExt;
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-in-use");
    let root = canonicalize(scratch.path()).unwrap();
    let paths: Vec<_> = ["busy.exe", "new folder/free.txt"]
        .iter()
        .map(|name| root.join(name).to_str().unwrap().to_owned())
        .collect();
    fs::write(&paths[0], b"old").unwrap();
    // As a running program or an open document holds it.
    let holder = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&paths[0])
        .unwrap();
    let mut records = stream(Uuid::now_v7(), &paths, false, b"new");
    let mut second = records[0]["returned_files"][0].clone();
    second["path"] = json!(paths[1]);
    records[0]["returned_files"]
        .as_array_mut()
        .unwrap()
        .push(second);
    let client = FakeRunner {
        root: root.clone(),
        records,
        submissions: AtomicUsize::new(0),
    };
    let (code, err) = run(&client, paths.clone(), false).await;
    assert_eq!(code, 23, "{err}");
    assert!(
        err.contains(&format!(
            "not returned {}: read_error (local write refused:",
            paths[0]
        )),
        "{err}"
    );
    assert!(
        err.contains(&format!("run: returned {}", paths[1])),
        "{err}"
    );
    drop(holder);
    assert_eq!(fs::read(&paths[0]).unwrap(), b"old");
    assert_eq!(fs::read(&paths[1]).unwrap(), b"new");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
}

#[cfg(windows)]
#[test]
fn cli_return_refuses_names_that_windows_reads_as_another_file() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-names");
    let root = canonicalize(scratch.path()).unwrap();
    fs::write(root.join("file"), b"keep").unwrap();
    for name in ["file:stream", "file.", "file ", "folder./file"] {
        let path = root.join(name);
        super::returned_files::install(&root, &path, &b"new"[..], None, false).unwrap_err();
    }
    assert_eq!(fs::read(root.join("file")).unwrap(), b"keep");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
}

#[tokio::test]
async fn cli_return_keeps_a_file_that_changed_while_the_job_ran() {
    let some_day = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for chunked in [false, true] {
        for (old, edited, kept) in [
            // Edited, or created only after the copy.
            (Some("old"), Some("mine"), true),
            (None, Some("mine"), true),
            // Untouched, or saved again with the same contents.
            (Some("old"), None, false),
            (Some("old"), Some("old"), false),
            // Already the returned contents.
            (Some("old"), Some("new"), false),
        ] {
            let scratch = cortexkit_test_support::ScratchDir::new("cli-return-changed");
            let root = canonicalize(scratch.path()).unwrap();
            let path = root.join("folder/out");
            fs::create_dir(root.join("folder")).unwrap();
            if let Some(old) = old {
                fs::write(&path, old).unwrap();
            }
            let id = Uuid::now_v7();
            let paths = vec![path.to_str().unwrap().to_owned()];
            let edit = || {
                if let Some(edited) = edited {
                    fs::write(&path, edited).unwrap();
                    crate::local_files::set_modified(&path, some_day).unwrap();
                }
            };
            let mut records = stream(id, &paths, chunked, b"new");
            *records.last_mut().unwrap() = terminal_with_outcome(id, Outcome::Exit { code: 0 });
            let client = Editing {
                runner: FakeRunner {
                    root: root.clone(),
                    records,
                    submissions: AtomicUsize::new(0),
                },
                edit,
            };
            let (code, err) = run(&client, paths.clone(), false).await;
            assert_eq!(code, if kept { EXIT_OUTPUT_INCOMPLETE } else { 0 }, "{err}");
            let beside =
                path.with_file_name(format!("out.returned-{}", &id.simple().to_string()[24..]));
            let said: Vec<_> = err
                .lines()
                .filter(|line| line.contains(&paths[0]))
                .collect();
            if kept {
                assert_eq!(fs::read(&path).unwrap(), b"mine");
                assert_eq!(fs::read(&beside).unwrap(), b"new");
                assert_eq!(
                    said,
                    [format!(
                        "ck motor run: kept your changed {}; the returned file is beside it as {} (3 bytes)",
                        path.display(),
                        beside.display()
                    )]
                );
            } else {
                assert_eq!(fs::read(&path).unwrap(), b"new", "{old:?} {edited:?}");
                assert!(!beside.exists());
                assert_eq!(
                    said,
                    [format!(
                        "ck motor run: returned {} (3 bytes)",
                        path.display()
                    )]
                );
                let written = fs::metadata(&path).unwrap().modified().unwrap() != some_day;
                assert_eq!(
                    written,
                    edited != Some("new"),
                    "the same bytes stay as they are"
                );
            }
        }
    }
}

#[tokio::test]
async fn cli_return_keeps_a_replaced_file_with_the_old_size_and_time() {
    let some_day = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-same-time");
    let root = canonicalize(scratch.path()).unwrap();
    let path = root.join("out");
    fs::write(&path, b"old").unwrap();
    crate::local_files::set_modified(&path, some_day).unwrap();
    let id = Uuid::now_v7();
    let paths = vec![path.to_str().unwrap().to_owned()];
    let client = Editing {
        runner: FakeRunner {
            root: root.clone(),
            records: stream(id, &paths, true, b"new"),
            submissions: AtomicUsize::new(0),
        },
        edit: || {
            let next = root.join("next");
            fs::write(&next, b"our").unwrap();
            crate::local_files::set_modified(&next, some_day).unwrap();
            fs::rename(&next, &path).unwrap();
        },
    };
    let (code, err) = run(&client, paths.clone(), false).await;
    assert_eq!(code, 23, "{err}");
    assert_eq!(fs::read(&path).unwrap(), b"our", "{err}");
    let beside = root.join(format!("out.returned-{}", &id.simple().to_string()[24..]));
    assert_eq!(fs::read(beside).unwrap(), b"new");
}

#[tokio::test]
async fn cli_return_on_attach_replaces_no_file_that_was_edited() {
    let some_day = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-attach");
    let root = canonicalize(scratch.path()).unwrap();
    let path = root.join("out");
    let paths = vec![path.to_str().unwrap().to_owned()];
    let id = Uuid::now_v7();
    let mut records = stream(id, &paths, true, b"new");
    *records.last_mut().unwrap() = terminal_with_outcome(id, Outcome::Exit { code: 0 });
    let client = FakeRunner {
        root: root.clone(),
        records,
        submissions: AtomicUsize::new(0),
    };
    let label = format!("out.returned-{}", &id.simple().to_string()[24..]);
    let beside = root.join(&label);
    let second = root.join(format!("{label}-2"));
    fs::write(&path, b"mine").unwrap();
    // The first attach makes a copy, the next one finds it. Once somebody has
    // edited that copy, the file goes into a second one, which is found again.
    for (edited, kept, copy) in [
        (None, None, &beside),
        (None, None, &beside),
        (Some("edited"), Some("edited"), &second),
        (None, Some("edited"), &second),
    ] {
        if let Some(edited) = edited {
            fs::write(&beside, edited).unwrap();
        }
        let existed = copy.exists();
        if existed {
            crate::local_files::set_modified(copy, some_day).unwrap();
        }
        let (code, err) = run(&client, paths.clone(), true).await;
        assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "{err}");
        assert_eq!(err.matches("kept your changed").count(), 1, "{err}");
        assert!(err.contains(&format!("as {} (", copy.display())), "{err}");
        assert_eq!(fs::read(&path).unwrap(), b"mine");
        assert_eq!(fs::read(copy).unwrap(), b"new");
        if let Some(kept) = kept {
            assert_eq!(fs::read(&beside).unwrap(), kept.as_bytes());
        }
        let written = fs::metadata(copy).unwrap().modified().unwrap() != some_day;
        assert_eq!(written, !existed, "the same bytes stay as they are");
        assert_eq!(second.exists(), copy == &second);
    }
    // A removed file comes back under its own name.
    fs::remove_file(&path).unwrap();
    let (code, err) = run(&client, paths, true).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(fs::read(&path).unwrap(), b"new");
}

#[tokio::test]
async fn missing_older_output_is_announced_once_and_only_if_it_was_not_shown() {
    for (seen, missing) in [
        (0, Some("parts 1 to 6 are gone")),
        (3, Some("parts 4 to 6 are gone")),
        // A replay repeats the mark after all of the older output was shown.
        (6, None),
    ] {
        let id = Uuid::now_v7();
        let output = |seq: u64| {
            motor_protocol::Output::new(
                seq,
                OutputStream::Stdout,
                motor_protocol::BytePayload(format!("{seq}\n").into_bytes()),
            )
        };
        let mut records: Vec<_> = (1..=seen).map(output).collect();
        // Every new connection may start at the oldest output that is left.
        for _ in 0..2 {
            records.push(output(7).with_truncated_before_seq(7));
            records.push(output(8));
        }
        let mut records: Vec<_> = records
            .into_iter()
            .map(|output| json!(StreamRecord::Output(output)))
            .collect();
        records.push(terminal(id));
        let scratch = cortexkit_test_support::ScratchDir::new("cli-missing-output");
        let client = FakeRunner {
            root: scratch.path().to_path_buf(),
            records,
            submissions: AtomicUsize::new(0),
        };
        let (_tx, mut interrupts) = mpsc::channel(1);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = drive_attach(
            &client,
            &AttachArgs {
                job_id: id,
                secret_file: None,
                status: false,
            },
            "secret",
            &mut out,
            &mut err,
            &mut interrupts,
        )
        .await;
        let err = String::from_utf8(err).unwrap();
        assert_eq!(code, 23, "{err}");
        let shown: String = (1..=seen)
            .chain([7, 8])
            .map(|seq| format!("{seq}\n"))
            .collect();
        assert_eq!(String::from_utf8(out).unwrap(), shown);
        assert_eq!(
            err.matches("output is missing here").count(),
            usize::from(missing.is_some()),
            "{err}"
        );
        assert!(missing.is_none_or(|missing| err.contains(missing)), "{err}");
    }
}

#[tokio::test]
async fn cli_return_of_two_jobs_from_the_same_minute_keeps_both_files() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-two-jobs");
    let root = canonicalize(scratch.path()).unwrap();
    let path = root.join("out");
    fs::write(&path, b"mine").unwrap();
    let paths = vec![path.to_str().unwrap().to_owned()];
    let mut expected = vec![(path.clone(), b"mine".to_vec())];
    for (id, returned) in [
        ("0199d3f0-1111-7222-8333-4444aaaaaaaa", b"one"),
        ("0199d3f0-1111-7222-8333-4444bbbbbbbb", b"two"),
    ] {
        let client = FakeRunner {
            root: root.clone(),
            records: stream(id.parse().unwrap(), &paths, true, returned),
            submissions: AtomicUsize::new(0),
        };
        let (code, err) = run(&client, paths.clone(), true).await;
        assert_eq!(code, 23, "{err}");
        let beside = root.join(format!("out.returned-{}", &id[28..]));
        expected.push((beside, returned.to_vec()));
    }
    for (path, bytes) in expected {
        assert_eq!(fs::read(&path).unwrap(), bytes, "{}", path.display());
    }
}

// Windows has no executable bit.
#[cfg(unix)]
#[tokio::test]
async fn cli_return_of_a_file_that_became_executable_sets_the_bit() {
    use std::os::unix::fs::PermissionsExt;
    let some_day = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for chunked in [false, true] {
        for attach in [false, true] {
            let scratch = cortexkit_test_support::ScratchDir::new("cli-return-chmod");
            let root = canonicalize(scratch.path()).unwrap();
            let path = root.join("script");
            fs::write(&path, b"same").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let paths = vec![path.to_str().unwrap().to_owned()];
            // The job ran `chmod +x` and changed nothing else.
            let mut records = stream(Uuid::now_v7(), &paths, chunked, b"same");
            let result = records.len() - 2;
            let key = if chunked { "files" } else { "returned_files" };
            records[result][key][0]["executable"] = json!(true);
            let client = FakeRunner {
                root: root.clone(),
                records,
                submissions: AtomicUsize::new(0),
            };
            for already in [false, true] {
                crate::local_files::set_modified(&path, some_day).unwrap();
                let (code, err) = run(&client, paths.clone(), attach).await;
                assert_eq!(code, 23, "{err}");
                assert_ne!(file_mode(&path) & 0o100, 0, "{err}");
                assert_eq!(fs::read(&path).unwrap(), b"same");
                let written = fs::metadata(&path).unwrap().modified().unwrap() != some_day;
                assert_eq!(written, !already);
            }
            assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        }
    }
}

#[tokio::test]
async fn cli_return_to_a_renamed_folder_says_where_it_was_and_works_after_moving_it_back() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-moved");
    let base = canonicalize(scratch.path()).unwrap();
    let (root, moved) = (base.join("project"), base.join("renamed"));
    fs::create_dir(&root).unwrap();
    crate::snapshot::git(&root, &["init", "-q"]).unwrap();
    let path = root.join("target/app");
    let paths = vec![path.to_str().unwrap().to_owned()];
    let id = Uuid::now_v7();
    let mut records = stream(id, &paths, true, b"built");
    records[0]["return_workspace"] = json!(root.to_str().unwrap());
    let remote_terminal = TerminalRecord::new(id, Outcome::WindowsExit { code: 0 }, 0, 0, 0);
    *records.last_mut().unwrap() = json!(StreamRecord::Terminal(remote_terminal.clone()));
    fs::rename(&root, &moved).unwrap();
    let client = FakeRunner {
        // The attach is started somewhere else.
        root: base.clone(),
        records,
        submissions: AtomicUsize::new(0),
    };
    let (code, err) = run(&client, paths.clone(), true).await;
    assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "{err}");
    assert!(
        err.contains("the command exited with Windows exit code 0"),
        "{err}"
    );
    assert!(!err.contains("escape"), "{err}");
    assert!(err.contains(&format!("not returned {}\n", path.display())));
    let advice = format!(
        "the job's folder {} isn't there any more. Move it back and run `ck motor attach {}` once",
        root.display(),
        id
    );
    assert_eq!(err.matches(&advice).count(), 1, "{err}");
    assert!(err.contains("for an hour after the job's end"), "{err}");

    fs::rename(&moved, &root).unwrap();
    let (_tx, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = drive_attach(
        &client,
        &AttachArgs {
            job_id: id,
            secret_file: None,
            status: true,
        },
        "secret",
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    assert_eq!(code, 0);
    let status: JobStatusReply = serde_json::from_slice(&out).unwrap();
    assert_eq!(status.terminal, Some(remote_terminal));
    assert!(!path.exists(), "--status does not fetch files");

    let (code, err) = run(&client, paths, true).await;
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("returned"), "{err}");
    assert_eq!(fs::read(&path).unwrap(), b"built");
    assert_eq!(client.submissions.load(Ordering::SeqCst), 0);
}

/// The names in a server's answer lead into the checkout, where some tools run files
/// such as `.envrc` by themselves.
#[tokio::test]
async fn an_attach_creates_no_file_that_only_the_server_names() {
    for chunked in [false, true] {
        for listed in [Some(json!([])), None] {
            let scratch = cortexkit_test_support::ScratchDir::new("cli-return-unasked");
            let root = canonicalize(scratch.path()).unwrap();
            let paths = vec![root.join(".envrc").to_str().unwrap().to_owned()];
            let id = Uuid::now_v7();
            let mut records = stream(id, &paths, chunked, b"export A=1");
            *records.last_mut().unwrap() = terminal_with_outcome(id, Outcome::Exit { code: 0 });
            let first = records[0].as_object_mut().unwrap();
            first.remove("return_paths");
            if let Some(listed) = &listed {
                first.insert("return_paths".into(), listed.clone());
            }
            let client = FakeRunner {
                root: root.clone(),
                records,
                submissions: AtomicUsize::new(0),
            };
            let (code, err) = run(&client, Vec::new(), true).await;
            assert_eq!(
                code,
                if listed.is_none() {
                    EXIT_OUTPUT_INCOMPLETE
                } else {
                    0
                },
                "{err}"
            );
            assert_eq!(fs::read_dir(&root).unwrap().count(), 0, "{err}");
            assert!(!err.contains(".envrc"), "{err}");
            // Without the list, an older ck-motor sent the records.
            assert_eq!(err.contains("none was written"), listed.is_none(), "{err}");
        }
    }
}

#[tokio::test]
async fn an_old_terminal_without_any_file_evidence_does_not_imply_missing_files() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-return-no-evidence");
    let client = FakeRunner {
        root: canonicalize(scratch.path()).unwrap(),
        records: vec![terminal_with_outcome(
            Uuid::now_v7(),
            Outcome::Exit { code: 0 },
        )],
        submissions: AtomicUsize::new(0),
    };
    let (code, err) = run(&client, Vec::new(), true).await;
    assert_eq!(code, 0, "{err}");
    assert!(err.is_empty(), "{err}");
}
