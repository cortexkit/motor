use super::billing::{end, started, terminal};
use super::*;
use anyhow::{bail, Result};
use motor_host::{broker::Sender, helper::Control, server::Runtime};
use motor_lease::{HostAuthenticator, HostHeaders};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};

struct NoVm;
impl Control for NoVm {
    fn host_available_mib(&self) -> anyhow::Result<u64> {
        Ok(100_000)
    }
    fn online_cpus(&self) -> anyhow::Result<u32> {
        Ok(4)
    }
    fn adopt(&self, _: &str) -> Result<bool> {
        Ok(true)
    }
    fn wake(&self, _: &str, _: Option<u64>) -> Result<u64> {
        bail!("unexpected wake")
    }
    fn quota(&self, _: &str, _: u32) -> Result<()> {
        Ok(())
    }
    fn relay(&self, _: &str, _: u32) -> Result<std::os::unix::net::UnixStream> {
        bail!("unexpected relay")
    }
    fn admin(&self, _: &str, _: &Value) -> Result<Value> {
        bail!("unexpected admin")
    }
    fn suspend(&self, _: &str) -> Result<()> {
        bail!("unexpected suspend")
    }
    fn available_bytes(&self) -> Result<u64> {
        Ok(u64::MAX)
    }
}

#[derive(Default)]
struct PerJobHost {
    adopts: std::sync::atomic::AtomicUsize,
}
impl Control for PerJobHost {
    fn job_vm_headroom_mib(&self) -> Result<u64> {
        Ok(10_000)
    }
    fn host_available_mib(&self) -> Result<u64> {
        NoVm.host_available_mib()
    }
    fn online_cpus(&self) -> Result<u32> {
        NoVm.online_cpus()
    }
    fn capacity(&self) -> Result<motor_host::capacity::Capacity> {
        Ok(motor_host::capacity::Capacity {
            windows_vm_bytes: 0,
            host_reserve_bytes: 0,
            jobs_min_bytes: 1,
            storage_margin_bytes: 0,
            growth_allowance_bytes: 0,
            tenant_memory_reserve_bytes: 0,
        })
    }
    fn adopt(&self, _: &str) -> Result<bool> {
        self.adopts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(false)
    }
    fn wake(&self, t: &str, memory: Option<u64>) -> Result<u64> {
        NoVm.wake(t, memory)
    }
    fn quota(&self, t: &str, vcpus: u32) -> Result<()> {
        NoVm.quota(t, vcpus)
    }
    fn relay(&self, t: &str, port: u32) -> Result<std::os::unix::net::UnixStream> {
        NoVm.relay(t, port)
    }
    fn admin(&self, t: &str, request: &Value) -> Result<Value> {
        NoVm.admin(t, request)
    }
    fn suspend(&self, t: &str) -> Result<()> {
        NoVm.suspend(t)
    }
    fn available_bytes(&self) -> Result<u64> {
        NoVm.available_bytes()
    }
}

#[test]
fn per_job_heartbeats_use_the_step_sample_time_without_five_second_capacity_flaps() {
    let mut h = host();
    h.settings = host_settings()[1].clone();
    h.enforce_storage();
    let control = Arc::new(PerJobHost::default());
    let runtime = Runtime::new("host".into(), h, control.clone());
    let now = motor_host::server::unix_ms().saturating_sub(100);
    let mut heartbeats = motor_host::broker::Heartbeats::new(runtime.clone());
    heartbeats.step(now).unwrap();
    {
        let host = runtime.host.lock().unwrap();
        assert!(host.fresh_host_resources(now).is_some());
        let body: Value =
            serde_json::from_slice(&host.snapshot.outbox.last().unwrap().body).unwrap();
        assert_eq!(body["free_vcpus"], 4);
    }
    heartbeats.step(now + 5_000).unwrap();
    assert_eq!(
        runtime
            .host
            .lock()
            .unwrap()
            .snapshot
            .outbox
            .last()
            .unwrap()
            .created_ms,
        now
    );
    heartbeats.step(now + 15_000).unwrap();
    assert_eq!(
        runtime
            .host
            .lock()
            .unwrap()
            .snapshot
            .outbox
            .last()
            .unwrap()
            .created_ms,
        now + 15_000
    );
    assert_eq!(control.adopts.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn heartbeat_step_publishes_terminal_disk_idle_and_expiry_while_attached() {
    let mut h = host();
    h.settings = host_settings()[1].clone();
    h.enforce_storage();
    let runtime = Runtime::new("host".into(), h, Arc::new(PerJobHost::default()));
    let now = NOW * 1000;
    let mut heartbeats = motor_host::broker::Heartbeats::new(runtime.clone());
    heartbeats.step(now).unwrap();
    let id = {
        let mut h = runtime.host.lock().unwrap();
        let mut c = claims(JOB);
        c.mem_mib = 100;
        c.placement.vm = None;
        h.claim(c, now).unwrap();
        h.begin_job_boot_at(JOB, now).unwrap().unwrap().disk_id
    };
    heartbeats.step(now + 1).unwrap();
    let published = || {
        let h = runtime.host.lock().unwrap();
        let request = h
            .snapshot
            .outbox
            .iter()
            .find(|r| r.path.ends_with("/heartbeat"))
            .unwrap();
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let warm = body["warm"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["vm"] == id)
            .unwrap();
        (request.created_ms, warm["busy"].as_bool().unwrap_or(false))
    };
    assert_eq!(published(), (now + 1, true));
    runtime
        .host
        .lock()
        .unwrap()
        .receive_terminal(JOB, terminal(JOB, "exit"), now + 250)
        .unwrap();
    heartbeats.step(now + 250).unwrap();
    assert_eq!(published(), (now + 250, false));
    heartbeats.step(now + 500).unwrap();
    assert_eq!(published(), (now + 250, false));

    // Refresh the periodic heartbeat just before expiry, so expiry itself must
    // publish through the lifecycle-change path, not the fifteen-second timer.
    tokio::time::advance(std::time::Duration::from_millis(59_999)).await;
    heartbeats.step(now + 60_249).unwrap();
    assert_eq!(published(), (now + 60_249, false));
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    heartbeats.step(now + 60_250).unwrap();
    assert_eq!(published(), (now + 60_250, true));
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.per_job.disks[&id]
            .attached_job
            .as_deref(),
        Some(JOB)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn per_job_metrics_omit_retained_stopped_shared_tenants() {
    let mut h = host();
    assert!(!h.tenants.is_empty());
    h.settings = host_settings()[1].clone();
    let runtime = Runtime::new("host".into(), h, Arc::new(PerJobHost::default()));
    let sample = motor_host::metrics::Sampler::default()
        .sample(&runtime, std::path::Path::new("/"), NOW * 1000)
        .unwrap();
    assert!(sample.tenants.is_empty());
    assert!(sample.runners.is_empty());
}

fn metrics_request(ms: u64) -> motor_host::billing::Request {
    let vector: Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/host-metrics.json"
    ))
    .unwrap();
    motor_host::billing::Request {
        path: "/v1/hosts/host/metrics".into(),
        body: vector["cases"][0]["request"]["body"]
            .as_str()
            .unwrap()
            .as_bytes()
            .to_vec(),
        job: None,
        created_ms: ms,
    }
}

fn queue_heartbeat(runtime: &Runtime, ms: u64) {
    let mut host = runtime.host.lock().unwrap();
    let heartbeat = host.heartbeat(ms, 0, true);
    host.queue_heartbeat("host", &heartbeat, ms).unwrap();
}

#[test]
fn bounded_drain_changes_publish_without_waiting_for_the_heartbeat_interval() {
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime
        .host
        .lock()
        .unwrap()
        .claim(claims(JOB), NOW * 1000)
        .unwrap();
    let mut publisher = motor_host::broker::Heartbeats::new(runtime.clone());
    publisher.step(NOW * 1000).unwrap();
    runtime
        .host
        .lock()
        .unwrap()
        .begin_bounded_drain(NOW * 1000)
        .unwrap();
    publisher.step(NOW * 1000 + 1).unwrap();
    {
        let host = runtime.host.lock().unwrap();
        let request = host.snapshot.outbox.last().unwrap();
        assert_eq!(request.created_ms, NOW * 1000 + 1);
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["accept_until_ms"], NOW * 1000 + 30_000);
        assert!(body.get("draining").is_none());
    }
    runtime.host.lock().unwrap().cancel_bounded_drain().unwrap();
    publisher.step(NOW * 1000 + 2).unwrap();
    let host = runtime.host.lock().unwrap();
    let request = host.snapshot.outbox.last().unwrap();
    assert_eq!(request.created_ms, NOW * 1000 + 2);
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert!(body.get("accept_until_ms").is_none());
}

