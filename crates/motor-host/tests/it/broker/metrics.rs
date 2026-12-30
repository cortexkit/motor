use super::*;
use motor_host::{billing::Request, metrics::LatestSample};
use motor_lease::metrics::{Cpu, HostMetrics, Memory};
use std::{net::TcpListener, sync::mpsc, time::Duration};

const START_MS: u64 = NOW * 1000;
const HEARTBEAT_PATH: &str = "/v1/hosts/host/heartbeat";
const ACK: Option<(u16, &str)> = Some((200, r#"{"ignored":[],"closed_subjects":[]}"#));
const UNAVAILABLE: Option<(u16, &str)> = Some((503, r#"{"error":"unavailable"}"#));

pub(super) fn sample(at_ms: u64) -> HostMetrics {
    HostMetrics {
        at_ms,
        cpu: Some(Cpu {
            threads: 4,
            busy_pct: 12,
            load1: Some(1.5),
        }),
        mem: Some(Memory {
            total_mib: 8_192,
            avail_mib: 4_096,
        }),
        disks: vec![],
        tenants: vec![],
        runners: vec![],
        pressure: None,
    }
}

struct Exchange {
    runtime: Arc<Runtime>,
    saved: Arc<Mutex<Vec<Snapshot>>>,
    sender: Sender,
    latest: LatestSample,
    listener: TcpListener,
    auth: HostAuthenticator,
    clock: Arc<AtomicU64>,
    elapsed_ms: Arc<AtomicU64>,
    elapsed_override_ms: Option<u64>,
    counter: u64,
}

impl Exchange {
    fn new() -> Self {
        let journal = MemoryJournal::default();
        let saved = journal.0.clone();
        let mut host = Host::new(settings(), Snapshot::default(), Box::new(journal));
        host.start_billing(START_MS).unwrap();
        let counter = host.snapshot.counter;
        let runtime = Runtime::new("host".into(), host, Arc::new(NoVm));
        let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let mut auth = HostAuthenticator::default();
        auth.register("host".into(), key.verifying_key());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut sender = Sender::new(runtime.clone(), key).unwrap();
        sender.test_endpoint(format!("http://{}", listener.local_addr().unwrap()));
        let elapsed_ms = Arc::new(AtomicU64::new(0));
        let latest = sender.test_metrics(elapsed_ms.clone());
        let clock = manual_signing_clock(&mut sender, START_MS);
        Self {
            runtime,
            saved,
            sender,
            latest,
            listener,
            auth,
            clock,
            elapsed_ms,
            elapsed_override_ms: None,
            counter,
        }
    }

    fn set_clocks(&self, signing_ms: u64) {
        self.clock.store(signing_ms, Ordering::Relaxed);
        self.elapsed_ms.store(
            self.elapsed_override_ms.unwrap_or(signing_ms - START_MS),
            Ordering::Relaxed,
        );
    }

    fn send(
        &mut self,
        now_ms: u64,
        signing_ms: u64,
        path: &str,
        reply: Option<(u16, &'static str)>,
    ) -> Vec<u8> {
        self.set_clocks(signing_ms);
        let listener = self.listener.try_clone().unwrap();
        let (seen_tx, seen_rx) = mpsc::channel();
        let broker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = signed_request(&stream);
            if let Some((status, body)) = reply {
                write!(
                    stream,
                    "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            // With no reply the broker read the request but the connection was lost.
            drop(stream);
            seen_tx.send(request).unwrap();
        });
        let result = self.sender.send_next(now_ms);
        if reply.is_some() {
            result.unwrap();
        } else {
            assert!(result.is_err(), "broker dropped the reply");
        }
        let (actual_path, body, headers) = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        broker.join().unwrap();
        self.counter += 1;
        assert_eq!(
            self.runtime.host.lock().unwrap().snapshot.counter,
            self.counter
        );
        assert_eq!(actual_path, path);
        assert_eq!(headers.host, "host");
        assert_eq!(headers.counter, self.counter);
        assert_eq!(headers.timestamp, signing_ms);
        self.auth
            .verify("POST", &actual_path, &body, &headers, signing_ms)
            .unwrap();
        body
    }

    fn idle(&mut self, now_ms: u64, signing_ms: u64) {
        self.set_clocks(signing_ms);
        self.sender.send_next(now_ms).unwrap();
        assert_eq!(
            self.runtime.host.lock().unwrap().snapshot.counter,
            self.counter
        );
        self.listener.set_nonblocking(true).unwrap();
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        self.listener.set_nonblocking(false).unwrap();
    }

    fn queued(&self, path: &str) -> Request {
        self.runtime
            .host
            .lock()
            .unwrap()
            .snapshot
            .outbox
            .iter()
            .find(|request| request.path == path)
            .unwrap()
            .clone()
    }

    fn heartbeat(
        &mut self,
        now_ms: u64,
        signing_ms: u64,
        sample_ms: Option<u64>,
        reply: Option<(u16, &'static str)>,
    ) {
        let original = self.queued(HEARTBEAT_PATH);
        let body = self.send(now_ms, signing_ms, HEARTBEAT_PATH, reply);
        if sample_ms.is_none() {
            assert_eq!(body, original.body, "unchanged heartbeat bytes");
        }
        let mut body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body.as_object_mut().unwrap().remove("metrics"),
            sample_ms.map(|at_ms| json!({
                "at_ms": at_ms,
                "cpu": {"threads": 4, "busy_pct": 12, "load1": 1.5},
                "mem": {"total_mib": 8_192, "avail_mib": 4_096},
                "disks": [], "tenants": [], "runners": []
            })),
            "signed heartbeat metrics"
        );
        assert_eq!(
            body,
            serde_json::from_slice::<Value>(&original.body).unwrap()
        );
    }

    fn assert_metrics_never_stored(&self) {
        let saved = self.saved.lock().unwrap();
        assert!(!saved.is_empty());
        for snapshot in &*saved {
            for request in snapshot
                .outbox
                .iter()
                .chain(&snapshot.expired_outbox)
                .chain(&snapshot.rejected_outbox)
            {
                assert!(!request.path.ends_with("/metrics"));
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert!(body.get("metrics").is_none());
            }
        }
    }
}

#[test]
fn signed_heartbeats_attach_only_the_latest_sample_at_the_minute_boundaries() {
    let ms = START_MS;
    let mut exchange = Exchange::new();
    exchange.latest.publish(sample(ms + 59_998));
    queue_heartbeat(&exchange.runtime, ms + 1);
    exchange.heartbeat(ms + 1, ms + 59_999, None, ACK);

    exchange.latest.publish(sample(ms + 59_999));
    // Nothing goes out without a due heartbeat, even with an eligible sample.
    exchange.idle(ms + 2, ms + 60_000);
    queue_heartbeat(&exchange.runtime, ms + 2);
    exchange.heartbeat(ms + 2, ms + 60_000, Some(ms + 59_999), ACK);

    exchange.latest.publish(sample(ms + 119_998));
    queue_heartbeat(&exchange.runtime, ms + 3);
    exchange.heartbeat(ms + 3, ms + 119_999, None, ACK);
    queue_heartbeat(&exchange.runtime, ms + 4);
    exchange.heartbeat(ms + 4, ms + 120_000, Some(ms + 119_998), ACK);

    queue_heartbeat(&exchange.runtime, ms + 5);
    exchange.heartbeat(ms + 5, ms + 180_000, None, ACK);
    assert!(exchange
        .runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .outbox
        .is_empty());
    exchange.assert_metrics_never_stored();
}

#[test]
fn clock_jumps_cannot_shorten_the_metrics_interval_or_stop_heartbeats() {
    let ms = START_MS;
    let mut exchange = Exchange::new();
    exchange.latest.publish(sample(ms + 120_000));

    // The signing clock jumps ahead, then a full minute elapses since startup.
    exchange.elapsed_override_ms = Some(59_999);
    queue_heartbeat(&exchange.runtime, ms + 59_999);
    exchange.heartbeat(ms + 59_999, ms + 120_000, None, ACK);
    exchange.elapsed_override_ms = Some(60_000);
    queue_heartbeat(&exchange.runtime, ms + 60_000);
    exchange.heartbeat(ms + 60_000, ms + 120_001, Some(ms + 120_000), ACK);

    exchange.latest.publish(sample(ms + 120_002));
    exchange.elapsed_override_ms = Some(119_999);
    queue_heartbeat(&exchange.runtime, ms + 119_999);
    exchange.heartbeat(ms + 119_999, ms + 240_001, None, ACK);

    // Enough monotonic time has passed, but the signing clock has gone back.
    exchange.elapsed_override_ms = Some(120_000);
    queue_heartbeat(&exchange.runtime, ms + 120_000);
    exchange.heartbeat(ms + 120_000, ms + 119_999, None, ACK);
    queue_heartbeat(&exchange.runtime, ms + 120_001);
    exchange.heartbeat(ms + 120_001, ms + 180_000, None, ACK);
    queue_heartbeat(&exchange.runtime, ms + 120_002);
    exchange.heartbeat(ms + 120_002, ms + 180_001, Some(ms + 120_002), ACK);
}

#[test]
fn losing_the_reply_does_not_resend_metrics_or_bypass_heartbeat_backoff() {
    let ms = START_MS;
    let mut exchange = Exchange::new();
    exchange.latest.publish(sample(ms + 60_000));
    queue_heartbeat(&exchange.runtime, ms + 60_000);
    let original = exchange.queued(HEARTBEAT_PATH);
    exchange.heartbeat(ms + 60_000, ms + 60_000, Some(ms + 60_000), None);
    assert_eq!(exchange.queued(HEARTBEAT_PATH).body, original.body);

    exchange.latest.publish(sample(ms + 74_999));
    exchange.idle(ms + 74_999, ms + 74_999);
    exchange.heartbeat(ms + 75_000, ms + 75_000, None, UNAVAILABLE);
    exchange.heartbeat(ms + 105_000, ms + 105_000, None, UNAVAILABLE);
    exchange.latest.publish(sample(ms + 165_000));
    exchange.heartbeat(ms + 165_000, ms + 165_000, Some(ms + 165_000), ACK);

    exchange.latest.publish(sample(ms + 180_000));
    queue_heartbeat(&exchange.runtime, ms + 180_000);
    // The late retry started a new interval; missed minutes aren't made up.
    exchange.heartbeat(ms + 180_000, ms + 180_000, None, ACK);
    let host = exchange.runtime.host.lock().unwrap();
    assert!(host.snapshot.outbox.is_empty());
    assert!(host.snapshot.expired_outbox.is_empty());
    assert!(host.snapshot.rejected_outbox.is_empty());
    exchange.assert_metrics_never_stored();
}

#[test]
fn attachments_preserve_usage_fairness_and_continue_at_maximum_usage_backoff() {
    let ms = START_MS;
    let mut exchange = Exchange::new();
    let usage_path = "/v1/hosts/host/usage";
    {
        let mut host = exchange.runtime.host.lock().unwrap();
        started(&mut host, JOB, 1);
        end(&mut host, JOB, 3, ms + 18_000, terminal(JOB, "exit"));
        host.terminal_delivered(JOB, ms + 18_000).unwrap();
    }
    let usage = exchange.queued(usage_path);
    queue_heartbeat(&exchange.runtime, ms + 18_000);
    exchange.heartbeat(ms + 18_000, ms + 18_000, None, ACK);

    exchange.latest.publish(sample(ms + 60_000));
    queue_heartbeat(&exchange.runtime, ms + 60_000);
    assert_eq!(
        exchange.send(ms + 60_000, ms + 60_000, usage_path, UNAVAILABLE),
        usage.body
    );
    exchange.heartbeat(ms + 60_000, ms + 60_000, Some(ms + 60_000), ACK);
    for offset in [75_000, 105_000, 165_000] {
        assert_eq!(
            exchange.send(ms + offset, ms + offset, usage_path, UNAVAILABLE),
            usage.body
        );
    }
    // Four refusals leave the usage report queued for the maximum 120 seconds.
    exchange.latest.publish(sample(ms + 225_000));
    exchange.idle(ms + 225_000, ms + 225_000);
    queue_heartbeat(&exchange.runtime, ms + 225_000);
    exchange.heartbeat(ms + 225_000, ms + 225_000, Some(ms + 225_000), ACK);
    exchange.idle(ms + 284_999, ms + 284_999);
    assert_eq!(
        exchange.send(ms + 285_000, ms + 285_000, usage_path, UNAVAILABLE),
        usage.body
    );
    let host = exchange.runtime.host.lock().unwrap();
    assert_eq!(host.snapshot.outbox.len(), 1);
    assert_eq!(host.snapshot.outbox[0].job.as_deref(), Some(JOB));
    exchange.assert_metrics_never_stored();
}

#[test]
fn invalid_or_stale_metrics_leave_the_original_heartbeat_eligible_to_send() {
    let ms = START_MS;
    let mut exchange = Exchange::new();
    let mut invalid = sample(ms + 60_000);
    invalid.cpu = None;
    exchange.latest.publish(invalid);
    queue_heartbeat(&exchange.runtime, ms + 60_000);
    exchange.heartbeat(ms + 60_000, ms + 60_000, None, ACK);

    exchange.latest.publish(sample(ms + 60_000));
    queue_heartbeat(&exchange.runtime, ms + 360_000);
    // The sample was exactly five minutes old when the heartbeat was queued.
    exchange.heartbeat(ms + 360_000, ms + 360_001, None, ACK);

    exchange.latest.publish(sample(ms + 360_002));
    queue_heartbeat(&exchange.runtime, ms + 360_002);
    exchange.heartbeat(ms + 360_002, ms + 360_002, Some(ms + 360_002), ACK);
    exchange.assert_metrics_never_stored();
}
