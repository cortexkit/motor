use super::*;
use motor_protocol::{Progress, ProgressPhase, QueueBlocker};
use std::sync::atomic::{AtomicUsize, Ordering};

fn queued(id: Uuid, owner: Uuid) -> JobStatusReply {
    JobStatusReply {
        job_id: id,
        state: "queued".into(),
        waiting_on: Some("workspace owner".into()),
        blocker: Some(QueueBlocker {
            job_id: owner,
            started_ms: Some((3 * 3600 + 40 * 60 + 49) * 1000),
            timeout_s: Some(7200),
        }),
        queue_wait_ms: Some(0),
        terminal: None,
        unit: None,
        unit_alive: None,
    }
}

#[test]
fn queue_lines_are_once_per_blocker_change_and_started_is_once() {
    let mut display = QueueDisplay::default();
    let mut err = Vec::new();
    let mut reply = queued(Uuid::now_v7(), Uuid::now_v7());
    display.observe(&reply, &mut err);
    reply.blocker.as_mut().unwrap().started_ms = Some(0);
    display.observe(&reply, &mut err);
    reply.blocker.as_mut().unwrap().job_id = Uuid::now_v7();
    display.observe(&reply, &mut err);
    reply.waiting_on = Some("sibling user of this checkout".into());
    display.observe(&reply, &mut err);
    reply.state = "running".into();
    display.observe(&reply, &mut err);
    display.started(&mut err);
    reply.state = "queued".into();
    display.observe(&reply, &mut err);
    let err = String::from_utf8(err).unwrap();
    assert_eq!(err.matches("queued:").count(), 3, "{err}");
    assert_eq!(err.matches("ck motor run: started\n").count(), 1, "{err}");
    assert!(err.contains("started 03:40:49Z, limit 2 h"), "{err}");
    assert!(err.contains("using this checkout as a sibling"), "{err}");
}

#[test]
fn preparation_prints_its_step_and_silences_the_polled_wait() {
    let mut display = QueueDisplay::default();
    let mut err = Vec::new();
    let step = |step: &str| {
        Progress::new(
            crate::motor::progress::prepare_phase(),
            1_000,
            Some(step.into()),
        )
        .unwrap()
    };
    display.progress(&step("copying files"), &mut err);
    let mut reply = queued(Uuid::now_v7(), Uuid::now_v7());
    reply.blocker = None;
    reply.waiting_on = Some("workspace setup".into());
    display.observe(&reply, &mut err);
    display.progress(&step("installing packages"), &mut err);
    display.started(&mut err);
    assert_eq!(
        String::from_utf8(err).unwrap(),
        "ck motor run: preparing the checkout: copying files\n\
         ck motor run: preparing the checkout: installing packages\n\
         ck motor run: started\n"
    );
}

#[test]
fn capacity_and_old_runner_statuses_do_not_print_queue_lines() {
    let mut display = QueueDisplay::default();
    let mut err = Vec::new();
    let mut reply = queued(Uuid::now_v7(), Uuid::now_v7());
    reply.blocker = None;
    reply.waiting_on = None;
    display.observe(&reply, &mut err);
    reply.waiting_on = Some("permits".into());
    display.observe(&reply, &mut err);
    assert!(err.is_empty());
    reply.waiting_on = Some("memory".into());
    display.observe(&reply, &mut err);
    display.observe(&reply, &mut err);
    assert_eq!(
        String::from_utf8(err).unwrap(),
        "ck motor run: queued: waiting for memory\n"
    );
}