#[test]
fn host_drain_changes_publish_without_waiting_for_the_heartbeat_interval() {
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    let mut publisher = motor_host::broker::Heartbeats::new(runtime.clone());
    publisher.step(NOW * 1000).unwrap();
    for (offset, op, expected) in [(1, "drain_host", true), (2, "undrain_host", false)] {
        runtime.host_admin(&json!({"op":op})).unwrap();
        publisher.step(NOW * 1000 + offset).unwrap();
        let host = runtime.host.lock().unwrap();
        let request = host.snapshot.outbox.last().unwrap();
        assert_eq!(request.created_ms, NOW * 1000 + offset);
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["draining"].as_bool().unwrap_or(false), expected);
        assert_eq!(body.get("draining").is_some(), expected);
    }
}

#[test]
fn host_drain_echo_parses_pinned_replies_and_records_receipt_time() {
    let vector: Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/host-draining.json"
    ))
    .unwrap();
    // Only host-a's full-drain exchanges, without warm workspaces or an
    // accept_until_ms deadline, drive the echo sequence.
    let replies: Vec<String> = vector["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|exchange| {
            exchange["request"]["body"]["warm"] == json!([])
                && exchange["request"]["body"].get("accept_until_ms").is_none()
                && exchange["request"]["pathname"] == "/v1/hosts/host-a/heartbeat"
        })
        .map(|exchange| exchange["reply"]["body_bytes"].as_str().unwrap().to_owned())
        .chain([
            r#"{"ignored":[],"closed_subjects":[],"draining":false}"#.into(),
            r#"{"ignored":[],"closed_subjects":[],"draining":"true"}"#.into(),
            r#"{"error":"unavailable"}"#.into(),
        ])
        .collect();
    assert_eq!(
        replies.len(),
        7,
        "full-drain replies and the three local cases"
    );
    let dir = scratch();
    let runtime = Runtime::new("host".into(), disk_host(dir.path()), Arc::new(NoVm));
    runtime.host_admin(&json!({"op":"drain_host"})).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint(format!("http://{}", listener.local_addr().unwrap()));
    let broker = std::thread::spawn(move || {
        for (index, reply) in replies.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, _, _) = signed_request(&stream);
            assert!(path.ends_with("/heartbeat"));
            let status = if index == 6 { 503 } else { 200 };
            write!(
                stream,
                "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    let mut last_reply = Value::Null;
    for (index, expected) in [true, false, true, false, false, false, false]
        .into_iter()
        .enumerate()
    {
        let ms = NOW * 1000 + index as u64 * 10_000;
        queue_heartbeat(&runtime, ms);
        let before = motor_host::server::unix_ms();
        sender.send_next(ms).unwrap();
        let after = motor_host::server::unix_ms();
        let status = runtime.host_admin(&json!({"op":"host_status"})).unwrap();
        assert_eq!(status["draining"], true);
        assert_eq!(status["broker_draining"], expected);
        if index < 5 {
            let received = status["broker_heartbeat_at_ms"].as_u64().unwrap();
            assert!((before..=after).contains(&received));
            last_reply = status["broker_heartbeat_at_ms"].clone();
        } else {
            assert_eq!(status["broker_heartbeat_at_ms"], last_reply);
        }
    }
    broker.join().unwrap();
    let restarted = Runtime::new("host".into(), disk_host(dir.path()), Arc::new(NoVm));
    let status = restarted.host_admin(&json!({"op":"host_status"})).unwrap();
    assert_eq!(status["draining"], true);
    // A fresh process must obtain its own acknowledgement before switching.
    assert_eq!(status["broker_heartbeat_at_ms"], Value::Null);
}

fn signed_request(stream: &std::net::TcpStream) -> (String, Vec<u8>, HostHeaders) {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.trim().split_once(':').unwrap();
        headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
    }
    let mut body = vec![0; headers["content-length"].parse::<usize>().unwrap()];
    reader.read_exact(&mut body).unwrap();
    (
        path,
        body,
        HostHeaders {
            host: headers["ck-host"].clone(),
            timestamp: headers["ck-timestamp"].parse().unwrap(),
            counter: headers["ck-counter"].parse().unwrap(),
            signature: headers["ck-signature"].clone(),
        },
    )
}

#[test]
fn send_next_signs_with_the_clock_sampled_under_the_host_lock() {
    let ms = NOW * 1000;
    let signing_ms = ms + 90_000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    queue_heartbeat(&runtime, ms);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let public = key.verifying_key();
    let mut sender = Sender::new(runtime.clone(), key).unwrap();
    sender.test_endpoint(format!("http://{}", listener.local_addr().unwrap()));
    sender.signing_clock = Some(Box::new(move || {
        assert!(
            runtime.host.try_lock().is_err(),
            "sample after locking host"
        );
        signing_ms
    }));
    let broker = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (path, body, headers) = signed_request(&stream);
        let reply = r#"{"ignored":[]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        let mut auth = HostAuthenticator::default();
        auth.register("host".into(), public);
        assert_eq!(headers.timestamp, signing_ms);
        auth.verify("POST", &path, &body, &headers, signing_ms)
            .unwrap();
    });
    sender.send_next(ms).unwrap();
    broker.join().unwrap();
}

