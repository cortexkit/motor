//! What `ck motor run` says once ck-motor has copied the job's files.
use motor_protocol::RunRequest;

/// Names only what the caller may really do. Removing the folder is safe for a
/// linked worktree, whose Git objects live with the main checkout, and only if
/// the run doesn't write returned files back into it at the end.
pub(super) fn notice(request: &RunRequest) -> &'static str {
    let linked = request.workspace_key != request.repository_root;
    if linked && request.return_paths.is_empty() {
        "files copied; you can edit or remove this folder"
    } else {
        "files copied; you can edit this folder"
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use motor_protocol::{Progress, ProgressPhase};

    /// Sends the records of one run, in which the copy time repeats.
    struct Copied(bool);

    #[allow(clippy::double_must_use)]
    #[async_trait]
    impl ExecClient for Copied {
        async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
            let id = Uuid::now_v7();
            let wait = |ms| Progress::new(ProgressPhase::PlacementWait, ms, None).unwrap();
            let mut records = vec![StreamRecord::Progress(wait(0))];
            if self.0 {
                records.push(StreamRecord::Progress(
                    wait(0).with_inputs_captured_at_ms(1),
                ));
                records.push(StreamRecord::Progress(
                    wait(2000).with_inputs_captured_at_ms(1),
                ));
            }
            records.push(StreamRecord::Terminal(TerminalRecord::new(
                id,
                Outcome::Exit { code: 0 },
                0,
                0,
                0,
            )));
            let (tx, rx) = mpsc::unbounded_channel();
            for record in records {
                tx.send(Ok(serde_json::to_vec(&record).unwrap())).unwrap();
            }
            Ok(Box::new(QueuedStream(rx)))
        }
        async fn attach(&self, _: Uuid, _: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
            unreachable!()
        }
        async fn status(&self, _: Uuid, _: &str) -> Result<JobStatusReply, SubmitError> {
            unreachable!()
        }
        async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
    }

    async fn stderr(copied: bool, repository_root: &str, returns: &[&str]) -> String {
        let request = RunRequest::new("/w/task", repository_root, "/w/task", "true")
            .with_return_paths(returns.iter().map(|path| (*path).to_owned()).collect());
        let (_, mut interrupts) = mpsc::channel(1);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = drive_run_with_secret_directory(
            &Copied(copied),
            &request,
            (None, None),
            None,
            &mut out,
            &mut err,
            &mut interrupts,
        )
        .await;
        // The fixture sends no returned files, even when the request asks for one.
        assert_eq!(
            code,
            if returns.is_empty() {
                0
            } else {
                EXIT_OUTPUT_INCOMPLETE
            }
        );
        assert!(out.is_empty());
        String::from_utf8(err).unwrap()
    }

    #[tokio::test]
    async fn the_copy_is_reported_once_with_what_the_folder_allows() {
        assert_eq!(
            stderr(true, "/w/main", &[]).await,
            "ck motor run: files copied; you can edit or remove this folder\n"
        );
        assert_eq!(
            stderr(true, "/w/task", &[]).await,
            "ck motor run: files copied; you can edit this folder\n"
        );
        let report = stderr(true, "/w/main", &["/w/task/out"]).await;
        assert!(report.starts_with("ck motor run: files copied; you can edit this folder\n"));
        assert_eq!(report.matches("files copied").count(), 1);
        assert!(report.contains("file delivery was incomplete"), "{report}");
        assert_eq!(stderr(false, "/w/main", &[]).await, "");
    }
}