#[tokio::test(start_paused = true)]
async fn polled_queue_status_returns_when_upload_updates_stop() {
    let mut display = QueueDisplay::default();
    let mut err = Vec::new();
    let mut reply = queued(Uuid::now_v7(), Uuid::now_v7());
    reply.waiting_on = Some("memory".into());
    reply.blocker = None;
    display.observe(&reply, &mut err);
    let progress = Progress::new(
        ProgressPhase::Upload,
        2000,
        Some("uploading 10 of 20 KB".into()),
    )
    .unwrap();
    display.progress(&progress, &mut err);
    display.observe(&reply, &mut err);
    tokio::time::advance(Duration::from_secs(11)).await;
    display.observe(&reply, &mut err);
    assert_eq!(
        String::from_utf8(err).unwrap(),
        concat!(
            "ck motor run: queued: waiting for memory\n",
            "ck motor run: uploading 10 of 20 KB\n",
            "ck motor run: queued: waiting for memory\n"
        )
    );
}

struct PollingClient {
    polls: AtomicUsize,
    owners: [Uuid; 2],
    hosted_waiting: bool,
}

#[allow(clippy::double_must_use)]
#[async_trait]
impl ExecClient for PollingClient {
    async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
        unreachable!()
    }
    async fn attach(&self, _: Uuid, _: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
        unreachable!()
    }
    async fn status(&self, id: Uuid, secret: &str) -> Result<JobStatusReply, SubmitError> {
        assert_eq!(secret, "private");
        let poll = self.polls.fetch_add(1, Ordering::SeqCst);
        let mut reply = queued(id, self.owners[usize::from(poll >= 2)]);
        if self.hosted_waiting {
            reply.blocker = None;
            reply.queue_wait_ms = None;
            reply.waiting_on = Some(if poll < 2 {
                "a free Linux server".into()
            } else if poll == 2 {
                "an earlier job on this checkout".into()
            } else {
                "a free Linux server (the broker has no free capacity)".into()
            });
            return Ok(reply);
        }
        if poll >= 4 {
            reply.state = "running".into();
        }
        Ok(reply)
    }
    async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn run_polls_live_status_until_started_without_heartbeat_spam() {
    let client = PollingClient {
        polls: AtomicUsize::new(0),
        owners: [Uuid::now_v7(), Uuid::now_v7()],
        hosted_waiting: false,
    };
    let id = Uuid::now_v7();
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(Ok(serde_json::to_vec(&StreamRecord::Accepted(
        motor_protocol::Accepted::new(id, 0),
    ))
    .unwrap()))
        .unwrap();
    tokio::spawn(async move {
        // Polls land at 5, 7, 9, 11 and 13 s; the fifth reports the start.
        tokio::time::sleep(Duration::from_secs(15)).await;
        let terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0);
        tx.send(Ok(
            serde_json::to_vec(&StreamRecord::Terminal(terminal)).unwrap()
        ))
        .unwrap();
    });
    let (_, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = consume(
        &client,
        Box::new(QueuedStream(rx)),
        Session {
            files_copied: None,
            records: None,
            returns: returned_files::Returns::new(
                None,
                None,
                cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP,
            ),
            job_id: None,
            secret: Some("private".into()),
            secret_file: None,
            secret_for_attach: None,
            default_secret_directory: None,
            default_secret_file: None,
            initial_recovery: None,
            cancel: false,
            attach_secret_path: None,
        },
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    assert_eq!(code, 0);
    assert!(out.is_empty());
    let err = String::from_utf8(err).unwrap();
    assert_eq!(err.matches("queued:").count(), 2, "{err}");
    assert!(!err.contains("checkout:"), "{err}");
    assert_eq!(err.matches("ck motor run: started\n").count(), 1, "{err}");
    assert!(!err.contains("private"));
    assert_eq!(client.polls.load(Ordering::SeqCst), 5);
}

#[tokio::test(start_paused = true)]
async fn run_reports_hosted_lease_wait_before_acceptance_once_per_change() {
    let client = PollingClient {
        polls: AtomicUsize::new(0),
        owners: [Uuid::now_v7(), Uuid::now_v7()],
        hosted_waiting: true,
    };
    let scratch = cortexkit_test_support::ScratchDir::new("cli-hosted-lease-wait");
    let secret_file = SecretFile::create(&scratch.join("secret")).unwrap();
    let id = Uuid::now_v7();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let send = |value| tx.send(Ok(serde_json::to_vec(&value).unwrap())).unwrap();
        let placement = |ms| {
            let progress = Progress::new(
                ProgressPhase::PlacementWait,
                ms,
                Some("waiting for a host with 2 free vCPUs".into()),
            )
            .unwrap()
            .with_job_id(id);
            let mut value = serde_json::json!(StreamRecord::Progress(progress));
            value["hosted"] = serde_json::json!(crate::HostedJobState::default());
            value
        };
        let mut initial = placement(0);
        initial["direct_job"] = serde_json::json!({"job_id":id,"secret":"private"});
        send(initial);
        tokio::time::sleep(Duration::from_secs(6)).await;
        send(placement(6000));
        tokio::time::sleep(Duration::from_secs(6)).await;
        send(serde_json::json!(StreamRecord::Accepted(
            motor_protocol::Accepted::new(id, 0),
        )));
        send(serde_json::json!(StreamRecord::Started(
            motor_protocol::Started::new(0, 0, 1),
        )));
        send(serde_json::json!(StreamRecord::Terminal(
            TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0),
        )));
    });
    let (_, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = consume(
        &client,
        Box::new(QueuedStream(rx)),
        Session {
            files_copied: None,
            records: None,
            returns: returned_files::Returns::new(
                None,
                None,
                cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP,
            ),
            job_id: None,
            secret: None,
            secret_file: Some(secret_file),
            secret_for_attach: None,
            default_secret_directory: None,
            default_secret_file: None,
            initial_recovery: None,
            cancel: false,
            attach_secret_path: None,
        },
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(client.polls.load(Ordering::SeqCst), 4);
    let err = String::from_utf8(err).unwrap();
    let mut lines = err.lines();
    assert!(lines.next().unwrap().starts_with("ck motor run: job_id="));
    assert_eq!(
        lines.collect::<Vec<_>>(),
        [
            "ck motor run: queued: waiting for a free Linux server",
            "ck motor run: queued: waiting for an earlier job on this checkout",
            "ck motor run: queued: waiting for a free Linux server (the broker has no free capacity)",
            "ck motor run: started",
        ]
    );
}

#[test]
fn queued_gate_hint_preserves_broker_advice() {
    let mut status = queued(Uuid::now_v7(), Uuid::now_v7());
    status.blocker = None;
    for (label, gate, expected) in [
        (
            "a free Linux server (the broker has no free capacity)",
            true,
            "ck motor run: queued: waiting for a free Linux server (the broker has no free capacity); --allow-spill can start sooner\n",
        ),
        (
            "an earlier job on this checkout; a time limit of 1 hour or less can start sooner",
            true,
            "ck motor run: queued: waiting for an earlier job on this checkout; a time limit of 1 hour or less with --allow-spill can start sooner\n",
        ),
        (
            "a free Linux server (the broker has no free capacity)",
            false,
            "ck motor run: queued: waiting for a free Linux server (the broker has no free capacity)\n",
        ),
        (
            "a free Windows server (the broker has no free capacity)",
            true,
            "ck motor run: queued: waiting for a free Windows server (the broker has no free capacity)\n",
        ),
    ] {
        status.waiting_on = Some(label.into());
        let mut err = Vec::new();
        QueueDisplay::new(gate).observe(&status, &mut err);
        assert_eq!(String::from_utf8(err).unwrap(), expected);
    }
}

#[test]
fn project_first_waits_read_as_a_sentence_and_the_advice_prints_once() {
    const FREE: &str = "a free Linux server (the broker has no free capacity)";
    const FIRST: &str = "another build of this project goes first: 01a29e4b-4fa9";
    const OFFER: &str =
        "; ck motor first 01a29e4c-0000 puts it before this project's other waiting builds";
    let mut status = queued(Uuid::now_v7(), Uuid::now_v7());
    status.blocker = None;
    let mut display = QueueDisplay::default();
    let mut err = Vec::new();
    for label in [
        FREE.to_owned(),
        format!("{FREE}{OFFER}"),
        format!("{FREE}{OFFER}"),
        FREE.to_owned(),
        format!("{FIRST}{OFFER}"),
    ] {
        status.waiting_on = Some(label);
        display.observe(&status, &mut err);
    }
    assert_eq!(
        String::from_utf8(err).unwrap(),
        format!(
            "ck motor run: queued: waiting for {FREE}\n\
             ck motor run: queued: waiting for {FREE}{OFFER}\n\
             ck motor run: queued: {FIRST}\n"
        )
    );
    assert!(linux_lease_wait(FIRST));
}

#[tokio::test(start_paused = true)]
async fn run_renders_stream_upload_before_polled_queue_status() {
    let client = PollingClient {
        polls: AtomicUsize::new(0),
        owners: [Uuid::now_v7(), Uuid::now_v7()],
        hosted_waiting: false,
    };
    let id = Uuid::now_v7();
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(Ok(serde_json::to_vec(&StreamRecord::Accepted(
        motor_protocol::Accepted::new(id, 0),
    ))
    .unwrap()))
        .unwrap();
    tokio::spawn(async move {
        let send = |record| tx.send(Ok(serde_json::to_vec(&record).unwrap())).unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        send(StreamRecord::Progress(
            Progress::new(
                ProgressPhase::Upload,
                2000,
                Some("uploading 1 of 64 MB".into()),
            )
            .unwrap(),
        ));
        // The polls at 5 and 7 s see a queued status during upload. The
        // QueueWait record then lets the poll at 9 s explain the wait.
        tokio::time::sleep(Duration::from_secs(6)).await;
        send(StreamRecord::Progress(
            Progress::new(ProgressPhase::QueueWait, 8000, None).unwrap(),
        ));
        tokio::time::sleep(Duration::from_secs(7)).await;
        send(StreamRecord::Terminal(TerminalRecord::new(
            id,
            Outcome::Exit { code: 0 },
            0,
            0,
            0,
        )));
    });
    let (_, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = consume(
        &client,
        Box::new(QueuedStream(rx)),
        Session {
            files_copied: None,
            records: None,
            returns: returned_files::Returns::new(
                None,
                None,
                cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP,
            ),
            job_id: None,
            secret: Some("private".into()),
            secret_file: None,
            secret_for_attach: None,
            default_secret_directory: None,
            default_secret_file: None,
            initial_recovery: None,
            cancel: false,
            attach_secret_path: None,
        },
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    assert_eq!(code, 0);
    let err = String::from_utf8(err).unwrap();
    let upload = err.find("ck motor run: uploading 1 of 64 MB\n");
    let wait = err.find("ck motor run: queued: ");
    assert!(
        matches!((upload, wait), (Some(upload), Some(wait)) if upload < wait),
        "{err}"
    );
    assert_eq!(err.matches("queued:").count(), 1, "{err}");
    assert!(err.contains(&client.owners[1].to_string()), "{err}");
    assert!(!err.contains(&client.owners[0].to_string()), "{err}");
}

#[tokio::test(start_paused = true)]
async fn a_job_that_finishes_promptly_reads_no_status_and_prints_nothing_new() {
    let client = PollingClient {
        polls: AtomicUsize::new(0),
        owners: [Uuid::now_v7(), Uuid::now_v7()],
        hosted_waiting: false,
    };
    let id = Uuid::now_v7();
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(Ok(serde_json::to_vec(&StreamRecord::Accepted(
        motor_protocol::Accepted::new(id, 0),
    ))
    .unwrap()))
        .unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0);
        tx.send(Ok(
            serde_json::to_vec(&StreamRecord::Terminal(terminal)).unwrap()
        ))
        .unwrap();
    });
    let (_, mut interrupts) = mpsc::channel(1);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = consume(
        &client,
        Box::new(QueuedStream(rx)),
        Session {
            files_copied: None,
            records: None,
            returns: returned_files::Returns::new(
                None,
                None,
                cortexkit_exec_remote_types::RETURN_CHUNKED_MAX_BYTES_CAP,
            ),
            job_id: None,
            secret: Some("private".into()),
            secret_file: None,
            secret_for_attach: None,
            default_secret_directory: None,
            default_secret_file: None,
            initial_recovery: None,
            cancel: false,
            attach_secret_path: None,
        },
        &mut out,
        &mut err,
        &mut interrupts,
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(client.polls.load(Ordering::SeqCst), 0);
    let err = String::from_utf8(err).unwrap();
    assert!(!err.contains("queued:"), "{err}");
    assert!(!err.contains("started"), "{err}");
}

type Records = mpsc::UnboundedReceiver<Result<Vec<u8>, StreamFailure>>;

/// A ck-motor whose job waits for one thing after the other.
struct WaitingClient {
    records: std::sync::Mutex<Option<Records>>,
    waits: std::sync::Mutex<std::collections::VecDeque<String>>,
}

#[async_trait]
impl ExecClient for WaitingClient {
    async fn run(&self, _: &RunRequest) -> Result<Box<dyn RecordStream>, SubmitError> {
        let records = self.records.lock().unwrap().take().unwrap();
        Ok(Box::new(QueuedStream(records)))
    }
    async fn attach(&self, _: Uuid, _: &str) -> Result<Box<dyn RecordStream>, SubmitError> {
        unreachable!()
    }
    async fn status(&self, id: Uuid, _: &str) -> Result<JobStatusReply, SubmitError> {
        let mut waits = self.waits.lock().unwrap();
        let waiting = match waits.len() {
            1 => waits[0].clone(),
            _ => waits.pop_front().unwrap(),
        };
        let mut reply = queued(id, id);
        reply.blocker = None;
        reply.waiting_on = Some(waiting);
        Ok(reply)
    }
    async fn cancel(&self, _: Uuid, _: Option<&str>) -> Result<(), String> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn run_shows_an_outage_and_afterwards_the_wait_for_a_server_again() {
    let free_server = crate::hosted::LEASE_WAIT_LABEL.to_owned();
    let outage = format!(
        "{} since 12:00 UTC)",
        crate::hosted::outage::UNREACHABLE_LABEL
    );
    let (tx, records) = mpsc::unbounded_channel();
    let client = WaitingClient {
        records: std::sync::Mutex::new(Some(records)),
        waits: std::sync::Mutex::new(
            [&free_server, &outage, &outage, &free_server]
                .map(Clone::clone)
                .into(),
        ),
    };
    let id = Uuid::now_v7();
    tokio::spawn(async move {
        let send = |value| tx.send(Ok(serde_json::to_vec(&value).unwrap())).unwrap();
        let waiting = Progress::new(ProgressPhase::PlacementWait, 0, None).unwrap();
        let mut first = serde_json::json!(StreamRecord::Progress(waiting.with_job_id(id)));
        first["hosted"] = serde_json::json!(crate::HostedJobState::default());
        first["direct_job"] = serde_json::json!({"job_id":id,"secret":"private"});
        send(first);
        // Status is read after 5, 7, 9 and 11 seconds.
        tokio::time::sleep(Duration::from_secs(12)).await;
        send(serde_json::json!(StreamRecord::Terminal(
            TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0),
        )));
    });
    let scratch = cortexkit_test_support::ScratchDir::new("cli-outage-line");
    let directory = prepare_default_secret_directory_under(scratch.path()).unwrap();
    let request = RunRequest::new("/nowhere", "/nowhere", "/nowhere", "true");
    let (_tx, mut interrupts) = mpsc::channel(1);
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
    assert_eq!(code, 0, "{err}");
    let shown: Vec<_> = err
        .lines()
        .filter(|line| line.contains("queued:"))
        .collect();
    let wait = format!("ck motor run: queued: waiting for {free_server}");
    let unreachable = format!("ck motor run: queued: waiting for {outage}");
    assert_eq!(shown, [&wait, &unreachable, &wait]);
}