fn manual_signing_clock(sender: &mut Sender, ms: u64) -> Arc<AtomicU64> {
    let time = Arc::new(AtomicU64::new(ms));
    let clock = time.clone();
    sender.signing_clock = Some(Box::new(move || clock.load(Ordering::Relaxed)));
    time
}

#[test]
fn metrics_yield_to_heartbeat_and_usage_and_share_counters_in_send_order() {
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    let initial = runtime.host.lock().unwrap().snapshot.counter;
    let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let public = key.verifying_key();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut sender = Sender::new(runtime.clone(), key).unwrap();
    sender.test_endpoint(format!("http://{}", listener.local_addr().unwrap()));
    manual_signing_clock(&mut sender, ms);
    let tx = sender.test_metrics();
    let broker = std::thread::spawn(move || {
        let mut auth = HostAuthenticator::default();
        auth.register("host".into(), public);
        for (index, route) in ["heartbeat", "metrics", "usage", "heartbeat"]
            .iter()
            .enumerate()
        {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, body, headers) = signed_request(&stream);
            assert!(path.ends_with(route), "{path}");
            assert_eq!(headers.counter, initial + index as u64 + 1);
            auth.verify("POST", &path, &body, &headers, ms).unwrap();
            let (status, reply) = match *route {
                "metrics" => (204, String::new()),
                "usage" => (
                    200,
                    json!({"job_id":JOB,"settled_vcpu_ms":18000,"released_vcpu_ms":12000})
                        .to_string(),
                ),
                _ => (200, json!({"ignored":[],"closed_subjects":[]}).to_string()),
            };
            write!(
                stream,
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    tx.send(metrics_request(ms)).unwrap();
    queue_heartbeat(&runtime, ms);
    sender.send_next(ms).unwrap();
    assert!(sender.send_next(ms).is_ok());
    assert_eq!(runtime.host.lock().unwrap().snapshot.counter, initial + 1);
    tx.send(metrics_request(ms)).unwrap();
    sender.send_next(ms).unwrap();
    {
        let mut host = runtime.host.lock().unwrap();
        started(&mut host, JOB, 1);
        end(&mut host, JOB, 3, ms + 18_000, terminal(JOB, "exit"));
        host.terminal_delivered(JOB, ms + 18_000).unwrap();
    }
    tx.send(metrics_request(ms)).unwrap();
    queue_heartbeat(&runtime, ms + 18_000);
    sender.send_next(ms + 18_000).unwrap();
    sender.send_next(ms + 18_000).unwrap();
    broker.join().unwrap();
    assert_eq!(runtime.host.lock().unwrap().snapshot.counter, initial + 4);
    assert!(runtime.host.lock().unwrap().snapshot.outbox.is_empty());
}

#[test]
fn metrics_arrive_while_the_broker_refuses_a_usage_report() {
    let ms = NOW * 1000 + 18_000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    {
        let mut host = runtime.host.lock().unwrap();
        host.start_billing(NOW * 1000).unwrap();
        started(&mut host, JOB, 1);
        end(&mut host, JOB, 3, ms, terminal(JOB, "exit"));
        host.terminal_delivered(JOB, ms).unwrap();
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint(format!("http://{}", listener.local_addr().unwrap()));
    manual_signing_clock(&mut sender, ms);
    let tx = sender.test_metrics();
    let broker = std::thread::spawn(move || {
        let mut counter = 0;
        for route in ["heartbeat", "usage", "metrics", "heartbeat", "usage"] {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, _, headers) = signed_request(&stream);
            assert!(path.ends_with(route), "expected {route}, got {path}");
            assert!(headers.counter > counter);
            counter = headers.counter;
            let (status, reply) = match route {
                "metrics" => (204, ""),
                "usage" => (503, r#"{"error":"unavailable"}"#),
                _ => (200, r#"{"ignored":[],"closed_subjects":[]}"#),
            };
            write!(
                stream,
                "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    queue_heartbeat(&runtime, ms);
    sender.send_next(ms).unwrap();
    sender.send_next(ms).unwrap();
    // The refused report stays queued, but its next attempt is not due.
    tx.send(metrics_request(ms)).unwrap();
    sender.send_next(ms + 1_000).unwrap();
    // A waiting heartbeat and a report that is due still go first.
    queue_heartbeat(&runtime, ms + 2_000);
    tx.send(metrics_request(ms + 2_000)).unwrap();
    sender.send_next(ms + 2_000).unwrap();
    tx.send(metrics_request(ms + 15_000)).unwrap();
    sender.send_next(ms + 15_000).unwrap();
    broker.join().unwrap();
    let host = runtime.host.lock().unwrap();
    assert_eq!(host.snapshot.outbox.len(), 1);
    assert_eq!(host.snapshot.outbox[0].job.as_deref(), Some(JOB));
}

#[test]
fn metrics_timeout_is_dropped_and_heartbeat_publication_does_not_wait() {
    use std::time::{Duration, Instant};
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint(format!("http://{}", listener.local_addr().unwrap()));
    let tx = sender.test_metrics();
    tx.send(metrics_request(ms)).unwrap();
    let (seen_tx, seen_rx) = std::sync::mpsc::channel();
    let broker = std::thread::spawn(move || {
        let (stalled, _) = listener.accept().unwrap();
        let (path, _, metrics) = signed_request(&stalled);
        assert!(path.ends_with("/metrics"));
        seen_tx.send(()).unwrap();
        let (mut heartbeat, _) = listener.accept().unwrap();
        let (path, _, headers) = signed_request(&heartbeat);
        assert!(path.ends_with("/heartbeat"));
        assert!(headers.counter > metrics.counter);
        write!(
            heartbeat,
            "HTTP/1.1 200 OK\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{{\"ignored\":[]}}"
        )
        .unwrap();
        drop(stalled);
    });
    let worker = std::thread::spawn(move || {
        let start = Instant::now();
        sender.send_next(ms).unwrap();
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert!(start.elapsed() < Duration::from_secs(5));
        sender.send_next(ms + 1).unwrap();
    });
    seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Publishing takes only the host-state lock, not the blocked HTTP transport.
    queue_heartbeat(&runtime, ms + 1);
    assert_eq!(runtime.host.lock().unwrap().snapshot.last_alive, ms + 1);
    worker.join().unwrap();
    broker.join().unwrap();
    let host = runtime.host.lock().unwrap();
    assert!(host.snapshot.outbox.is_empty());
    assert!(host.snapshot.expired_outbox.is_empty());
    assert!(host.snapshot.rejected_outbox.is_empty());
}

#[test]
fn metrics_sample_reports_real_host_counters_and_safe_recovery_latch() {
    use motor_lease::metrics::TenantState;
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    let mut sampler = motor_host::metrics::Sampler::default();
    let first = sampler
        .sample(&runtime, std::path::Path::new("/"), ms)
        .unwrap();
    assert!(first.cpu.as_ref().unwrap().threads > 0);
    let mem = first.mem.as_ref().unwrap();
    assert!(mem.total_mib > 0);
    assert!(mem.avail_mib <= mem.total_mib);
    assert_eq!(first.disks[0].mount, "/");
    assert!(first.disks[0].total_gib > 0);
    assert_eq!(first.tenants[0].state, TenantState::Stopped);
    assert_eq!(first.tenants[0].slots_total, 2);
    for (at, step) in [(ms, "xfs_check"), (ms + 1000, "secret /tenant/job-output")] {
        runtime.host.lock().unwrap().recovery_timed_out(
            "tenant",
            motor_host::helper::RecoveryTimeout {
                step: step.into(),
                elapsed_ms: 500,
            },
            at,
        );
    }
    let sample = sampler
        .sample(&runtime, std::path::Path::new("/"), ms + 1000)
        .unwrap();
    let tenant = &sample.tenants[0];
    assert_eq!(tenant.state, TenantState::Recovering);
    assert_eq!(tenant.recovery.as_ref().unwrap().since_ms, ms - 500);
    assert_eq!(tenant.recovery.as_ref().unwrap().attempts, 2);
    assert_eq!(tenant.recovery.as_ref().unwrap().step, "unknown");
    assert_eq!(tenant.detail.as_deref(), Some("tenant_recovery_stuck"));
    let bytes = sample.encode(ms + 1000).unwrap();
    assert!(!String::from_utf8(bytes).unwrap().contains("secret"));
    runtime
        .host
        .lock()
        .unwrap()
        .clear_recovery_timeouts("tenant");
    let sample = sampler
        .sample(&runtime, std::path::Path::new("/"), ms + 1001)
        .unwrap();
    assert!(sample.tenants[0].recovery.is_none());
    assert_eq!(
        sample.tenants[0].detail.as_deref(),
        Some("tenant_recovery_stuck")
    );
}

struct DiskGuest(Mutex<Value>, std::sync::atomic::AtomicUsize);
impl DiskGuest {
    fn new(health: Value) -> Self {
        Self(Mutex::new(health), std::sync::atomic::AtomicUsize::new(0))
    }
}
impl Control for DiskGuest {
    fn host_available_mib(&self) -> anyhow::Result<u64> {
        Ok(100_000)
    }
    fn online_cpus(&self) -> anyhow::Result<u32> {
        Ok(4)
    }
    fn adopt(&self, tenant: &str) -> Result<bool> {
        NoVm.adopt(tenant)
    }
    fn wake(&self, tenant: &str, generation: Option<u64>) -> Result<u64> {
        NoVm.wake(tenant, generation)
    }
    fn quota(&self, tenant: &str, vcpus: u32) -> Result<()> {
        NoVm.quota(tenant, vcpus)
    }
    fn relay(&self, tenant: &str, port: u32) -> Result<std::os::unix::net::UnixStream> {
        NoVm.relay(tenant, port)
    }
    fn admin(&self, _: &str, _: &Value) -> Result<Value> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.0.lock().unwrap().clone())
    }
    fn suspend(&self, tenant: &str) -> Result<()> {
        NoVm.suspend(tenant)
    }
    fn available_bytes(&self) -> Result<u64> {
        NoVm.available_bytes()
    }
    fn disk_quota_bytes(&self, _: &str) -> Result<u64> {
        Ok(50 * (1 << 30) + 400)
    }
}

#[test]
fn hostile_guest_disk_is_clamped_in_push_and_cannot_change_admission() {
    let ms = NOW * 1000;
    let control = Arc::new(DiskGuest::new(json!({"ok":true,"health":{}})));
    let mut h = host();
    h.guest_ready("tenant", 1).unwrap();
    let before = serde_json::to_value(&h.snapshot).unwrap();
    let runtime = Runtime::new("host".into(), h, control.clone());
    let mut sampler = motor_host::metrics::Sampler::default();
    for (free, total, expected) in [
        (u64::MAX, u64::MAX, (50, 50)),
        (u64::MAX, 1 << 30, (1, 1)),
        (10 * (1 << 30) + 17, 52 * (1 << 30), (10, 50)),
        (0, 0, (0, 0)),
    ] {
        *control.0.lock().unwrap() = json!({"ok":true,"health":{"guest_disk":{
            "free_bytes":free,"total_bytes":total,"age_ms":0}}});
        let sample = sampler
            .sample(&runtime, std::path::Path::new("/"), ms)
            .unwrap();
        let push: Value = serde_json::from_slice(&sample.encode(ms).unwrap()).unwrap();
        assert_eq!(push["tenants"][0]["disk_free_gib"], expected.0);
        assert_eq!(push["tenants"][0]["disk_total_gib"], expected.1);
        let h = runtime.host.lock().unwrap();
        assert_eq!(serde_json::to_value(&h.snapshot).unwrap(), before);
        assert!(!h.storage_refusing());
        assert_eq!(h.quota("tenant", ms), 1);
    }
    let mut h = runtime.host.lock().unwrap();
    assert!(matches!(
        h.claim(claims(JOB), ms).unwrap().1,
        motor_host::state::Admission::Ready
    ));
    let mut oversized = claims(JOB2);
    oversized.vcpus = 3;
    assert!(h.claim(oversized, ms).is_err());
    h.guest_unready("tenant");
    drop(h);
    let sample = sampler
        .sample(&runtime, std::path::Path::new("/"), ms)
        .unwrap();
    assert!(sample.tenants[0].disk_free_gib.is_none());
    assert!(sample.tenants[0].disk_total_gib.is_none());
}

#[test]
fn tenant_disk_heartbeat_reuses_status_probe_and_clamps_guest_figures() {
    let ms = NOW * 1000;
    for (free, total, expected) in [
        (u64::MAX, u64::MAX, Some((50, 50))),
        (u64::MAX, 1 << 30, Some((1, 1))),
        (10 * (1 << 30) + 17, 52 * (1 << 30) + 900, Some((10, 50))),
        (0, 0, None),
    ] {
        let control = Arc::new(DiskGuest::new(json!({"ok":true,"health":{"guest_disk":{
            "free_bytes":free,"total_bytes":total,"age_ms":0
        }}})));
        let mut h = host();
        h.guest_ready("tenant", 1).unwrap();
        let runtime = Runtime::new("host".into(), h, control.clone());
        let mut heartbeats = motor_host::broker::Heartbeats::new(runtime.clone());
        heartbeats.step(ms).unwrap();
        assert_eq!(control.1.load(std::sync::atomic::Ordering::Relaxed), 1);
        let heartbeat = runtime.host.lock().unwrap().heartbeat(ms, 0, true);
        let expected = expected
            .map(|(free, total)| motor_lease::TenantDisk {
                tenant: claims(JOB).sub,
                disk_free_gib: free,
                disk_total_gib: total,
            })
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(heartbeat.tenant_disk, expected);
        assert!(heartbeat.accept_until_ms.is_none());
        heartbeats.step(ms + 1).unwrap();
        assert_eq!(control.1.load(std::sync::atomic::Ordering::Relaxed), 1);
        runtime.host.lock().unwrap().guest_unready("tenant");
        assert!(runtime
            .host
            .lock()
            .unwrap()
            .heartbeat(ms, 0, true)
            .tenant_disk
            .is_empty());
    }
}

#[test]
fn tenant_disk_heartbeat_omits_samples_after_sixty_seconds() {
    let ms = NOW * 1000;
    for age_ms in [0, 45_000] {
        let control = Arc::new(DiskGuest::new(json!({"ok":true,"health":{"guest_disk":{
            "free_bytes": 10 * (1u64 << 30), "total_bytes": 50 * (1u64 << 30), "age_ms":age_ms
        }}})));
        let mut h = host();
        h.guest_ready("tenant", 1).unwrap();
        let runtime = Runtime::new("host".into(), h, control);
        motor_host::broker::Heartbeats::new(runtime.clone())
            .step(ms)
            .unwrap();
        let h = runtime.host.lock().unwrap();
        assert_eq!(
            h.heartbeat(ms + 60_000 - age_ms, 0, true).tenant_disk.len(),
            1
        );
        let stale = serde_json::to_value(h.heartbeat(ms + 61_000 - age_ms, 0, true)).unwrap();
        assert!(
            stale.get("tenant_disk").is_none(),
            "61-second-old sample: {stale}"
        );
    }
}

#[test]
fn tenant_disk_heartbeat_covers_more_than_eight_vms_and_caps_at_sixty_four_subjects() {
    let ms = NOW * 1000;
    let mut bindings = BTreeMap::new();
    for index in 0..65 {
        let mut binding = tenants().remove("vm").unwrap();
        binding.tenant = format!("tenant-{index}");
        binding.sub = format!("acct:{index:026}");
        bindings.insert(format!("vm-{index:02}"), binding);
    }
    let mut h = Host::new(
        bindings,
        Snapshot::default(),
        Box::<MemoryJournal>::default(),
    );
    for index in 0..65 {
        h.guest_ready(&format!("tenant-{index}"), 1).unwrap();
    }
    let control = Arc::new(DiskGuest::new(json!({"ok":true,"health":{"guest_disk":{
        "free_bytes":10 * (1u64 << 30),"total_bytes":50 * (1u64 << 30),"age_ms":0
    }}})));
    let runtime = Runtime::new("host".into(), h, control.clone());
    motor_host::broker::Heartbeats::new(runtime.clone())
        .step(ms)
        .unwrap();
    let heartbeat = runtime.host.lock().unwrap().heartbeat(ms, 0, true);
    assert_eq!(heartbeat.tenant_disk.len(), 64);
    let subjects = heartbeat
        .tenant_disk
        .iter()
        .map(|disk| disk.tenant.clone())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(subjects.len(), 64);
    assert_eq!(subjects.first().unwrap(), "acct:00000000000000000000000000");
    assert_eq!(subjects.last().unwrap(), "acct:00000000000000000000000063");
    assert_eq!(control.1.load(std::sync::atomic::Ordering::Relaxed), 65);
}

#[test]
fn tenant_disk_absent_or_stale_guest_report_preserves_original_heartbeat_bytes() {
    let ms = NOW * 1000;
    for health in [
        json!({}),
        json!({"guest_disk":{
            "free_bytes": 1u64 << 30, "total_bytes": 50 * (1u64 << 30), "age_ms":61_000
        }}),
    ] {
        let control = Arc::new(DiskGuest::new(json!({"ok":true,"health":health})));
        let mut h = host();
        h.guest_ready("tenant", 1).unwrap();
        let runtime = Runtime::new("host".into(), h, control);
        motor_host::broker::Heartbeats::new(runtime.clone())
            .step(ms)
            .unwrap();
        let h = runtime.host.lock().unwrap();
        assert_eq!(
            serde_json::to_string(&h.heartbeat(ms, 245760, true)).unwrap(),
            r#"{"free_vcpus":2,"free_mem_mib":245760,"queued":0,"warm":[],"running":[],"healthy":true}"#
        );
    }
}

#[test]
fn signed_sender_heartbeats_at_fifteen_seconds_and_on_change_and_resigns_unchanged_usage_after_lost_reply(
) {
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
    let public = key.verifying_key();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let host = runtime.clone();
    let worker = std::thread::spawn(move || {
        let mut auth = HostAuthenticator::default();
        auth.register("host".into(), public);
        let mut usage_body = None;
        let mut usage_counter = 0;
        let mut usage_timestamp = 0;
        let mut heartbeat_counters = Vec::new();
        for index in 0..6 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let mut headers = BTreeMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                let (key, value) = line.trim().split_once(':').unwrap();
                headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
            }
            let mut body = vec![0; headers["content-length"].parse::<usize>().unwrap()];
            reader.read_exact(&mut body).unwrap();
            let signed = HostHeaders {
                host: headers["ck-host"].clone(),
                timestamp: headers["ck-timestamp"].parse().unwrap(),
                counter: headers["ck-counter"].parse().unwrap(),
                signature: headers["ck-signature"].clone(),
            };
            auth.verify("POST", &path, &body, &signed, signed.timestamp)
                .unwrap();
            // A broker response may wait on network I/O without locking host state.
            assert!(host.host.try_lock().is_ok());
            let usage = path.ends_with("/usage");
            assert_eq!(usage, matches!(index, 3 | 5));
            if index == 3 {
                usage_body = Some(body);
                usage_counter = signed.counter;
                usage_timestamp = signed.timestamp;
                // The broker accepted the body, but its response is truncated.
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\n{{"
                )
                .unwrap();
                continue;
            }
            if index == 5 {
                assert_eq!(usage_body.as_ref().unwrap(), &body);
                assert!(signed.counter > usage_counter);
                assert!(signed.timestamp > usage_timestamp + 60_000);
            } else {
                heartbeat_counters.push(signed.counter);
                let hb: motor_lease::Heartbeat = serde_json::from_slice(&body).unwrap();
                if index == 2 {
                    assert_eq!(
                        (hb.running.len(), hb.running[0].state),
                        (1, motor_lease::JobState::Started)
                    );
                }
                if index == 4 {
                    assert!(hb.running.is_empty());
                    assert!(signed.counter > usage_counter);
                }
            }
            let reply = if usage {
                json!({"job_id":JOB,"settled_vcpu_ms":18000,"released_vcpu_ms":12000})
            } else {
                json!({"ignored":[]})
            }
            .to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",reply.len(),reply).unwrap();
        }
        assert_eq!(heartbeat_counters.len(), 4);
    });
    let mut sender = Sender::new(runtime.clone(), key).unwrap();
    sender.test_endpoint(endpoint);
    let signing_clock = manual_signing_clock(&mut sender, ms);
    sender.step(ms).unwrap();
    sender.step(ms + 14_999).unwrap();
    sender.step(ms + 15_000).unwrap();
    started(&mut runtime.host.lock().unwrap(), JOB, 1);
    sender.step(ms + 15_001).unwrap();
    {
        let mut h = runtime.host.lock().unwrap();
        end(&mut h, JOB, 3, ms + 18_000, terminal(JOB, "exit"));
        h.terminal_delivered(JOB, ms + 18_000).unwrap();
    }
    sender.step(ms + 18_000).unwrap();
    signing_clock.store(ms + 90_000, Ordering::Relaxed);
    sender.step(ms + 90_000).unwrap();
    sender.step(ms + 90_001).unwrap();
    worker.join().unwrap();
    assert!(runtime.host.lock().unwrap().snapshot.outbox.is_empty());
}

#[test]
fn heartbeat_publication_continues_while_a_broker_response_is_blocked() {
    use motor_host::broker::Heartbeats;
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    let mut publisher = Heartbeats::new(runtime.clone());
    publisher.step(ms).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let broker = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        reader.read_exact(&mut vec![0; length]).unwrap();
        ready_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let body = "{\"ignored\":[]}";
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    });
    let host = runtime.clone();
    let sender = std::thread::spawn(move || {
        let mut sender =
            Sender::new(host, ed25519_dalek::SigningKey::from_bytes(&[8; 32])).unwrap();
        sender.test_endpoint(endpoint);
        sender.send_next(ms).unwrap();
    });
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    publisher.step(ms + 15_000).unwrap();
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.last_alive,
        ms + 15_000
    );
    release_tx.send(()).unwrap();
    broker.join().unwrap();
    sender.join().unwrap();
}

/// One broker request: its route and the CK-Timestamp it was signed at.
fn read_request(stream: &std::net::TcpStream) -> (String, u64) {
    let (path, headers, _) = read_broker_request(stream);
    (path, headers["ck-timestamp"].parse().unwrap())
}

fn read_broker_request(
    stream: &std::net::TcpStream,
) -> (String, BTreeMap<String, String>, Vec<u8>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.trim().split_once(':').unwrap();
        headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
    }
    let mut body = vec![0; headers["content-length"].parse::<usize>().unwrap()];
    reader.read_exact(&mut body).unwrap();
    (path, headers, body)
}

/// The sender used to retry a heartbeat the broker refused with 400 about
/// once a second, forever, and a usage report queued behind it never went out.
/// A 400 now sets the body aside, the next attempt waits at least the
/// heartbeat interval, and the usage report is sent next.
#[test]
fn a_refused_heartbeat_is_set_aside_and_never_holds_back_the_usage_report() {
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    started(&mut runtime.host.lock().unwrap(), JOB, 1);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let broker = std::thread::spawn(move || {
        let mut seen = Vec::new();
        while !stopped.load(std::sync::atomic::Ordering::SeqCst) {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("{error}"),
            };
            stream.set_nonblocking(false).unwrap();
            let (path, timestamp) = read_request(&stream);
            let (status, reply) = if path.ends_with("/usage") {
                (
                    "200 OK",
                    json!({"job_id":JOB,"settled_vcpu_ms":0,"released_vcpu_ms":0}),
                )
            } else {
                ("400 Bad Request", json!({"error":"bad_request"}))
            };
            let reply = reply.to_string();
            write!(stream,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len()).unwrap();
            seen.push((path, timestamp));
        }
        seen
    });
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint(endpoint);
    let signing_clock = manual_signing_clock(&mut sender, ms);
    sender.step(ms).unwrap();
    {
        let mut h = runtime.host.lock().unwrap();
        end(&mut h, JOB, 3, ms + 1_000, terminal(JOB, "exit"));
        h.terminal_delivered(JOB, ms + 1_000).unwrap();
    }
    // The sender loop runs every 250 ms.
    for now in (ms + 1_000..=ms + 20_000).step_by(250) {
        signing_clock.store(now, Ordering::Relaxed);
        sender.step(now).unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let seen = broker.join().unwrap();
    let routes: Vec<_> = seen
        .iter()
        .map(|(path, _)| path.rsplit('/').next().unwrap())
        .collect();
    assert_eq!(routes, ["heartbeat", "usage", "heartbeat"], "{seen:?}");
    // Nothing goes out again until the heartbeat interval has passed.
    assert!(seen[1].1 >= ms + 15_000, "{seen:?}");
    let h = runtime.host.lock().unwrap();
    // Only a newer heartbeat, queued at its interval, may still be waiting.
    assert!(
        h.snapshot.outbox.iter().all(|r| r.job.is_none()),
        "{:?}",
        h.snapshot.outbox
    );
    assert_eq!(h.snapshot.rejected_outbox.len(), 2);
    assert!(h
        .snapshot
        .rejected_outbox
        .iter()
        .all(|r| r.path.ends_with("/heartbeat") && r.job.is_none()));
}

/// The broker places no jobs on a host whose last heartbeat is older than a
/// minute. A usage report that it keeps refusing must not cost a heartbeat.
#[test]
fn heartbeats_stay_on_time_while_the_broker_refuses_a_usage_report() {
    let ms = NOW * 1000;
    let refused_until = ms + 300_000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    {
        let mut h = runtime.host.lock().unwrap();
        started(&mut h, JOB, 1);
        end(&mut h, JOB, 3, ms + 18_000, terminal(JOB, "exit"));
        h.terminal_delivered(JOB, ms + 18_000).unwrap();
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint(format!("http://{}", listener.local_addr().unwrap()));
    let signing_clock = manual_signing_clock(&mut sender, ms);
    let broker = std::thread::spawn(move || {
        let mut seen = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, body, headers) = signed_request(&stream);
            let usage = path.ends_with("/usage");
            let settled = usage && headers.timestamp >= refused_until;
            let (status, reply) = if settled {
                (
                    200,
                    json!({"job_id":JOB,"settled_vcpu_ms":18000,"released_vcpu_ms":12000}),
                )
            } else if usage {
                (503, json!({"error":"unavailable"}))
            } else {
                (200, json!({"ignored":[],"closed_subjects":[]}))
            };
            let reply = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            seen.push((usage, headers.timestamp, headers.counter, body));
            if settled {
                return seen;
            }
        }
    });
    let mut now = ms + 18_000;
    let unsettled = || {
        let host = runtime.host.lock().unwrap();
        host.snapshot.outbox.iter().any(|r| r.job.is_some())
    };
    assert!(unsettled());
    while unsettled() {
        assert!(
            now < refused_until + 300_000,
            "the usage report never settled"
        );
        signing_clock.store(now, Ordering::Relaxed);
        sender.step(now).unwrap();
        now += 1_000;
    }
    let seen = broker.join().unwrap();
    assert!(
        seen.windows(2).all(|pair| pair[0].2 < pair[1].2),
        "one rising counter orders all requests"
    );
    let heartbeats: Vec<_> = seen.iter().filter(|r| !r.0).map(|r| r.1).collect();
    assert!(heartbeats.len() > 15);
    for pair in heartbeats.windows(2) {
        assert!(
            pair[1] - pair[0] <= 16_000,
            "late heartbeat: {heartbeats:?}"
        );
    }
    let reports: Vec<_> = seen.iter().filter(|r| r.0).collect();
    assert!(reports.len() > 3);
    assert!(reports.iter().all(|r| r.3 == reports[0].3));
    // Each refusal doubles the wait, up to two minutes.
    assert!(reports[1].1 - reports[0].1 >= 15_000);
    assert!(reports[2].1 - reports[1].1 >= 30_000);
}

/// A body that breaks the contract grammar is never signed or sent: the
/// sender sets it aside and sends what follows it.
#[test]
fn an_outbox_entry_breaking_the_contract_grammar_is_set_aside_unsent() {
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    let invalid = motor_host::billing::Request {
        path: "/v1/hosts/host/heartbeat".into(),
        body: br#"{"free_vcpus":8,"free_mem_mib":87846,"queued":0,"warm":[{"tenant":"tenant-1","workspace_key_hash":"","vm":"vm-1"}],"running":[],"healthy":true}"#.to_vec(),
        created_ms: ms,
        job: None,
    };
    {
        let mut h = runtime.host.lock().unwrap();
        let mut next = h.snapshot.clone();
        next.outbox.push(invalid.clone());
        h.save(next).unwrap();
    }
    // No broker listens here: a send attempt would fail with a transport error.
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint("http://127.0.0.1:9".into());
    sender.send_next(ms).unwrap();
    let h = runtime.host.lock().unwrap();
    assert!(h.snapshot.outbox.is_empty());
    assert_eq!(h.snapshot.rejected_outbox.len(), 1);
    assert_eq!(h.snapshot.rejected_outbox[0].body, invalid.body);
}

/// The broker lists closed accounts in its heartbeat reply. Malformed replies
/// change nothing and fail no heartbeat; a well-formed one closes only the
/// tenant bound to a listed subject.
#[test]
fn heartbeat_replies_close_bound_accounts_and_malformed_replies_are_harmless() {
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let sub = claims(JOB).sub;
    let replies = [
        "not json".to_owned(),
        json!({"closed_subjects": 5}).to_string(),
        json!({"closed_subjects": [{"tenant": "tenant"}, "tenant"]}).to_string(),
        json!({"closed_subjects": ["acct:01BX5ZZKBKACTAV9WEVGEMMVRZ", sub]}).to_string(),
    ];
    let broker = std::thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, _) = read_request(&stream);
            assert!(path.ends_with("/heartbeat"), "{path}");
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        }
    });
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint(endpoint);
    for n in 0..4 {
        sender.step(ms + n * 15_000).unwrap();
        let h = runtime.host.lock().unwrap();
        assert!(h.snapshot.outbox.is_empty(), "heartbeat {n} not confirmed");
        assert!(h.snapshot.rejected_outbox.is_empty());
        assert_eq!(h.is_closed("tenant"), n == 3, "after heartbeat {n}");
    }
    broker.join().unwrap();
    let h = runtime.host.lock().unwrap();
    assert_eq!(h.snapshot.closed["tenant"].sub, sub);
    assert!(h.is_closed(&sub));
    assert!(h.is_closed("acct:01BX5ZZKBKACTAV9WEVGEMMVRZ"));
    assert_eq!(h.snapshot.closed.len(), 3);
}

