use super::super::*;
use super::failed_part;
use std::sync::Mutex as StdMutex;

/// A ck-motor with one job, which has finished. Its result says what the job
/// cost, so the command also prints its line about that.
struct Finished {
    record: Vec<u8>,
    status: StdMutex<Option<serde_json::Value>>,
}

impl Finished {
    fn new(terminal: &TerminalRecord) -> Self {
        let mut record = json!(StreamRecord::Terminal(terminal.clone()));
        record["hosted"] = json!(crate::HostedJobState::default());
        Self {
            record: serde_json::to_vec(&record).unwrap(),
            status: StdMutex::new(Some(json!({
                "job_id": terminal.job_id, "state": "terminal", "terminal": terminal,
            }))),
        }
    }

    fn stream(&self) -> Result<Box<dyn RecordStream>, SubmitError> {
        let (records, stream) = mpsc::unbounded_channel();
        records.send(Ok(self.record.clone())).unwrap();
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
        unreachable!("only the raw status is read")
    }
    async fn status_json(&self, _: Uuid, _: &str) -> Result<serde_json::Value, SubmitError> {
        Ok(self.status.lock().unwrap().take().unwrap())
    }
    async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
        unreachable!("nothing is cancelled")
    }
}

fn exited(code: i32, parts: &[i32]) -> TerminalRecord {
    TerminalRecord::new(Uuid::now_v7(), Outcome::Exit { code }, 0, 0, 0)
        .with_pipestatus(parts.to_vec())
}

#[tokio::test]
async fn run_and_attach_end_with_the_parts_of_a_pipe_that_hides_a_failure() {
    let terminal = exited(0, &[1, 0]);
    let client = Finished::new(&terminal);
    let scratch = cortexkit_test_support::ScratchDir::new("cli-last-pipe");
    let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
    let recorded = scratch.join("records.jsonl");
    let request = RunRequest::new("/nowhere", "/nowhere", "/nowhere", "false | cat");
    let (_interrupt, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = drive_run_with_secret_directory(
        &client,
        &request,
        (None, Some(records::Capture::create(&recorded).unwrap())),
        Some(directory),
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    let err = String::from_utf8(err).unwrap();
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        err.lines().last(),
        Some("ck motor run: a part of the last pipe failed: 1, 0"),
        "{err}"
    );
    let record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&recorded).unwrap()).unwrap();
    assert_eq!(record["pipestatus"], json!([1, 0]));

    for status in [false, true] {
        let args = AttachArgs {
            job_id: terminal.job_id,
            secret_file: None,
            status,
        };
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
        assert_eq!(code, 0, "{err}");
        if status {
            let shown: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(shown["terminal"]["pipestatus"], json!([1, 0]));
        } else {
            assert_eq!(
                err.lines().last(),
                Some("ck motor attach: a part of the last pipe failed: 1, 0"),
                "{err}"
            );
        }
    }
}

#[test]
fn nothing_is_said_when_the_exit_code_shows_the_failure_or_nothing_failed() {
    assert_eq!(failed_part(&exited(0, &[0, 0])), None);
    assert_eq!(failed_part(&exited(3, &[1, 3])), None);
    let unknown = TerminalRecord::new(Uuid::now_v7(), Outcome::Exit { code: 0 }, 0, 0, 0);
    assert_eq!(failed_part(&unknown), None);
    let mut stopped = exited(0, &[1, 0]);
    stopped.killed = Some(Killed::Deadline);
    assert_eq!(failed_part(&stopped), None);
    let mut windows = exited(0, &[0, 101, 0]);
    windows.outcome = Outcome::WindowsExit { code: 0 };
    assert_eq!(
        failed_part(&windows).as_deref(),
        Some("a part of the last pipe failed: 0, 101, 0")
    );
}
