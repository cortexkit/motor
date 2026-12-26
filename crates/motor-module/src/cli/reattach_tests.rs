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
