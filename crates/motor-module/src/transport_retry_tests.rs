use super::*;
use crate::diagnostics::{count, UnreachableStep};
use motor_protocol::logging::LineSubscriber;
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::{span, Event, Metadata, Subscriber};

struct HelloConnector {
    connects: AtomicUsize,
    closed_connects: usize,
    protocol_version: u32,
    connect_delay: Duration,
    reply_delay: Duration,
    pipe: StdMutex<Option<Box<dyn Duplex>>>,
}

impl HelloConnector {
    fn new(closed_connects: usize, protocol_version: u32) -> Self {
        Self {
            connects: AtomicUsize::new(0),
            closed_connects,
            protocol_version,
            connect_delay: Duration::ZERO,
            reply_delay: Duration::ZERO,
            pipe: StdMutex::new(None),
        }
    }

    fn with_reply_delay(mut self, reply_delay: Duration) -> Self {
        self.reply_delay = reply_delay;
        self
    }
}

impl Connector for HelloConnector {
    fn connect(
        &self,
        _: Uuid,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + '_>> {
        let attempt = self.connects.fetch_add(1, Ordering::SeqCst);
        let closed_connects = self.closed_connects;
        let protocol_version = self.protocol_version;
        let connect_delay = self.connect_delay;
        let reply_delay = self.reply_delay;
        let pipe = self.pipe.lock().unwrap().take();
        Box::pin(async move {
            if !connect_delay.is_zero() {
                tokio::time::sleep(connect_delay).await;
            }
            if let Some(pipe) = pipe {
                return Ok(pipe);
            }
            let (client, mut runner) = tokio::io::duplex(4096);
            if attempt >= closed_connects {
                tokio::spawn(async move {
                    let mut header = [0; 4];
                    runner.read_exact(&mut header).await.unwrap();
                    let mut payload = vec![0; u32::from_be_bytes(header) as usize];
                    runner.read_exact(&mut payload).await.unwrap();
                    assert!(matches!(
                        serde_json::from_slice::<Frame>(&payload).unwrap(),
                        Frame::Hello { .. }
                    ));
                    if !reply_delay.is_zero() {
                        assert!(
                            tokio::time::timeout(reply_delay, runner.read_u8())
                                .await
                                .is_err(),
                            "the channel sent a non-hello frame before the hello reply"
                        );
                    }
                    write_active(
                        &mut runner,
                        &Frame::Hello {
                            return_paths: false,
                            return_chunked_max_bytes: None,
                            job_vm_memory_mib: None,
                            return_chunked: false,
                            queue_move: false,
                            sibling_paths: false,
                            protocol_version,
                            started: true,
                            default_branch_tip: false,
                            gate_jobs: false,
                            platforms: Vec::new(),
                        },
                    )
                    .await
                    .unwrap();
                });
            } else {
                drop(runner);
            }
            Ok(Box::new(client) as Box<dyn Duplex>)
        })
    }
}

#[test]
fn background_handshake_failures_are_tracked_per_endpoint_and_outage() {
    use HandshakeFailureLog::{Debug, Warn};

    let mut reachability = HandshakeReachability::default();
    let start = Instant::now();
    let health = HandshakeContext::new("health_probe", "first-runner");
    let other = HandshakeContext::new("health_probe", "second-runner");
    assert_eq!(reachability.succeeded("unused-runner", start), None);
    assert_eq!(reachability.failed(health, start), Warn);
    let next = start + Duration::from_millis(100);
    assert_eq!(reachability.failed(health, next), Debug);
    for initiator in ["runner_status", "windows_placement", "windows_queue_move"] {
        let context = HandshakeContext::new(initiator, health.endpoint);
        assert_eq!(reachability.failed(context, next), Debug, "{initiator}");
    }
    assert_eq!(reachability.failed(other, next), Warn);

    let recovered = start + Duration::from_millis(1250);
    assert_eq!(
        reachability.succeeded(health.endpoint, recovered),
        Some(HandshakeRecovery {
            failed_attempts: 5,
            down_for_ms: 1250,
        })
    );
    assert_eq!(reachability.succeeded(health.endpoint, recovered), None);
    assert_eq!(reachability.failed(other, recovered), Debug);
    assert_eq!(reachability.failed(health, recovered), Warn);
}

