use super::*;
use std::sync::Mutex as StdMutex;

type Records = mpsc::UnboundedReceiver<Result<Vec<u8>, StreamFailure>>;

/// A ck-motor that gives the streams it was made with. Without one it refuses the
/// call as if it were restarting.
#[derive(Default)]
struct Motor {
    root: PathBuf,
    run: StdMutex<Option<Records>>,
    attach: StdMutex<Option<Records>>,
    /// The first record that each attach asked for.
    asked: StdMutex<Vec<u64>>,
    cancelled: StdMutex<Vec<(Uuid, Option<String>)>>,
}

fn away() -> SubmitError {
    SubmitError::CapabilityUnavailable("ck-motor is restarting".into())
}

#[async_trait]
impl ExecClient for Motor {
    fn local_workspace(&self) -> Option<&Path> {
        Some(&self.root)
    }
    async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
        let records = self.run.lock().unwrap().take().ok_or_else(away)?;
        Ok(Box::new(QueuedStream(records)))
    }
    async fn attach(&self, id: Uuid, secret: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.attach_from(id, secret, 0).await
    }
    async fn attach_from(
        &self,
        _: Uuid,
        _: &str,
        from_seq: u64,
    ) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.asked.lock().unwrap().push(from_seq);
        let records = self.attach.lock().unwrap().take().ok_or_else(away)?;
        Ok(Box::new(QueuedStream(records)))
    }
    async fn status(&self, _: Uuid, _: &str) -> Result<JobStatusReply, SubmitError> {
        Err(away())
    }
    async fn cancel(&self, id: Uuid, secret: Option<&str>) -> Result<(), String> {
        let mut cancelled = self.cancelled.lock().unwrap();
        cancelled.push((id, secret.map(str::to_owned)));
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_ends_an_attach_that_waits_for_ck_motor() {
    for status in [false, true] {
        let client = Motor::default();
        let args = AttachArgs {
            job_id: Uuid::now_v7(),
            secret_file: None,
            status,
        };
        let (interrupt, mut interrupts) = mpsc::channel(1);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            interrupt.send(()).await.unwrap();
            // The signal handler stays in place.
            std::future::pending::<()>().await;
        });
        let started = Instant::now();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = drive_attach(
            &client,
            &args,
            "secret",
            &mut out,
            &mut err,
            &mut interrupts,
        )
        .await;
        let err = String::from_utf8(err).unwrap();
        assert_eq!(code, EXIT_UNKNOWN, "{err}");
        assert!(started.elapsed() < Duration::from_secs(6), "{err}");
        assert!(err.contains("no cancel was sent"), "{err}");
        assert!(err.contains(&format!("ck motor attach {}", args.job_id)));
        assert!(client.cancelled.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn an_interrupt_before_the_job_id_cancels_a_job_that_still_waits() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-early-interrupt");
    let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
    let id = Uuid::now_v7();
    let (records, run) = mpsc::unbounded_channel();
    let client = Motor {
        run: StdMutex::new(Some(run)),
        ..Motor::default()
    };
    let (interrupt, mut interrupts) = mpsc::channel(1);
    interrupt.send(()).await.unwrap();
    let request = RunRequest::new("/nowhere", "/nowhere", "/nowhere", "true");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let drive = drive_run_with_secret_directory(
        &client,
        &request,
        (None, None),
        Some(directory),
        &mut out,
        &mut err,
        &mut interrupts,
    );
    let job = async {
        // The interrupt is taken while nothing is known about the job yet.
        while interrupt.capacity() == 0 {
            tokio::task::yield_now().await;
        }
        let waiting =
            motor_protocol::Progress::new(motor_protocol::ProgressPhase::PlacementWait, 0, None);
        let mut first = json!(StreamRecord::Progress(waiting.unwrap()));
        first["direct_job"] = json!({"job_id": id, "secret": "private"});
        records
            .send(Ok(serde_json::to_vec(&first).unwrap()))
            .unwrap();
        // It isn't accepted before a server is free, and the cancel comes first.
        while client.cancelled.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        let ended = TerminalRecord::new(id, Outcome::Cancelled, 0, 0, 0);
        let ended = serde_json::to_vec(&StreamRecord::Terminal(ended)).unwrap();
        records.send(Ok(ended)).unwrap();
    };
    let ((), code) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(job, drive) })
            .await
            .expect("the cancel waited for a server");
    assert_eq!(code, EXIT_CANCELLED);
    assert_eq!(
        *client.cancelled.lock().unwrap(),
        [(id, Some("private".to_owned()))]
    );
}

#[tokio::test]
async fn a_reconnected_run_asks_only_for_what_it_has_not_printed() {
    for exit in [0, 23] {
        reconnect_during_delivery(exit).await;
    }
}