#[test]
fn persisted_heartbeat_reservation_respects_current_reporting_setting() {
    use crate::{
        config::{HostSettings, LocalPlatform, LocalRunnerSettings},
        local_runner::Status,
        store::SqliteJournal,
    };

    for enabled in [false, true] {
        let dir = scratch();
        let open_host = |report_reservation| {
            let (journal, snapshot) = SqliteJournal::open(dir.path()).unwrap();
            let mut host = Host::new(BTreeMap::new(), snapshot, Box::new(journal));
            host.settings = HostSettings::LocalRunner(LocalRunnerSettings {
                platform: LocalPlatform::MacosArm64,
                accounts: vec![claims(JOB).sub],
                job_channel: dir.path().join("jobs"),
                event_channel: dir.path().join("events"),
                admin_channel: dir.path().join("admin"),
                report_reservation,
            });
            host.local_runner_status = Some(
                Status::from_reply(json!({"ok":true,"status":{
                    "slots_total":2, "slots_free":2, "vm_vcpus":4, "vm_memory_mib":6144,
                    "draining":false, "warm":[], "hold":{"state":"granted","expires_ms":NOW * 1000 + 60_000},
                }}))
                .unwrap(),
            );
            host
        };
        let ms = NOW * 1000;
        {
            let mut host = open_host(true);
            let heartbeat = host.heartbeat(ms, 0, true);
            host.queue_heartbeat("host", &heartbeat, ms).unwrap();
        }
        let reopened = open_host(enabled);
        let mut expected: Value =
            serde_json::from_slice(&reopened.snapshot.outbox[0].body).unwrap();
        assert_eq!(expected["reservation_active"], true);
        assert_eq!(expected["reservation_until_ms"], NOW * 1000 + 60_000);
        if !enabled {
            let expected = expected.as_object_mut().unwrap();
            expected.remove("reservation_active");
            expected.remove("reservation_until_ms");
        }

        let runtime = Runtime::new("host".into(), reopened, Arc::new(NoVm));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut sender = Sender::new(
            runtime.clone(),
            ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
        )
        .unwrap();
        sender.test_endpoint(format!("http://{}", listener.local_addr().unwrap()));
        let broker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, body, _) = signed_request(&stream);
            let reply = r#"{"ignored":[],"closed_subjects":[]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            assert_eq!(path, "/v1/hosts/host/heartbeat");
            serde_json::from_slice::<Value>(&body).unwrap()
        });
        sender.send_next(ms).unwrap();
        assert!(runtime.host.lock().unwrap().snapshot.outbox.is_empty());
        assert_eq!(
            broker.join().unwrap(),
            expected,
            "reporting enabled: {enabled}"
        );
    }
}