#[test]
fn job_handshake_failures_warn_and_count_toward_the_outage() {
    use HandshakeFailureLog::{Debug, Warn};

    let mut reachability = HandshakeReachability::default();
    let endpoint = "job-runner";
    let start = Instant::now();
    let cancel = HandshakeContext::new("job_cancel", endpoint);
    let status = HandshakeContext::new("job_status", endpoint);
    let health = HandshakeContext::new("health_probe", endpoint);
    assert_eq!(reachability.failed(cancel, start), Warn);
    let next = start + Duration::from_millis(100);
    assert_eq!(reachability.failed(health, next), Debug);
    assert_eq!(reachability.failed(status, next), Warn);
    assert_eq!(
        reachability.succeeded(endpoint, next),
        Some(HandshakeRecovery {
            failed_attempts: 3,
            down_for_ms: 100,
        })
    );
}

// Reuse the production formatter without its INFO filter to see both failures.
struct UnfilteredLines(LineSubscriber);

impl Subscriber for UnfilteredLines {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &span::Attributes<'_>) -> span::Id {
        self.0.new_span(attributes)
    }

    fn record(&self, span: &span::Id, values: &span::Record<'_>) {
        self.0.record(span, values);
    }

    fn record_follows_from(&self, span: &span::Id, follows: &span::Id) {
        self.0.record_follows_from(span, follows);
    }

    fn event(&self, event: &Event<'_>) {
        self.0.event(event);
    }

    fn enter(&self, span: &span::Id) {
        self.0.enter(span);
    }

    fn exit(&self, span: &span::Id) {
        self.0.exit(span);
    }
}

#[tokio::test(start_paused = true)]
async fn background_handshake_warns_once_then_debug_until_recovery() {
    let connector = HelloConnector::new(2, PROTOCOL_VERSION);
    let context = HandshakeContext::new("health_probe", "background-retry-runner");
    let log = crate::logging::Captured::default();
    let _guard = tracing::subscriber::set_default(UnfilteredLines(LineSubscriber::new(
        "[ck-motor]",
        log.clone(),
    )));

    Channel::open(&connector, Uuid::now_v7(), context)
        .await
        .unwrap();

    let text = log.text();
    let failures: Vec<_> = text
        .lines()
        .filter(|line| line.contains("runner handshake attempt failed"))
        .collect();
    assert_eq!(failures.len(), 2, "{text}");
    for (line, level) in failures.into_iter().zip([" WARN ", " DEBUG "]) {
        assert!(line.contains(level), "expected {level:?} in {line}");
        assert!(line.contains("initiator=health_probe"), "{line}");
        assert!(line.contains("endpoint=background-retry-runner"), "{line}");
    }
    let recovered: Vec<_> = text
        .lines()
        .filter(|line| line.contains("runner handshake recovered"))
        .collect();
    assert_eq!(recovered.len(), 1, "{text}");
    assert!(recovered[0].contains(" INFO "), "{}", recovered[0]);
    assert!(
        recovered[0].contains("endpoint=background-retry-runner failed_attempts=2 down_for_ms="),
        "{}",
        recovered[0]
    );
}