async fn reconnect_during_delivery(exit: u8) {
    use cortexkit_exec_remote_types as shared;
    use motor_protocol::{BytePayload, Output, OutputStream};
    use sha2::{Digest, Sha256};
    let scratch = cortexkit_test_support::ScratchDir::new("cli-resume");
    let root = canonicalize(scratch.path()).unwrap();
    let directory = prepare_default_secret_directory_under(&root).unwrap();
    let returned = root.join("returned");
    let path = returned.to_str().unwrap().to_owned();
    let id = Uuid::now_v7();
    let bytes = vec![b'x'; shared::RETURN_CHUNK_MAX_BYTES + 3];
    let output = |seq, text: &str| {
        let bytes = BytePayload(text.as_bytes().to_vec());
        json!(StreamRecord::Output(Output::new(
            seq,
            OutputStream::Stdout,
            bytes
        )))
    };
    let chunks: Vec<_> = bytes
        .chunks(shared::RETURN_CHUNK_MAX_BYTES)
        .enumerate()
        .map(|(index, data)| {
            json!(StreamRecord::ReturnChunk(shared::ReturnChunk::new(
                id,
                3 + index as u64,
                0,
                (index * shared::RETURN_CHUNK_MAX_BYTES) as u64,
                shared::BytePayload(data.to_vec()),
            )))
        })
        .collect();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let manifest = json!(StreamRecord::ReturnManifest(shared::ReturnManifest::new(
        id,
        5,
        vec![
            shared::ReturnManifestEntry::returned(&path, bytes.len() as u64, digest).with_chunks(2)
        ],
        bytes.len() as u64,
        shared::RETURN_CHUNKED_MAX_BYTES_CAP,
    )));
    let terminal = json!(StreamRecord::Terminal(TerminalRecord::new(
        id,
        Outcome::Exit { code: exit.into() },
        0,
        0,
        0
    )));
    let stream = |records: Vec<serde_json::Value>, lost: bool| {
        let (tx, rx) = mpsc::unbounded_channel();
        for record in records {
            tx.send(Ok(serde_json::to_vec(&record).unwrap())).unwrap();
        }
        if lost {
            let _ = tx.send(Err(StreamFailure {
                code: Some("route_closed".into()),
                message: "ck-motor restarted".into(),
            }));
        }
        StdMutex::new(Some(rx))
    };
    let mut first = output(1, "one\n");
    first["direct_job"] = json!({"job_id": id, "secret": "private"});
    let client = Motor {
        root: root.clone(),
        run: stream(vec![first, output(2, "two\n"), chunks[0].clone()], true),
        // The connection broke in the middle of the file, which comes again whole.
        attach: stream(
            vec![chunks[0].clone(), chunks[1].clone(), manifest, terminal],
            false,
        ),
        ..Motor::default()
    };
    let folder = root.to_str().unwrap();
    let request = RunRequest::new(folder, folder, folder, "true")
        .with_return_paths(vec![path])
        .with_return_chunked(true)
        .with_return_max_bytes(shared::RETURN_CHUNKED_MAX_BYTES_CAP);
    let (_interrupt, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = drive_run_with_secret_directory(
        &client,
        &request,
        (None, None),
        Some(directory),
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    let err = String::from_utf8(err).unwrap();
    assert_eq!(code, exit, "{err}");
    assert_eq!(*client.asked.lock().unwrap(), [3]);
    assert_eq!(String::from_utf8(out).unwrap(), "one\ntwo\n");
    assert!(!err.contains("output is missing"), "{err}");
    assert_eq!(fs::read(returned).unwrap(), bytes);
}

#[tokio::test]
async fn output_out_of_reach_is_said_once_and_without_doubt_about_the_job() {
    use motor_protocol::{Progress, ProgressPhase};
    let sentence = "the job ended with exit code 3, but its output can't be fetched now: the \
                    server can't be reached. The output may still be there; attach again later";
    let id = Uuid::now_v7();
    let progress = |phase, detail: Option<&str>| {
        let record = Progress::new(phase, 0, detail.map(Into::into)).unwrap();
        json!(StreamRecord::Progress(record.with_job_id(id)))
    };
    let stream = |record: &serde_json::Value, code: &str, message: &str| {
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Ok(serde_json::to_vec(record).unwrap())).unwrap();
        tx.send(Err(StreamFailure {
            code: Some(code.into()),
            message: message.into(),
        }))
        .unwrap();
        StdMutex::new(Some(rx))
    };
    let mut first = progress(ProgressPhase::PlacementWait, None);
    first["direct_job"] = json!({"job_id": id, "secret": "private"});
    for (name, notice) in [
        ("attach", crate::motor::REFUSED_NOTICE),
        ("attach", crate::motor::RESULT_NOT_FETCHED),
        ("run", crate::motor::OUT_OF_REACH_NOTICE),
    ] {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-output-out-of-reach");
        let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
        let client = Motor {
            // The run loses ck-motor once and attaches again by itself.
            run: stream(&first, "route_closed", "ck-motor restarted"),
            attach: stream(
                &progress(ProgressPhase::Connect, Some(notice)),
                crate::module::OUTPUT_UNAVAILABLE,
                sentence,
            ),
            ..Motor::default()
        };
        let (_interrupt, mut interrupts) = mpsc::channel(1);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = if name == "attach" {
            let args = AttachArgs {
                job_id: id,
                secret_file: None,
                status: false,
            };
            drive_attach(
                &client,
                &args,
                "secret",
                &mut out,
                &mut err,
                &mut interrupts,
            )
            .await
        } else {
            let request = RunRequest::new("/nowhere", "/nowhere", "/nowhere", "true");
            drive_run_with_secret_directory(
                &client,
                &request,
                (None, None),
                Some(directory),
                &mut out,
                &mut err,
                &mut interrupts,
            )
            .await
        };
        let err = String::from_utf8(err).unwrap();
        assert_eq!(code, EXIT_UNKNOWN, "{err}");
        for line in [notice, sentence] {
            let line = format!("ck motor {name}: {line}");
            assert_eq!(
                err.lines().filter(|shown| *shown == line).count(),
                1,
                "{err}"
            );
        }
        assert_eq!(err.matches("can't be fetched").count(), 1, "{err}");
        assert!(!err.contains("outcome unknown"), "{err}");
        assert!(!err.contains("may still be running"), "{err}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_interrupt_just_before_ck_motor_answers_cancels_the_job() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-interrupt-at-attach");
    let id = Uuid::now_v7();
    let (records, attach) = mpsc::unbounded_channel();
    let ended = TerminalRecord::new(id, Outcome::Cancelled, 0, 0, 0);
    let ended = serde_json::to_vec(&StreamRecord::Terminal(ended)).unwrap();
    records.send(Ok(ended)).unwrap();
    let client = Motor {
        root: scratch.path().to_owned(),
        attach: StdMutex::new(Some(attach)),
        ..Motor::default()
    };
    let args = AttachArgs {
        job_id: id,
        secret_file: None,
        status: false,
    };
    let (interrupt, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut recovery = reattach::Wait::new();
    interrupt.send(()).await.unwrap();
    // The connection to the daemon takes a moment, and the job isn't attached yet.
    let connected = recovery
        .reach(
            || async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(())
            },
            &mut err,
            &mut interrupts,
        )
        .await;
    assert!(matches!(connected, Some(Ok(()))));
    let found = local_reattach_secret(id, None, "secret".as_bytes());
    let code = drive_attach_inner(
        &client,
        &args,
        found,
        recovery,
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    let err = String::from_utf8(err).unwrap();
    assert_eq!(code, EXIT_CANCELLED, "{err}");
    assert_eq!(client.cancelled.lock().unwrap().len(), 1);
    assert!(!err.contains("unknown"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn a_second_interrupt_ends_an_attach_that_gets_no_answer() {
    let (interrupt, mut interrupts) = mpsc::channel(2);
    interrupt.send(()).await.unwrap();
    interrupt.send(()).await.unwrap();
    let mut err = Vec::new();
    let reached = reattach::Wait::new()
        .reach(
            std::future::pending::<Result<(), SubmitError>>,
            &mut err,
            &mut interrupts,
        )
        .await;
    assert!(reached.is_none());
}

#[test]
fn a_windows_exit_code_that_does_not_fit_is_named_in_hex() {
    let ended = |code| {
        let outcome = Outcome::WindowsExit { code };
        let terminal = TerminalRecord::new(Uuid::nil(), outcome, 0, 0, 0);
        let mut err = Vec::new();
        let status = settle(&terminal, &mut err);
        (status, String::from_utf8(err).unwrap())
    };
    let (status, err) = ended(0xC000_0005);
    assert_eq!(status, 1);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("Windows exit code 0xC0000005"), "{err}");
    assert!(ended(256).1.contains("0x00000100"));
    for code in [0, 3, 255] {
        assert_eq!(ended(code), (code as u8, String::new()));
    }
}

#[test]
fn a_job_whose_output_is_gone_still_tells_how_it_ended() {
    let mut terminal = TerminalRecord::new(Uuid::nil(), Outcome::HistoryExpired, 0, 0, 0);
    let mut shown = || {
        let mut err = Vec::new();
        assert_eq!(settle(&terminal, &mut err), EXIT_UNKNOWN);
        terminal.refusal_detail =
            Some("the job ended with exit code 3, but its output isn't kept any more".into());
        String::from_utf8(err).unwrap()
    };
    // From a ck-motor that doesn't say it, or doesn't know it.
    assert!(shown().contains("outcome unknown"));
    let known = shown();
    assert!(
        known.contains("ended with exit code 3, but its output"),
        "{known}"
    );
    assert!(!known.contains("unknown"), "{known}");
}