#[test]
fn heartbeat_closed_gone_matches_cloud_and_repeats_until_unlisted_or_restarted() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/account-deletion/runners.json"
    ))
    .unwrap();
    let cases = vectors["cases"].as_array().unwrap();
    assert_eq!(cases[0]["name"], "heartbeat-unnamed-subject");
    assert_eq!(cases[1]["name"], "heartbeat-closed-gone");
    let seed = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let cloud_host = cases[0]["request"]["headers"]["CK-Host"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = cases[0]["request"]["path"].as_str().unwrap().to_owned();
    let ms = cases[0]["request"]["headers"]["CK-Timestamp"]
        .as_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let base: motor_lease::Heartbeat =
        serde_json::from_str(cases[0]["request"]["body"].as_str().unwrap()).unwrap();
    let listed = cases[0]["reply"]["body"].as_str().unwrap().to_owned();
    let sub = serde_json::from_str::<Value>(&listed).unwrap()["closed_subjects"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let expected = cases
        .iter()
        .map(|case| {
            serde_json::from_str::<Value>(case["request"]["body"].as_str().unwrap()).unwrap()
        })
        .collect::<Vec<_>>();
    // Verify the exact canonical body bytes as well as the shape produced by
    // the sender, whose equivalent JSON can order object members differently.
    for (i, case) in cases.iter().enumerate() {
        let body = case["request"]["body"].as_str().unwrap();
        let sig = HostHeaders::sign(
            &cloud_host,
            "POST",
            &path,
            body.as_bytes(),
            ms,
            i as u64 + 1,
            &seed,
        )
        .unwrap();
        assert_eq!(sig.signature, case["request"]["headers"]["CK-Signature"]);
    }
    let scratch = scratch();
    let reopen = || {
        let mut h = disk_host(scratch.path());
        h.tenants.clear();
        h.settings = host_settings()[1].clone();
        Runtime::new(cloud_host.clone(), h, Arc::new(PerJobHost::default()))
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let broker_host = cloud_host.clone();
    let broker_seed = seed.clone();
    let broker = std::thread::spawn(move || {
        // Expect two repeats, a restart without confirmation, then the broker
        // stops announcing the subject and the next request must omit it.
        for (i, version) in [0, 1, 1, 0, 1, 0].into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let (route, headers, bytes) = read_broker_request(&stream);
            assert_eq!(route, path);
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                expected[version],
                "heartbeat {i}"
            );
            let sig = HostHeaders::sign(
                &broker_host,
                "POST",
                &path,
                &bytes,
                ms,
                i as u64 + 1,
                &broker_seed,
            )
            .unwrap();
            assert_eq!(headers["ck-signature"], sig.signature);
            let reply = if i < 4 {
                &listed
            } else {
                r#"{"ignored":[],"closed_subjects":[]}"#
            };
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        }
    });
    for restart in [false, true] {
        let runtime = reopen();
        assert_eq!(runtime.host.lock().unwrap().is_closed(&sub), restart);
        let mut sender = Sender::new(runtime.clone(), seed.clone()).unwrap();
        sender.test_endpoint(endpoint.clone());
        manual_signing_clock(&mut sender, ms);
        for _ in 0..3 {
            runtime
                .host
                .lock()
                .unwrap()
                .queue_heartbeat(&cloud_host, &base, ms)
                .unwrap();
            sender.send_next(ms).unwrap();
            assert!(runtime.host.lock().unwrap().snapshot.outbox.is_empty());
        }
    }
    broker.join().unwrap();
}

