use super::super::*;
use motor_protocol::{BytePayload, Output, RefusalReason};
use std::sync::Mutex as StdMutex;

struct Finished {
    stream: StdMutex<Option<Vec<StreamRecord>>>,
    status: serde_json::Value,
}

impl Finished {
    fn new(terminal: TerminalRecord, output: Option<StreamRecord>) -> Self {
        Self {
            status: json!({
                "job_id": terminal.job_id, "state": "terminal", "terminal": terminal,
            }),
            stream: StdMutex::new(Some(
                output
                    .into_iter()
                    .chain([StreamRecord::Terminal(terminal)])
                    .collect(),
            )),
        }
    }

    fn stream(&self) -> Result<Box<dyn RecordStream>, SubmitError> {
        let (records, stream) = mpsc::unbounded_channel();
        for record in self.stream.lock().unwrap().take().expect("only one stream") {
            records
                .send(Ok(serde_json::to_vec(&record).unwrap()))
                .unwrap();
        }
        Ok(Box::new(QueuedStream(stream)))
    }
}

#[async_trait]
impl ExecClient for Finished {
    async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.stream()
    }

    async fn attach(&self, _: Uuid, _: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
        self.stream()
    }

    async fn status(&self, _: Uuid, _: &str) -> Result<JobStatusReply, SubmitError> {
        unreachable!("only raw status is read")
    }

    async fn status_json(&self, _: Uuid, _: &str) -> Result<serde_json::Value, SubmitError> {
        Ok(self.status.clone())
    }

    async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
        unreachable!("the finished job is not cancelled")
    }
}

#[tokio::test]
async fn replayed_terminal_uses_status_205_and_explains_the_command_exited_zero() {
    let id = Uuid::now_v7();
    let terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0)
        .with_refusal_detail("rule=output_incomplete; internal evidence");
    let client = Finished::new(terminal, None);
    let args = AttachArgs {
        job_id: id,
        secret_file: None,
        status: false,
    };
    let (_interrupt, mut interrupts) = mpsc::channel(1);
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
    assert_eq!(code, 205, "{err}");
    assert!(out.is_empty());
    assert_eq!(
        err,
        format!("ck motor attach: job_id={id} (exit code 0): Some job output is missing. Do not rely on the result.\n"),
    );
}

#[test]
fn the_terminal_prefix_selects_the_warning_and_only_confirmed_loss_changes_success() {
    let id = Uuid::now_v7();
    for (detail, success_status, warning) in [
        (
            "rule=disk_full; output_incomplete=true; internal evidence",
            EXIT_OUTPUT_INCOMPLETE,
            "This job reached its disk limit. Some output is missing. Files may be incomplete. Do not rely on the result.",
        ),
        (
            "rule=disk_full; internal evidence; output_incomplete=true;",
            0,
            "This job reached its disk limit. Output and files may be incomplete. Do not rely on the result.",
        ),
        (
            "rule=disk_full; output_incomplete=true",
            0,
            "This job reached its disk limit. Output and files may be incomplete. Do not rely on the result.",
        ),
        (
            "rule=output_incomplete; internal evidence",
            EXIT_OUTPUT_INCOMPLETE,
            "Some job output is missing. Do not rely on the result.",
        ),
    ] {
        for (code, expected) in [(0, success_status), (23, 23)] {
            let terminal = TerminalRecord::new(id, Outcome::Exit { code }, 0, 0, 0)
                .with_refusal_detail(detail);
            let mut err = Vec::new();
            assert_eq!(exit_code(&terminal), expected, "{detail}");
            assert_eq!(settle(&terminal, &mut err), expected, "{detail}");
            assert_eq!(
                String::from_utf8(err).unwrap(),
                format!("ck motor run: job_id={id} (exit code {code}): {warning}\n"),
            );
        }
    }
}

#[test]
fn confirmed_loss_does_not_replace_other_outcomes() {
    let id = Uuid::now_v7();
    for (outcome, killed, expected) in [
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
        (Outcome::Exit { code: -1 }, None, 1),
        (Outcome::Signal { signal: 9 }, None, 137),
        (Outcome::Cancelled, None, EXIT_CANCELLED),
        (
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerFull,
            },
            None,
            EXIT_REFUSED,
        ),
        (Outcome::OutcomeUnknown, None, EXIT_UNKNOWN),
        (Outcome::HistoryExpired, None, EXIT_UNKNOWN),
        (Outcome::WindowsExit { code: 0 }, None, 0),
        (Outcome::WindowsExit { code: 42 }, None, 42),
        (Outcome::WindowsExit { code: 0xC000_0005 }, None, 1),
    ] {
        let windows_code = match outcome {
            Outcome::WindowsExit { code } => Some(code),
            _ => None,
        };
        let mut terminal = TerminalRecord::new(id, outcome, 0, 0, 0)
            .with_refusal_detail("rule=output_incomplete; internal evidence");
        terminal.killed = killed;
        let mut err = Vec::new();
        assert_eq!(exit_code(&terminal), expected, "{terminal:?}");
        assert_eq!(settle(&terminal, &mut err), expected, "{terminal:?}");
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains(&format!("job_id={id}")), "{err}");
        assert!(
            err.contains("Some job output is missing. Do not rely on the result."),
            "{err}"
        );
        assert!(
            !err.contains("rule=") && !err.contains("internal evidence"),
            "{err}"
        );
        if let Some(code) = windows_code {
            assert!(
                err.contains(&format!("(Windows exit code {code})")),
                "{err}"
            );
        }
    }
}