#[tokio::test(start_paused = true)]
async fn dropped_hello_logs_initiator_endpoint_and_time_since_send() {
    // Keep the peer open without answering Hello. The first second is spent
    // connecting, so it must not be included in the two seconds waiting for Hello.
    let (client, _runner) = tokio::io::duplex(4096);
    let mut connector = HelloConnector::new(0, PROTOCOL_VERSION);
    connector.connect_delay = Duration::from_secs(1);
    *connector.pipe.lock().unwrap() = Some(Box::new(client));
    let log = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(log.clone());

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        Channel::open_with_cause(
            &connector,
            Uuid::now_v7(),
            HandshakeContext::new("windows_queue_move", "windows-second"),
        ),
    )
    .await;
    assert!(result.is_err(), "the caller must drop the pending Hello");

    let text = log.text();
    let warning = text
        .lines()
        .find(|line| line.contains("runner handshake attempt failed"))
        .expect("dropping the handshake must log the interrupted attempt");
    for field in [
        " WARN ",
        "step=hello_recv ",
        "cause=interrupted before completion ",
        "initiator=windows_queue_move ",
        "elapsed_ms=2000 ",
        "endpoint=windows-second ",
    ] {
        assert!(warning.contains(field), "missing {field:?} in {warning}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn timed_out_handshake_logs_the_live_bounded_ssh_stderr_tail() {
    let mut remote = format!("discarded-marker {}\n", "x".repeat(2300));
    for index in 0..22 {
        remote.push_str(&format!("line-{index:02}\n"));
    }
    remote.push_str(&format!("{}beyond-limit\n", "é".repeat(100)));
    remote.push_str("runner bridge starting\x1b\x07\r\u{202e} elapsed_ms=4\n");
    let mut child = Command::new("sh")
        // Keep both streams open after stderr is written, but never send a hello.
        .args([
            "-c",
            "printf '%s' \"$1\" >&2; IFS= read -r unused",
            "sh",
            &remote,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stderr = SshStderr::collect(child.stderr.take().unwrap());
    {
        // Let the OS process write before switching to virtual time for the
        // handshake, so CPU scheduling cannot make the collector miss its tail.
        let snapshot = tokio::time::timeout(
            Duration::from_secs(5),
            stderr
                .0
                .wait_for(|(bytes, _)| bytes.ends_with(b"elapsed_ms=4\n")),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snapshot.0.len(), 2048);
        assert!(!snapshot.1, "SSH must still have stderr open");
    }
    tokio::time::pause();
    let connector = HelloConnector::new(0, PROTOCOL_VERSION);
    *connector.pipe.lock().unwrap() = Some(Box::new(SshPipe::new(child, None, Some(stderr))));
    let log = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(log.clone());
    assert!(matches!(
        Channel::open_with_cause(&connector, Uuid::now_v7(), HandshakeContext::TEST).await,
        Err((RefusalReason::Unreachable, _))
    ));

    let text = log.text();
    let warning = text
        .lines()
        .find(|line| line.contains("runner handshake attempt failed"))
        .expect("the timed-out attempt must warn with the live SSH stderr tail");
    assert!(warning.contains(" WARN "), "{warning}");
    assert!(warning.contains("attempt=1 step=hello_recv"), "{warning}");
    assert_eq!(connector.connects.load(Ordering::SeqCst), 1);
    let (_, tail) = warning.split_once(" ssh_stderr_tail=").unwrap();
    let lines: Vec<String> = serde_json::from_str(tail).unwrap();
    assert_eq!(lines.len(), 20);
    assert_eq!(lines[0], "line-04");
    assert_eq!(lines[18], "é".repeat(100));
    assert_eq!(lines[19], "runner bridge starting elapsed_ms=4");
    assert!(!text.contains("discarded-marker"));
}

fn diagnostic_count() -> u64 {
    UnreachableStep::ALL.iter().map(|step| count(*step)).sum()
}

#[tokio::test]
async fn retries_closed_handshakes_until_runner_answers_without_recording_unreachable() {
    let connector = HelloConnector::new(2, PROTOCOL_VERSION);
    let before = diagnostic_count();

    Channel::open_with_cause(&connector, Uuid::now_v7(), HandshakeContext::TEST)
        .await
        .unwrap();

    assert_eq!(connector.connects.load(Ordering::SeqCst), 3);
    assert_eq!(diagnostic_count(), before);
}

#[tokio::test(start_paused = true)]
async fn exhausted_closed_handshakes_record_one_unreachable_diagnostic() {
    let connector = HelloConnector::new(usize::MAX, PROTOCOL_VERSION);
    let before = diagnostic_count();
    let started = tokio::time::Instant::now();

    let result = Channel::open_with_cause(&connector, Uuid::now_v7(), HandshakeContext::TEST).await;
    let (reason, detail) = match result {
        Err(error) => error,
        Ok(_) => panic!("the closed runner unexpectedly completed its handshake"),
    };

    assert_eq!(reason, RefusalReason::Unreachable);
    assert!(detail.contains("no runner hello within 15s"));
    assert!(
        detail.contains("still waiting in hello_send")
            || detail.contains("still waiting in hello_recv")
    );
    assert_eq!(started.elapsed(), Duration::from_secs(15));
    assert_eq!(diagnostic_count() - before, 1);
}

#[tokio::test]
async fn version_mismatch_does_not_retry_the_handshake() {
    let connector = HelloConnector::new(0, PROTOCOL_VERSION + 1);

    let result = Channel::open_with_cause(&connector, Uuid::now_v7(), HandshakeContext::TEST).await;
    let (reason, _) = match result {
        Err(error) => error,
        Ok(_) => panic!("the mismatched runner unexpectedly completed its handshake"),
    };

    assert_eq!(reason, RefusalReason::RunnerVersionMismatch);
    assert_eq!(connector.connects.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn handshake_does_not_send_heartbeats_before_the_hello_reply() {
    let connector =
        HelloConnector::new(0, PROTOCOL_VERSION).with_reply_delay(Duration::from_millis(1500));

    Channel::open_with_cause(&connector, Uuid::now_v7(), HandshakeContext::TEST)
        .await
        .unwrap();
}