/// The account-closure vector's heartbeat reply, served as the bytes the
/// contract defines (`ignored` first, then `closed_subjects`), closes the
/// tenant bound to the listed account. A pre-closure broker's reply, without
/// the member, still confirms its heartbeat and closes nothing.
#[test]
fn heartbeat_reply_with_cloud_closure_bytes_closes_the_bound_tenant() {
    let v: Value = serde_json::from_str(super::closure::ACCOUNT_CLOSURE).unwrap();
    let closed = v["heartbeat"]["reply"]["body"]["closed_subjects"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let cloud_reply = format!(r#"{{"ignored":[],"closed_subjects":["{closed}"]}}"#);
    assert_eq!(
        serde_json::from_str::<Value>(&cloud_reply).unwrap(),
        v["heartbeat"]["reply"]["body"]
    );
    // The host's only tenant is bound to the vector's closed account.
    assert_eq!(claims(JOB).sub, closed);
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let replies = [r#"{"ignored":[]}"#.to_owned(), cloud_reply];
    let broker = std::thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, _) = read_request(&stream);
            assert!(path.ends_with("/heartbeat"), "{path}");
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        }
    });
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint(endpoint);
    for n in 0..2 {
        sender.step(ms + n * 15_000).unwrap();
        let h = runtime.host.lock().unwrap();
        assert!(h.snapshot.outbox.is_empty(), "heartbeat {n} not confirmed");
        assert!(h.snapshot.rejected_outbox.is_empty());
        assert_eq!(h.is_closed("tenant"), n == 1, "after heartbeat {n}");
    }
    broker.join().unwrap();
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.closed["tenant"].sub,
        closed
    );
}