#[test]
fn terminal_detail_must_start_with_an_exact_marker() {
    for detail in [
        "some detail; rule=disk_full; output_incomplete=true;",
        " rule=output_incomplete;",
        "rule=output_incomplete",
        "rule=output_incomplete_extra;",
        "rule=disk_fully;",
        "Rule=disk_full;",
    ] {
        let terminal = TerminalRecord::new(Uuid::nil(), Outcome::Exit { code: 0 }, 0, 0, 0)
            .with_refusal_detail(detail);
        let mut err = Vec::new();
        assert_eq!(exit_code(&terminal), 0, "{detail}");
        assert_eq!(settle(&terminal, &mut err), 0, "{detail}");
        assert!(
            err.is_empty(),
            "{detail}: {}",
            String::from_utf8_lossy(&err)
        );
    }
}

#[tokio::test]
async fn run_reports_missing_output_without_changing_the_record_or_last_pipe_diagnostic() {
    let id = Uuid::now_v7();
    let terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0)
        .with_pipestatus(vec![1, 0])
        .with_refusal_detail("rule=disk_full; output_incomplete=true; internal evidence");
    let original = json!(StreamRecord::Terminal(terminal.clone()));
    let client = Finished::new(terminal, None);
    let scratch = cortexkit_test_support::ScratchDir::new("cli-output-incomplete");
    let recorded = scratch.join("records.jsonl");
    let request = RunRequest::new("/nowhere", "/nowhere", "/nowhere", "false | cat");
    let (_interrupt, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = drive_run_with_secret_directory(
        &client,
        &request,
        (None, Some(records::Capture::create(&recorded).unwrap())),
        None,
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    let err = String::from_utf8(err).unwrap();
    assert_eq!(code, EXIT_OUTPUT_INCOMPLETE, "{err}");
    assert!(out.is_empty());
    assert_eq!(
        err,
        format!("ck motor run: a part of the last pipe failed: 1, 0\nck motor run: job_id={id} (exit code 0): This job reached its disk limit. Some output is missing. Files may be incomplete. Do not rely on the result.\n"),
    );
    let record: serde_json::Value = serde_json::from_slice(&fs::read(recorded).unwrap()).unwrap();
    assert_eq!(record, original);
}

#[tokio::test]
async fn marker_shaped_command_output_is_only_printed_as_output() {
    let id = Uuid::now_v7();
    let terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0);
    let args = AttachArgs {
        job_id: id,
        secret_file: None,
        status: false,
    };
    let (_interrupt, mut interrupts) = mpsc::channel(1);
    for (stream, bytes) in [
        (
            OutputStream::Stdout,
            b"rule=disk_full; output_incomplete=true;\n".as_slice(),
        ),
        (
            OutputStream::Stderr,
            b"rule=output_incomplete;\n".as_slice(),
        ),
    ] {
        let is_stdout = matches!(stream, OutputStream::Stdout);
        let output = Output::new(1, stream, BytePayload(bytes.to_vec()));
        let client = Finished::new(terminal.clone(), Some(StreamRecord::Output(output)));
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
        assert_eq!(code, 0);
        if is_stdout {
            assert_eq!(out, bytes);
            assert!(err.is_empty());
        } else {
            assert_eq!(err, bytes);
            assert!(out.is_empty());
        }
    }
}

#[tokio::test]
async fn attach_status_keeps_the_json_and_remote_outcome_without_a_stream_warning() {
    let id = Uuid::now_v7();
    let terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0)
        .with_refusal_detail("rule=disk_full; output_incomplete=true; internal evidence");
    let client = Finished::new(terminal, None);
    let args = AttachArgs {
        job_id: id,
        secret_file: None,
        status: true,
    };
    let (_interrupt, mut interrupts) = mpsc::channel(1);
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
    assert_eq!(code, 0);
    assert_eq!(err, b"checkout: unknown\n");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out).unwrap(),
        client.status
    );
    assert!(client.stream.lock().unwrap().is_some());
}

#[test]
fn run_and_attach_help_explain_incomplete_delivery_status() {
    let explanation = "205 the command exited with 0 but a requested file did not reach its destination,\n\
                       or the runner reported missing Linux job output. Check its effects before running it again.";
    for command in [Command::Run, Command::Attach] {
        assert!(command.help().contains(explanation));
    }
}