#[test]
fn malformed_revoked_confirms_without_ack_and_next_valid_reply_records_the_fence() {
    let ms = NOW * 1000;
    let runtime = Runtime::new("host".into(), host(), Arc::new(NoVm));
    runtime.host.lock().unwrap().start_billing(ms).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let replies = [
        json!({"ignored":[],"closed_subjects":[],"revoked":null}).to_string(),
        json!({"ignored":[],"closed_subjects":[],"revoked":[{"job_id":JOB,"until_ms":((NOW + 300) * 1000).to_string()}]}).to_string(),
        format!(r#"{{"ignored":[],"closed_subjects":[],"revoked":[{{"job_id":"{JOB2}","job_id":"{JOB2}","until_ms":"{}"}}]}}"#, (NOW + 300) * 1000),
        "not json".into(),
        json!({"ignored":[],"closed_subjects":[]}).to_string(),
    ];
    let broker = std::thread::spawn(move || {
        for (n, reply) in replies.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let (path, bytes, _) = signed_request(&stream);
            assert!(path.ends_with("/heartbeat"));
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            if n < 2 {
                assert!(body.get("revoked_ack").is_none());
            } else {
                assert_eq!(body["revoked_ack"], json!([JOB]));
            }
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        }
    });
    let mut sender = Sender::new(
        runtime.clone(),
        ed25519_dalek::SigningKey::from_bytes(&[9; 32]),
    )
    .unwrap();
    sender.test_endpoint(endpoint);
    for n in 0..5 {
        sender.step(ms + n * 15_000).unwrap();
        let h = runtime.host.lock().unwrap();
        assert!(h.snapshot.outbox.is_empty());
        assert_eq!(h.snapshot.revocations.len(), usize::from(n > 0));
        assert_eq!(
            h.heartbeat(ms, 100_000, true).revoked_ack.len(),
            usize::from(n > 0)
        );
    }
    broker.join().unwrap();
}
