use super::*;
use anyhow::{bail, Result};
use ed25519_dalek::{Signer, SigningKey};
use motor_host::helper::{read_json, write_json, Control};
use motor_host::server::{read_frame, serve, unix_ms, write_frame, Runtime};
use motor_host::state::{Error, Refusal};
use motor_lease::{Challenge, Jwks, JwksKey, RequesterJwk};
use serde_json::{json, Value};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Default)]
struct Fake {
    running: AtomicBool,
    admin_reply: Mutex<Option<Value>>,
    fail: Mutex<Option<&'static str>>,
    quota_ceiling: Mutex<Option<u32>>,
    calls: Mutex<Vec<String>>,
    peers: Mutex<Vec<UnixStream>>,
    lifecycle: Mutex<Option<UnixStream>>,
    /// The helper refuses every start with this case.
    refuse_start: Mutex<Option<&'static str>>,
    recovery_timeout: Mutex<bool>,
    wake_gate: Mutex<Option<WakeGate>>,
}
struct WakeGate {
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}
impl Control for Fake {
    fn host_available_mib(&self) -> anyhow::Result<u64> {
        Ok(100_000)
    }
    fn online_cpus(&self) -> anyhow::Result<u32> {
        Ok(4)
    }
    fn adopt(&self, _: &str) -> Result<bool> {
        Ok(self.running.load(Ordering::Acquire))
    }
    fn wake(&self, _: &str, _: Option<u64>) -> Result<u64> {
        self.calls.lock().unwrap().push("wake".into());
        if *self.recovery_timeout.lock().unwrap() {
            return Err(motor_host::helper::RecoveryTimeout {
                step: "xfs_check".into(),
                elapsed_ms: 590_000,
            }
            .into());
        }
        if let Some(gate) = self.wake_gate.lock().unwrap().take() {
            let _ = gate.entered.send(());
            let _ = gate.release.recv();
        }
        if *self.fail.lock().unwrap() == Some("wake") {
            bail!("unsafe guest /usr/local/lib");
        }
        if let Some(case) = *self.refuse_start.lock().unwrap() {
            return Err(motor_host::helper::StartRefused {
                case: case.into(),
                message: "injected start refusal".into(),
            }
            .into());
        }
        Ok(1)
    }
    fn quota(&self, _: &str, vcpus: u32) -> Result<()> {
        self.calls.lock().unwrap().push(format!("quota:{vcpus}"));
        if let Some(ceiling) = *self.quota_ceiling.lock().unwrap() {
            anyhow::ensure!((1..=ceiling).contains(&vcpus), "helper refused CPU quota");
        }
        if *self.fail.lock().unwrap() == Some("quota") {
            bail!("quota control I/O failure");
        }
        Ok(())
    }
    fn relay(&self, _: &str, port: u32) -> Result<UnixStream> {
        self.calls.lock().unwrap().push(format!("relay:{port}"));
        if port == 52 && *self.fail.lock().unwrap() == Some("relay") {
            bail!("vsock connect failed: diagnostic canary");
        }
        if port == 53 {
            if let Some(stream) = self.lifecycle.lock().unwrap().take() {
                return Ok(stream);
            }
        }
        if port != 52 {
            bail!("no lifecycle stream in this fixture");
        }
        let (a, b) = UnixStream::pair()?;
        self.peers.lock().unwrap().push(b);
        Ok(a)
    }
    fn admin(&self, _: &str, request: &Value) -> Result<Value> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("admin:{}", request["op"].as_str().unwrap()));
        Ok(self.admin_reply.lock().unwrap().clone().unwrap_or_else(|| {
            if request["op"] == "set_remote_cache_write_block" {
                json!({"ok":true,"blocked":request["blocked"]})
            } else {
                json!({"ok":true})
            }
        }))
    }
    fn suspend(&self, _: &str) -> Result<()> {
        self.calls.lock().unwrap().push("suspend".into());
        if *self.fail.lock().unwrap() == Some("suspend-stopped") {
            bail!("suspend_create_failed_vm_stopped: PUT /snapshot/create step=read_status api_timeout");
        }
        Ok(())
    }
    fn available_bytes(&self) -> Result<u64> {
        Ok(u64::MAX)
    }
}

mod cache_write;
mod create_only_probe;
mod write_block;

/// A drained host whose leases have all ended is idle, even while the ended
/// leases are still kept as usage evidence; an unended one keeps it busy.
#[test]
fn remote_cache_idle_check_counts_only_unended_leases() {
    let (runtime, fake, _, _, c) = fixture();
    let now = unix_ms();
    {
        let mut host = runtime.host.lock().unwrap();
        host.guest_ready("tenant", 1).unwrap();
        let (id, _) = host.claim(c, now).unwrap();
        host.delivered(id).unwrap();
        host.event(
            "tenant",
            &event(1, TenantEventKind::Admitted, Some(JOB), None),
            now,
        )
        .unwrap();
        host.set_draining(true).unwrap();
    }
    // Setup wakes the tenant; only the admin calls below matter here.
    fake.calls.lock().unwrap().clear();
    let status = |runtime: &Runtime| runtime.host_admin(&json!({"op":"host_status"})).unwrap();
    assert_eq!(status(&runtime)["active_leases"], 1);
    let probe = json!({"op":"remote_cache_probe"});
    assert_eq!(
        runtime.admin("tenant", &probe).unwrap()["error"],
        "remote_cache_host_not_idle"
    );
    assert!(
        fake.calls.lock().unwrap().is_empty(),
        "a busy host sends nothing"
    );
    runtime
        .host
        .lock()
        .unwrap()
        .event(
            "tenant",
            &event(2, TenantEventKind::Terminal, Some(JOB), None),
            now,
        )
        .unwrap();
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.leases.len(),
        1,
        "ended lease is kept"
    );
    assert_eq!(status(&runtime)["active_leases"], 0);
    runtime.admin("tenant", &probe).unwrap();
    assert_eq!(
        fake.calls.lock().unwrap().last().map(String::as_str),
        Some("admin:remote_cache_probe"),
        "the idle host forwards the probe to the guest"
    );
}

#[test]
fn remote_cache_admin_requires_idle_host_and_redacts_every_refusal() {
    let (runtime, fake, _, _, _) = fixture();
    let request = json!({"op":"set_remote_cache","config":"configuration", "read_key":"READ-SECRET", "write_key":"WRITE-SECRET"});
    assert_eq!(
        runtime.admin("tenant", &request).unwrap()["error"],
        "remote_cache_host_not_idle"
    );
    assert!(fake.calls.lock().unwrap().is_empty());
    runtime.host.lock().unwrap().set_draining(true).unwrap();
    assert_eq!(
        runtime.host_admin(&json!({"op":"host_status"})).unwrap()["active_leases"],
        0
    );
    *fake.admin_reply.lock().unwrap() =
        Some(json!({"ok":false,"error":"READ-SECRET WRITE-SECRET"}));
    assert_eq!(
        runtime
            .admin("tenant", &json!({"op":"remote_cache_probe"}))
            .unwrap()["error"],
        "remote_cache_unsupported"
    );
    let reply = runtime.admin("tenant", &request).unwrap();
    assert_eq!(
        reply,
        json!({"ok":false,"error":"remote_cache_busy_or_failed","runner_drained":true})
    );
    let reply = runtime.admin("tenant", &json!({"op":"set_remote_cache","config":"ok","read_key":{"READ-SECRET":"WRITE-SECRET"}})).unwrap();
    assert_eq!(reply["error"], "remote_cache_invalid_request");
    *fake.admin_reply.lock().unwrap() = Some(
        json!({"ok":false,"error":"remote_cache_installed_cleanup_failed",
        "directory":"READ-SECRET WRITE-SECRET","installed":true,"runner_healthy":true,"runner_drained":false}),
    );
    let reply = runtime.admin("tenant", &request).unwrap();
    assert_eq!(reply["error"], "remote_cache_installed_cleanup_failed");
    assert_eq!(reply["installed"], true);
    assert!(!reply.to_string().contains("SECRET"));
    assert!(!fake.calls.lock().unwrap().join(" ").contains("SECRET"));
}

#[tokio::test]
async fn pending_runner_readiness_keeps_capacity_withdrawn_and_new_leases_retryable() {
    pending_readiness_refuses_lease(false).await;
}

#[tokio::test]
async fn repeated_recovery_timeouts_latch_stuck_in_health_and_stop_automatic_wakes() {
    let (runtime, fake, broker, requester, claims) = fixture();
    *fake.recovery_timeout.lock().unwrap() = true;
    let now = unix_ms();
    runtime
        .host
        .lock()
        .unwrap()
        .start_refused("tenant", "initialization", now);
    for attempt in 1..=2 {
        let due = runtime
            .host
            .lock()
            .unwrap()
            .start_retry_at("tenant")
            .unwrap();
        assert!(runtime.retry_refused_starts(due).is_err());
        let host = runtime.host.lock().unwrap();
        assert_eq!(host.recovery_failure("tenant").unwrap().attempts, attempt);
        assert_eq!(host.recovery_stuck("tenant"), attempt == 2);
    }
    runtime
        .retry_refused_starts(now + 10 * motor_host::state::START_RETRY_MS)
        .unwrap();
    assert_eq!(*fake.calls.lock().unwrap(), ["wake", "wake"]);
    let status = runtime.admin("tenant", &json!({"op":"status"})).unwrap();
    assert_eq!(
        status,
        json!({"ok":false,"error":"tenant_recovery_stuck",
        "health":{"tenant_recovery_stuck":{"step":"xfs_check","elapsed_ms":590_000,"attempts":2,"stuck":true}}})
    );
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(
            host.start_refusal_case("tenant"),
            Some("tenant_recovery_stuck")
        );
        let heartbeat = host.heartbeat(now, 0, true);
        assert_eq!((heartbeat.free_vcpus, heartbeat.free_mem_mib), (0, 0));
    }
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime, server));
    let challenge = hello(&mut client, &broker, &requester, &claims).await;
    assert_eq!(
        respond(&mut client, &requester, &claims, challenge).await,
        json!({"type":"lease_refused","reason":"host_full"})
    );
    task.await.unwrap().unwrap();
    assert_eq!(*fake.calls.lock().unwrap(), ["wake", "wake"]);
}

#[test]
fn recovery_timeout_streak_resets_after_other_failure_or_success() {
    let (runtime, fake, _, _, _) = fixture();
    let now = unix_ms();
    runtime
        .host
        .lock()
        .unwrap()
        .start_refused("tenant", "initialization", now);
    for failure in ["timeout", "wake", "timeout", "success"] {
        *fake.recovery_timeout.lock().unwrap() = failure == "timeout";
        *fake.fail.lock().unwrap() = (failure == "wake").then_some("wake");
        let due = runtime
            .host
            .lock()
            .unwrap()
            .start_retry_at("tenant")
            .unwrap();
        assert_eq!(
            runtime.retry_refused_starts(due).is_ok(),
            failure == "success"
        );
        let host = runtime.host.lock().unwrap();
        assert!(!host.recovery_stuck("tenant"));
        assert_eq!(
            host.recovery_failure("tenant").map(|f| f.attempts),
            (failure == "timeout").then_some(1)
        );
    }
    assert!(runtime.host.lock().unwrap().is_ready("tenant"));
    assert!(fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|call| call == "quota:1"));
}

#[tokio::test]
async fn lease_admitted_before_wake_is_refused_without_waiting_for_readiness() {
    pending_readiness_refuses_lease(true).await;
}

async fn pending_readiness_refuses_lease(admitted_before_wake: bool) {
    let (runtime, fake, broker, requester, claims) = fixture();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    *fake.wake_gate.lock().unwrap() = Some(WakeGate {
        entered,
        release: gate,
    });
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &claims).await;
    assert_eq!(
        respond(&mut client, &requester, &claims, challenge).await,
        json!({"type":"lease_ok"})
    );
    let mut second = claims.clone();
    second.jti = JOB2.into();
    let (mut other, server) = tokio::io::duplex(8192);
    let other_task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut other, &broker, &requester, &second).await;
    if admitted_before_wake {
        assert_eq!(
            respond(&mut other, &requester, &second, challenge.clone()).await,
            json!({"type":"lease_ok"})
        );
    }
    write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
        .await
        .unwrap();
    waiting.await.unwrap();
    {
        let host = runtime.host.lock().unwrap();
        assert!(!host.is_ready("tenant"));
        assert_eq!(host.start_refusal_case("tenant"), None);
        let heartbeat = host.heartbeat(unix_ms(), 0, true);
        assert_eq!((heartbeat.free_vcpus, heartbeat.free_mem_mib), (0, 0));
    }
    let refused = if admitted_before_wake {
        write_frame(&mut other, &json!({"type":"hello","protocol_version":1}))
            .await
            .unwrap();
        read_frame(&mut other).await.unwrap()
    } else {
        respond(&mut other, &requester, &second, challenge).await
    };
    assert_eq!(
        refused,
        json!({"type":"lease_refused","reason":"host_full"})
    );
    assert_eq!(other_task.await.unwrap().is_err(), admitted_before_wake);
    assert_eq!(*fake.calls.lock().unwrap(), ["wake"]);
    release.send(()).unwrap();
    let guest = peer(&fake).await;
    assert!(runtime.host.lock().unwrap().is_ready("tenant"));
    drop(guest);
    drop(client);
    let _ = task.await.unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}
fn fixture() -> (Arc<Runtime>, Arc<Fake>, SigningKey, SigningKey, Claims) {
    let fake = Arc::new(Fake::default());
    let (runtime, broker, requester, c) = fixture_with_control(fake.clone());
    (runtime, fake, broker, requester, c)
}

#[test]
fn optional_burst_tokens_are_checked_without_changing_stated_memory() {
    let (runtime, _, signer, requester, mut c) = fixture();
    let jwk = RequesterJwk::from_key(&requester.verifying_key());
    c.mem_mib = 4096;
    for (burst, accepted) in [
        (None, true),
        (Some(2048), true),
        (Some(0), false),
        (Some(2047), false),
        (Some(2049), false),
        (Some(8193), false),
    ] {
        c.mem_burst_mib = burst;
        let token = motor_lease::sign_token(&c, "key", &signer).unwrap();
        let result = runtime.authenticate(&token, &jwk, c.iat);
        if accepted {
            assert_eq!(result.unwrap(), c);
        } else {
            assert_eq!(result.unwrap_err().check, "mem_burst_mib");
        }
    }
}

#[tokio::test]
async fn default_burst_is_accepted_before_capacity_probe_but_overbound_connect_is_refused() {
    let (runtime, fake, broker, requester, mut c) = fixture();
    c.vcpus = 8;
    c.mem_mib = 12_288;
    c.mem_burst_mib = Some(12_288);
    {
        let host = runtime.host.lock().unwrap();
        assert!(host
            .stated_memory_ceiling_mib(&host.tenants["vm"])
            .is_none());
    }
    let jwk = RequesterJwk::from_key(&requester.verifying_key());
    let token = motor_lease::sign_token(&c, "key", &broker).unwrap();
    assert_eq!(runtime.authenticate(&token, &jwk, c.iat).unwrap(), c);

    c.mem_burst_mib = Some(12_289);
    let token = motor_lease::sign_token(&c, "key", &broker).unwrap();
    assert_eq!(
        runtime.authenticate(&token, &jwk, c.iat).unwrap_err().check,
        "mem_burst_mib"
    );
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    assert_eq!(
        hello(&mut client, &broker, &requester, &c).await,
        json!({"type":"lease_refused","reason":"auth"})
    );
    task.await.unwrap().unwrap();
    assert!(fake.calls.lock().unwrap().is_empty());
    assert!(runtime.host.lock().unwrap().snapshot.leases.is_empty());
}

#[tokio::test]
async fn burst_token_keeps_verified_job_memory_limit_at_mem_mib() {
    let (runtime, fake, broker, requester, mut c) = fixture();
    c.mem_mib = 4096;
    c.mem_burst_mib = Some(2048);
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    respond(&mut client, &requester, &c, challenge).await;
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let guest = peer(&fake).await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    let verified = read_frame(&mut guest).await.unwrap();
    assert_eq!(verified["type"], "verified_lease");
    // The runner uses this stated value for the job unit's MemoryMax. The
    // runner must not receive the burst allowance for enforcement.
    assert_eq!(verified["mem_mib"], 4096);
    assert!(verified.get("mem_burst_mib").is_none());
    assert_eq!(read_frame(&mut guest).await.unwrap()["type"], "hello");
    drop(guest);
    drop(client);
    let _ = task.await.unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}

#[tokio::test]
async fn lifecycle_memory_sample_between_events_keeps_channel_and_acknowledgments() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (host_events, guest_events) = UnixStream::pair().unwrap();
    *fake.lifecycle.lock().unwrap() = Some(host_events);
    guest_events.set_nonblocking(true).unwrap();
    let mut events = tokio::net::UnixStream::from_std(guest_events).unwrap();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    respond(&mut client, &requester, &c, challenge).await;
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let guest = peer(&fake).await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    assert_eq!(
        read_frame(&mut guest).await.unwrap()["type"],
        "verified_lease"
    );
    assert_eq!(read_frame(&mut guest).await.unwrap()["type"], "hello");

    write_frame(&mut events, &json!({"type":"event_replay","through_seq":0}))
        .await
        .unwrap();
    for (seq, kind) in [
        (1, TenantEventKind::Admitted),
        (2, TenantEventKind::Started),
    ] {
        if seq == 2 {
            write_frame(&mut events, &json!({"type":"memory_sample","jti":JOB,"mem_working_peak_mib":7000,"mem_over_mib_ms":1234}))
                .await
                .unwrap();
        }
        let event = motor_protocol::Frame::Event(super::event(seq, kind, Some(JOB), None));
        write_frame(&mut events, &serde_json::to_value(event).unwrap())
            .await
            .unwrap();
        let ack = tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut events))
            .await
            .expect("lifecycle acknowledgment timed out")
            .expect("lifecycle channel dropped");
        assert_eq!(ack, json!({"type":"ack","event_seq":seq}));
    }
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "relay:53")
            .count(),
        1
    );
    runtime.host.lock().unwrap().guest_unready("tenant");
    drop(events);
    drop(guest);
    drop(client);
    let _ = task.await.unwrap();
}

#[test]
fn stated_token_memory_uses_the_placed_tenants_ram_minus_heartbeat_reserve() {
    let (runtime, _, signer, requester, mut c) = fixture();
    let jwk = RequesterJwk::from_key(&requester.verifying_key());
    {
        let mut host = runtime.host.lock().unwrap();
        host.tenants.get_mut("vm").unwrap().guest_ram_mib = 77_313;
        host.observe_storage(
            Ok(motor_host::capacity::Capacity {
                windows_vm_bytes: 0,
                host_reserve_bytes: 0,
                jobs_min_bytes: 1,
                storage_margin_bytes: 0,
                growth_allowance_bytes: 0,
                tenant_memory_reserve_bytes: 2048 * 1_048_576 + 1,
            }),
            Ok(u64::MAX),
        );
        // Round the byte reserve up: the ceiling is 75,264 MiB, not whole GiB.
        assert_eq!(
            host.stated_memory_ceiling_mib(&host.tenants["vm"]),
            Some(75_264)
        );
    }
    for vcpus in 1..=16 {
        c.vcpus = vcpus;
        for (memory, accepted) in [
            (2048 * u64::from(vcpus), true),
            (motor_lease::job_memory_mib(vcpus), true),
            (motor_lease::memory_max_mib(vcpus), true),
            (74_752, true),
            (75_776, false),
            (motor_lease::first_party_mem_floor_mib(vcpus), true),
            (motor_lease::first_party_mem_floor_mib(vcpus) - 1024, false),
            (2048 * u64::from(vcpus) + 1, false),
        ] {
            c.mem_mib = memory;
            let token = motor_lease::sign_token(&c, "key", &signer).unwrap();
            let result = runtime.authenticate(&token, &jwk, c.iat);
            assert_eq!(
                result.map(|_| ()).map_err(|r| r.check),
                if accepted { Ok(()) } else { Err("mem_mib") },
                "{vcpus} vCPUs, {memory} MiB"
            );
        }
    }
}
pub(super) fn fixture_with_control(
    control: Arc<dyn Control>,
) -> (Arc<Runtime>, SigningKey, SigningKey, Claims) {
    let runtime = Runtime::new("host".into(), host(), control);
    let broker = SigningKey::from_bytes(&[7; 32]);
    let requester = SigningKey::from_bytes(&[8; 32]);
    runtime
        .keys
        .write()
        .unwrap()
        .refresh(Ok(Jwks {
            keys: vec![JwksKey::from_key("key", &broker.verifying_key())],
        }))
        .unwrap();
    let mut c = claims(JOB);
    c.iat = unix_ms() / 1000;
    c.exp = c.iat + 300;
    c.cnf.jkt = RequesterJwk::from_key(&requester.verifying_key())
        .thumbprint()
        .unwrap();
    (runtime, broker, requester, c)
}

#[tokio::test]
async fn failed_suspend_reconciles_readiness_and_the_next_lease_can_start_a_job() {
    let (runtime, fake, broker, requester, c) = fixture();
    let now = unix_ms();
    {
        let mut h = runtime.host.lock().unwrap();
        h.guest_ready("tenant", 1).unwrap();
        h.event("tenant", &event(1, TenantEventKind::Idle, None, None), now)
            .unwrap();
    }
    runtime.tick(now).unwrap();
    *fake.fail.lock().unwrap() = Some("suspend-stopped");
    assert!(runtime.tick(now + 60_000).is_err());
    assert!(!runtime.host.lock().unwrap().is_ready("tenant"));
    *fake.fail.lock().unwrap() = None;
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    respond(&mut client, &requester, &c, challenge).await;
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let guest = peer(&fake).await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    assert_eq!(
        read_frame(&mut guest).await.unwrap()["type"],
        "verified_lease"
    );
    assert_eq!(read_frame(&mut guest).await.unwrap()["type"], "hello");
    write_frame(
        &mut guest,
        &json!({"type":"started", "seq":0, "job_id":JOB}),
    )
    .await
    .unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap()["type"], "started");
    assert!(fake.calls.lock().unwrap().contains(&"wake".into()));
    drop(guest);
    let _ = read_frame(&mut client).await;
    drop(client);
    let _ = task.await.unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}

#[tokio::test]
async fn wake_quota_and_relay_failures_are_internal_not_capacity() {
    for stage in ["wake", "quota", "relay"] {
        let (runtime, fake, broker, requester, claims) = fixture();
        *fake.fail.lock().unwrap() = Some(stage);
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve(runtime, server));
        let challenge = hello(&mut client, &broker, &requester, &claims).await;
        assert_eq!(
            respond(&mut client, &requester, &claims, challenge).await,
            json!({"type":"lease_ok"})
        );
        write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
            .await
            .unwrap();
        assert_eq!(
            read_frame(&mut client).await.unwrap(),
            json!({"type":"lease_refused","reason":"internal_failure"}),
            "{stage}"
        );
        assert!(task.await.unwrap().is_err());
    }
}
#[tokio::test]
async fn helper_start_refusal_is_host_full_before_run_and_holds_the_tenant_until_a_start_succeeds()
{
    for case in [
        "capacity_json",
        "fit",
        "live_cap",
        "drop_in",
        "resize_journal",
        "activation",
        "post_grow_space",
    ] {
        let (runtime, fake, broker, requester, claims) = fixture();
        let capacity = motor_host::capacity::Capacity {
            windows_vm_bytes: 1,
            host_reserve_bytes: 1,
            jobs_min_bytes: 1,
            storage_margin_bytes: 1,
            growth_allowance_bytes: 1,
            tenant_memory_reserve_bytes: 2048 << 20,
        };
        runtime
            .host
            .lock()
            .unwrap()
            .observe_storage(Ok(capacity), Ok(u64::MAX));
        *fake.refuse_start.lock().unwrap() = Some(case);
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve(runtime.clone(), server));
        let challenge = hello(&mut client, &broker, &requester, &claims).await;
        assert_eq!(
            respond(&mut client, &requester, &claims, challenge).await,
            json!({"type":"lease_ok"})
        );
        write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
            .await
            .unwrap();
        // Retryable host_full, never internal_failure, and no Run: the job
        // relay was never opened.
        assert_eq!(
            read_frame(&mut client).await.unwrap(),
            json!({"type":"lease_refused","reason":"host_full"}),
            "{case}"
        );
        assert!(task.await.unwrap().is_err());
        assert_eq!(
            *fake.calls.lock().unwrap(),
            vec!["wake".to_owned()],
            "{case}"
        );
        let now = unix_ms();
        let retry_at = {
            let mut h = runtime.host.lock().unwrap();
            assert_eq!(h.start_refusal_case("tenant"), Some(case));
            let memory = h.free_mem_mib(now);
            let heartbeat = h.heartbeat(now, memory, true);
            assert_eq!(
                (heartbeat.free_vcpus, heartbeat.free_mem_mib),
                (0, 0),
                "{case}"
            );
            assert_eq!(h.share("tenant", now), 0);
            h.start_retry_at("tenant").unwrap()
        };
        assert!(retry_at >= now + motor_host::state::START_RETRY_MS - 5_000);
        // Another lease is refused at admission without asking the helper.
        let mut second = claims.clone();
        second.jti = JOB2.into();
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve(runtime.clone(), server));
        let challenge = hello(&mut client, &broker, &requester, &second).await;
        assert_eq!(
            respond(&mut client, &requester, &second, challenge).await,
            json!({"type":"lease_refused","reason":"host_full"})
        );
        task.await.unwrap().unwrap();
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
        // motor-host retries the start itself, at most once per minute.
        runtime.retry_refused_starts(retry_at - 1).unwrap();
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
        assert!(runtime.retry_refused_starts(retry_at).is_err());
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
        let next = runtime
            .host
            .lock()
            .unwrap()
            .start_retry_at("tenant")
            .unwrap();
        assert_eq!(next, retry_at + motor_host::state::START_RETRY_MS);
        runtime.retry_refused_starts(next - 1).unwrap();
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
        // A successful start restores the advertisement.
        *fake.refuse_start.lock().unwrap() = None;
        runtime.retry_refused_starts(next).unwrap();
        {
            let mut h = runtime.host.lock().unwrap();
            assert!(h.is_ready("tenant"));
            assert_eq!(h.start_retry_at("tenant"), None);
            assert_eq!(h.heartbeat(now, 0, true).free_vcpus, 2);
            h.record_memory("tenant", now, Ok(Some(10 << 30)));
            assert_eq!(h.free_mem_mib(now), 10_240 - 2_048);
            h.guest_unready("tenant");
        }
        assert!(fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|call| call != "relay:52"));
    }
}
#[tokio::test]
async fn lease_admitted_before_a_start_refusal_is_refused_at_delivery_without_a_helper_call() {
    let (runtime, fake, broker, requester, claims) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &claims).await;
    assert_eq!(
        respond(&mut client, &requester, &claims, challenge).await,
        json!({"type":"lease_ok"})
    );
    // Another lease's start was refused after this one was admitted: its
    // delivery must not ask the helper again before the retry time.
    runtime
        .host
        .lock()
        .unwrap()
        .start_refused("tenant", "fit", unix_ms());
    write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
        .await
        .unwrap();
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut client))
        .await
        .expect("delivery answered without waking the tenant")
        .unwrap();
    assert_eq!(reply, json!({"type":"lease_refused","reason":"host_full"}));
    assert!(task.await.unwrap().is_err());
    assert!(fake.calls.lock().unwrap().is_empty());
}
pub(super) async fn hello(
    client: &mut (impl AsyncRead + AsyncWrite + Unpin),
    broker: &SigningKey,
    requester: &SigningKey,
    c: &Claims,
) -> Value {
    let token = motor_lease::sign_token(c, "key", broker).unwrap();
    write_frame(client,&json!({"type":"lease_hello","v":1,"token":token,"requester_jwk":RequesterJwk::from_key(&requester.verifying_key())})).await.unwrap();
    read_frame(client).await.unwrap()
}
pub(super) async fn respond(
    client: &mut (impl AsyncRead + AsyncWrite + Unpin),
    requester: &SigningKey,
    c: &Claims,
    frame: Value,
) -> Value {
    let challenge: Challenge = serde_json::from_value(frame).unwrap();
    let sig = motor_lease::base64url(
        &requester
            .sign(&motor_lease::challenge_bytes(&challenge, c).unwrap())
            .to_bytes(),
    );
    write_frame(client, &json!({"type":"challenge_response","sig":sig}))
        .await
        .unwrap();
    read_frame(client).await.unwrap()
}
async fn peer(fake: &Fake) -> UnixStream {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(stream) = fake.peers.lock().unwrap().pop() {
                return stream;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn host_run_and_attach_require_workspace_hash_before_challenge() {
    for settings in host_settings() {
        for purpose in [Purpose::Run, Purpose::Attach] {
            let (runtime, fake, broker, requester, mut c) = fixture();
            runtime.host.lock().unwrap().settings = settings.clone();
            c.purpose = purpose;
            let jwk = RequesterJwk::from_key(&requester.verifying_key());
            let token = motor_lease::sign_token(&c, "key", &broker).unwrap();
            assert_eq!(runtime.authenticate(&token, &jwk, c.iat).unwrap(), c);

            c.workspace_key_hash = None;
            let token = motor_lease::sign_token(&c, "key", &broker).unwrap();
            let refusal = runtime.authenticate(&token, &jwk, c.iat).unwrap_err();
            assert!(matches!(refusal.error, Error::Refused(Refusal::Auth)));
            assert_eq!(refusal.check, "workspace_key_hash_missing");
            assert_eq!(refusal.jti.as_deref(), Some(c.jti.as_str()));

            let (mut client, server) = tokio::io::duplex(8192);
            let task = tokio::spawn(serve(runtime.clone(), server));
            assert_eq!(
                hello(&mut client, &broker, &requester, &c).await,
                json!({"type":"lease_refused","reason":"auth"})
            );
            task.await.unwrap().unwrap();
            assert!(fake.calls.lock().unwrap().is_empty());
            let host = runtime.host.lock().unwrap();
            assert!(host.snapshot.leases.is_empty());
            assert!(host.snapshot.zero_usage.is_empty());
        }
    }
}

#[tokio::test]
async fn invalid_signature_never_wakes_or_attaches_and_refuses_before_lease_ok() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime, server));
    let frame = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(frame["type"], "challenge");
    let result = respond(&mut client, &SigningKey::from_bytes(&[9; 32]), &c, frame).await;
    assert_eq!(result, json!({"type":"lease_refused","reason":"auth"}));
    task.await.unwrap().unwrap();
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tombstoned_job_connect_is_auth_refused_before_admission_or_wake() {
    let (runtime, fake, broker, requester, c) = fixture();
    {
        let mut host = runtime.host.lock().unwrap();
        let ms = c.iat * 1000;
        let heartbeat = host.heartbeat(ms, 100_000, true);
        host.queue_heartbeat("host", &heartbeat, ms).unwrap();
        let request = host.snapshot.outbox.last().unwrap().clone();
        assert!(host
            .finish_request(
                &request,
                200,
                &json!({
                    "ignored":[], "closed_subjects":[],
                    "revoked":[{"job_id":c.jti,"until_ms":(c.exp * 1000).to_string()}]
                })
            )
            .unwrap());
    }
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    let result = respond(&mut client, &requester, &c, challenge).await;
    assert_eq!(result, json!({"type":"lease_refused","reason":"auth"}));
    task.await.unwrap().unwrap();
    assert!(fake.calls.lock().unwrap().is_empty());
    let host = runtime.host.lock().unwrap();
    assert!(host.snapshot.leases.is_empty());
    assert!(host.snapshot.zero_usage.is_empty());
}
#[tokio::test]
async fn unknown_vm_wrong_sub_and_wrong_requester_are_auth_before_challenge_with_no_usage() {
    // A cold placement (`vm: null`) is not refused here: the contract allows
    // it, and binding by subject is covered in admission.rs.
    for case in [0, 1, 2, 4] {
        let (runtime, fake, broker, requester, mut c) = fixture();
        if case == 0 {
            c.placement.vm = Some("unknown".into());
        }
        if case == 1 {
            c.sub = "org:01ARZ3NDEKTSV4RRFFQ69G5FAV".into();
        }
        if case == 2 {
            c.cnf.jkt = motor_lease::base64url(&[4; 32]);
        }
        if case == 4 {
            c.platform = "linux".into();
        }
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve(runtime.clone(), server));
        assert_eq!(
            hello(&mut client, &broker, &requester, &c).await,
            json!({"type":"lease_refused","reason":"auth"})
        );
        task.await.unwrap().unwrap();
        assert!(fake.calls.lock().unwrap().is_empty());
        assert!(runtime.host.lock().unwrap().snapshot.leases.is_empty());
        assert!(runtime.host.lock().unwrap().snapshot.zero_usage.is_empty());
    }
}
#[tokio::test]
async fn unknown_prelude_type_and_version_close_without_reply() {
    for first in [
        json!({"type":"hello"}),
        json!({"type":"lease_hello","v":2,"token":"x","requester_jwk":{"kty":"OKP","crv":"Ed25519","x":"x"}}),
    ] {
        let (runtime, fake, _, _, _) = fixture();
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve(runtime, server));
        write_frame(&mut client, &first).await.unwrap();
        assert!(read_frame(&mut client).await.is_err());
        assert!(task.await.unwrap().is_err());
        assert!(fake.calls.lock().unwrap().is_empty());
    }
}
#[tokio::test]
async fn close_after_lease_ok_before_delivery_releases_without_refused_event() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    drop(client);
    assert!(task.await.unwrap().is_err());
    let host = runtime.host.lock().unwrap();
    assert_eq!(host.share("tenant", unix_ms()), 0);
    assert!(host.snapshot.zero_usage.is_empty());
    assert!(fake.calls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn verified_lease_is_first_and_watermark_is_durable_before_output_is_visible() {
    let (runtime, fake, broker, requester, c) = fixture();
    let directory = scratch();
    *runtime.host.lock().unwrap() = disk_host(directory.path());
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let guest = peer(&fake).await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    let verified = read_frame(&mut guest).await.unwrap();
    assert_eq!(verified["type"], "verified_lease");
    assert_eq!(verified["jti"], JOB);
    assert_eq!(verified["platform"], "linux-x64");
    assert!(matches!(
        serde_json::from_value::<motor_protocol::Frame>(verified).unwrap(),
        motor_protocol::Frame::VerifiedLease(_)
    ));
    assert_eq!(
        read_frame(&mut guest).await.unwrap(),
        json!({"type":"hello"})
    );
    let (_, journal) = FileJournal::open(directory.path()).unwrap();
    assert!(journal.leases[JOB].delivered);
    write_frame(
        &mut guest,
        &json!({"type":"output","job_id":JOB,"seq":17,"data":"aGVsbG8="}),
    )
    .await
    .unwrap();
    let output = read_frame(&mut client).await.unwrap();
    assert_eq!(output["seq"], 17);
    let (_, journal) = FileJournal::open(directory.path()).unwrap();
    assert_eq!(journal.leases[JOB].highest_seq, 17);
    drop(client);
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}
#[tokio::test]
async fn journal_failure_blocks_sequenced_client_frame() {
    struct FailWatermark;
    impl Journal for FailWatermark {
        fn store(&mut self, snapshot: &Snapshot) -> std::io::Result<()> {
            if snapshot.leases.values().any(|l| l.highest_seq > 0) {
                return Err(std::io::Error::other("fsync failed"));
            }
            Ok(())
        }
    }
    let (runtime, fake, broker, requester, c) = fixture();
    *runtime.host.lock().unwrap() =
        Host::new(tenants(), Snapshot::default(), Box::new(FailWatermark));
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    respond(&mut client, &requester, &c, challenge).await;
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let mut guest = peer(&fake).await;
    write_json(
        &mut guest,
        &json!({"type":"output","job_id":JOB,"seq":1,"data":""}),
    )
    .unwrap();
    assert!(read_frame(&mut client).await.is_err());
    drop(client);
    assert!(task.await.unwrap().is_err());
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.leases[JOB].highest_seq,
        0
    );
    runtime.host.lock().unwrap().guest_unready("tenant");
}
#[test]
fn admin_only_relays_four_closed_control_operations() {
    let (runtime, fake, _, _, _) = fixture();
    for request in [
        json!({"op":"drain","deadline_s":30,"exit_after":false}),
        json!({"op":"resume"}),
        json!({"op":"cancel","job_id":JOB}),
        json!({"op":"status"}),
    ] {
        assert_eq!(
            runtime.admin("tenant", &request).unwrap(),
            json!({"ok":true})
        );
    }
    assert!(runtime
        .admin("tenant", &json!({"op":"attach_tenant"}))
        .is_err());
    assert!(runtime.admin("unknown", &json!({"op":"status"})).is_err());
    assert_eq!(fake.calls.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn host_drain_admin_socket_ops_are_host_level_and_durable() {
    let dir = scratch();
    let fake = Arc::new(Fake::default());
    let runtime = Runtime::new("host".into(), disk_host(dir.path()), fake.clone());
    let socket = dir.path().join("admin.sock");
    let server_runtime = runtime.clone();
    let server_socket = socket.clone();
    let server = tokio::spawn(async move {
        motor_host::server::admin_socket(server_runtime, &server_socket).await
    });
    async fn exchange(path: &std::path::Path, request: Value) -> Value {
        let mut stream = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match tokio::net::UnixStream::connect(path).await {
                    Ok(stream) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::task::yield_now().await;
                    }
                    Err(error) => panic!("admin connect: {error}"),
                }
            }
        })
        .await
        .unwrap();
        write_frame(&mut stream, &request).await.unwrap();
        read_frame(&mut stream).await.unwrap()
    }
    let initial = exchange(&socket, json!({"op":"host_status"})).await;
    assert_eq!(initial["draining"], false);
    assert_eq!(initial["broker_draining"], false);
    assert_eq!(initial["broker_heartbeat_at_ms"], Value::Null);
    let before = unix_ms();
    let drain = exchange(&socket, json!({"op":"drain_host"})).await;
    assert_eq!(drain["ok"], true);
    assert_eq!(drain["draining"], true);
    assert!(drain["set_at_ms"].as_u64().unwrap() >= before);
    assert!(disk_host(dir.path()).snapshot.draining);
    let no_op = exchange(&socket, json!({"op":"begin_bounded_drain"})).await;
    assert_eq!(no_op["bounded_drain_started"], false);
    assert_eq!(no_op["no_op"], "already_draining");
    let no_op = exchange(&socket, json!({"op":"cancel_bounded_drain"})).await;
    assert_eq!(no_op["bounded_drain_cancelled"], false);
    assert_eq!(no_op["no_op"], "fully_drained; use undrain-host");
    assert_eq!(no_op["draining"], true);
    for invalid in [
        json!({"op":"drain_host","tenant":"tenant"}),
        json!({"op":"drain_host","extra":true}),
        json!({"op":"begin_bounded_drain","extra":true}),
        json!({"op":"cancel_bounded_drain","extra":true}),
        json!({"op":"resume"}),
        json!({"op":"status"}),
    ] {
        assert_eq!(exchange(&socket, invalid).await["ok"], false);
    }
    assert!(runtime.host.lock().unwrap().snapshot.draining);
    let cleared = exchange(&socket, json!({"op":"undrain_host"})).await;
    assert_eq!(cleared["ok"], true);
    assert_eq!(cleared["draining"], false);
    assert!(!disk_host(dir.path()).snapshot.draining);
    runtime
        .host
        .lock()
        .unwrap()
        .claim(claims(JOB), NOW * 1000)
        .unwrap();
    let bounded = exchange(&socket, json!({"op":"begin_bounded_drain"})).await;
    assert_eq!(bounded["bounded_drain_started"], true);
    assert_eq!(bounded["draining"], false);
    let bound = bounded["accept_until_ms"].as_u64().unwrap();
    assert!(bound >= before + 30_000);
    assert_eq!(disk_host(dir.path()).snapshot.accept_until_ms, Some(bound));
    let repeat = exchange(&socket, json!({"op":"begin_bounded_drain"})).await;
    assert_eq!(repeat["no_op"], "already_bounded");
    assert_eq!(repeat["accept_until_ms"], bound);
    let status = exchange(&socket, json!({"op":"host_status"})).await;
    assert_eq!(status["accept_until_ms"], bound);
    let cancel = exchange(&socket, json!({"op":"cancel_bounded_drain"})).await;
    assert_eq!(cancel["bounded_drain_cancelled"], true);
    assert_eq!(cancel["draining"], false);
    assert_eq!(cancel["accept_until_ms"], Value::Null);
    assert_eq!(disk_host(dir.path()).snapshot.accept_until_ms, None);
    let repeat = exchange(&socket, json!({"op":"cancel_bounded_drain"})).await;
    assert_eq!(repeat["no_op"], "not_bounded");
    assert!(fake.calls.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn tls_listener_runs_the_pinned_requester_bound_prelude() {
    let (runtime, fake, broker, requester, c) = fixture();
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let server_config = motor_host::tls::server_config(
        vec![cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
    )
    .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(server_config))
            .accept(tcp)
            .await
            .unwrap();
        serve(runtime, tls).await
    });
    let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut client = tokio_rustls::TlsConnector::from(Arc::new(client_config))
        .connect(
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .unwrap();
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    drop(client);
    assert!(task.await.unwrap().is_err());
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn warm_admission_applies_share_before_relay_and_third_run_keeps_quota_unchanged() {
    let (runtime, fake, broker, requester, c) = fixture();
    let mut clients = Vec::new();
    let mut tasks = Vec::new();
    for job in [JOB, JOB2] {
        let mut c = c.clone();
        c.jti = job.into();
        let (mut client, server) = tokio::io::duplex(8192);
        tasks.push(tokio::spawn(serve(runtime.clone(), server)));
        let challenge = hello(&mut client, &broker, &requester, &c).await;
        assert_eq!(
            respond(&mut client, &requester, &c, challenge).await["type"],
            "lease_ok"
        );
        write_frame(&mut client, &json!({"type":"hello"}))
            .await
            .unwrap();
        let guest = peer(&fake).await;
        guest.set_nonblocking(true).unwrap();
        let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
        assert_eq!(
            read_frame(&mut guest).await.unwrap()["type"],
            "verified_lease"
        );
        clients.push((client, guest));
    }
    let quotas = || {
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("quota:"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(quotas(), ["quota:1", "quota:2"]);
    let mut third = c.clone();
    third.jti = JOB3.into();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &third).await;
    assert_eq!(
        respond(&mut client, &requester, &third, challenge).await,
        json!({"type":"lease_refused","reason":"host_full"})
    );
    task.await.unwrap().unwrap();
    assert_eq!(quotas(), ["quota:1", "quota:2"]);
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|s| *s == "relay:52")
            .count(),
        2
    );
    let guests: Vec<_> = clients
        .into_iter()
        .map(|(client, guest)| {
            drop(client);
            guest
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    drop(guests);
    runtime.host.lock().unwrap().guest_unready("tenant");
}

#[tokio::test]
async fn permit_quota_stays_within_vcpu_ceiling_across_wakes_and_last_claim_end() {
    let (runtime, fake, broker, requester, c) = fixture();
    *fake.quota_ceiling.lock().unwrap() = Some(24);
    {
        let mut h = runtime.host.lock().unwrap();
        let tenant = h.tenants.get_mut("vm").unwrap();
        tenant.vcpu_ceiling = 24;
        tenant.max_weight = Some(64);
        assert_eq!(tenant.budget(), 64);
    }
    let now = unix_ms();
    let mut clients = Vec::new();
    let mut tasks = Vec::new();
    let mut seq = 0;
    for (n, weight, total) in [(1, 1, 1), (2, 24, 24), (3, 6, 30), (4, 24, 54), (5, 10, 64)] {
        if n == 4 {
            // The next lease must re-enter the wake path with an oversubscribed
            // share, as it would after a saved VM is restored.
            runtime.host.lock().unwrap().guest_unready("tenant");
        }
        let mut c = c.clone();
        c.jti = format!("00000000-0000-7000-8000-{n:012x}");
        c.vcpus = weight;
        c.mem_mib = 16_384.max(3584 * u64::from(weight));
        let (mut client, server) = tokio::io::duplex(8192);
        tasks.push(tokio::spawn(serve(runtime.clone(), server)));
        let challenge = hello(&mut client, &broker, &requester, &c).await;
        assert_eq!(
            respond(&mut client, &requester, &c, challenge).await["type"],
            "lease_ok"
        );
        write_frame(&mut client, &json!({"type":"hello"}))
            .await
            .unwrap();
        let guest = peer(&fake).await;
        guest.set_nonblocking(true).unwrap();
        let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
        assert_eq!(
            read_frame(&mut guest).await.unwrap()["type"],
            "verified_lease"
        );
        assert_eq!(read_frame(&mut guest).await.unwrap()["type"], "hello");
        clients.push((client, guest));
        {
            let mut h = runtime.host.lock().unwrap();
            assert_eq!(h.share("tenant", now), total);
            assert_eq!(h.quota("tenant", now), total.clamp(1, 24));
            if n == 1 {
                seq += 1;
                h.event(
                    "tenant",
                    &event(
                        seq,
                        TenantEventKind::Refused,
                        Some(&c.jti),
                        Some(RefusedCause::Disconnect),
                    ),
                    now,
                )
                .unwrap();
                assert_eq!(h.share("tenant", now), 0);
            }
        }
        runtime.tick(now).unwrap();
    }
    {
        let mut h = runtime.host.lock().unwrap();
        for n in 2..=5 {
            let job = format!("00000000-0000-7000-8000-{n:012x}");
            for kind in [
                TenantEventKind::Admitted,
                TenantEventKind::Started,
                TenantEventKind::Terminal,
            ] {
                seq += 1;
                h.event("tenant", &event(seq, kind, Some(&job), None), now)
                    .unwrap();
            }
        }
        assert_eq!(h.share("tenant", now), 0);
    }
    runtime.tick(now).unwrap();
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .filter(|s| s.starts_with("quota:"))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["quota:1", "quota:24", "quota:24", "quota:1"]
    );
    assert_eq!(calls.iter().filter(|s| s.as_str() == "wake").count(), 2);
    let guests: Vec<_> = clients
        .into_iter()
        .map(|(client, guest)| {
            drop(client);
            guest
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    drop(guests);
    runtime.host.lock().unwrap().guest_unready("tenant");
}

async fn waiting_session(
    vcpus: u32,
) -> (
    Arc<Runtime>,
    SigningKey,
    SigningKey,
    Claims,
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<Result<()>>,
) {
    use motor_host::state::ConnectionState;
    let (runtime, _, broker, requester, mut c) = fixture();
    c.vcpus = vcpus;
    c.mem_mib = motor_lease::memory_max_mib(vcpus);
    let mut old_updates = {
        let mut host = runtime.host.lock().unwrap();
        let (old, _) = host.claim(c.clone(), unix_ms()).unwrap();
        host.delivered(old).unwrap();
        host.watch_connection(old).unwrap()
    };
    c.iat += 1;
    c.exp += 1;
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge: Challenge =
        serde_json::from_value(hello(&mut client, &broker, &requester, &c).await).unwrap();
    let sig = motor_lease::sign_challenge(&challenge, &c, &requester, unix_ms() / 1000).unwrap();
    write_frame(
        &mut client,
        &json!({"type":"challenge_response", "sig":sig}),
    )
    .await
    .unwrap();
    while *old_updates.borrow_and_update() != ConnectionState::Closed {
        old_updates.changed().await.unwrap();
    }
    (runtime, broker, requester, c, client, task)
}

#[tokio::test]
async fn waiting_refusal_transition_wakes_admission_without_advancing_clock() {
    let (runtime, _, _, c, mut client, task) = waiting_session(1).await;
    tokio::time::pause();
    let before = tokio::time::Instant::now();
    runtime
        .host
        .lock()
        .unwrap()
        .event(
            "tenant",
            &event(
                1,
                TenantEventKind::Refused,
                Some(JOB),
                Some(RefusedCause::Disconnect),
            ),
            unix_ms(),
        )
        .unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap()["type"], "lease_ok");
    assert_eq!(tokio::time::Instant::now(), before);
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.leases[JOB].claims.iat,
        c.iat
    );
    drop(client);
    assert!(task.await.unwrap().is_err());
}

async fn waiting_refusal(reason: motor_host::state::Refusal) {
    use motor_host::state::Refusal;
    let (runtime, _, _, c, mut client, task) = waiting_session(2).await;
    tokio::time::pause();
    let before = tokio::time::Instant::now();
    {
        let mut host = runtime.host.lock().unwrap();
        match reason {
            Refusal::Capacity => host.set_stop_pending("tenant", true).unwrap(),
            Refusal::HostFull => {
                host.tenants.get_mut("vm").unwrap().vcpu_ceiling = 1;
                host.event(
                    "tenant",
                    &event(
                        1,
                        TenantEventKind::Refused,
                        Some(JOB),
                        Some(RefusedCause::Disconnect),
                    ),
                    unix_ms(),
                )
                .unwrap();
            }
            Refusal::Expired => {
                host.expire(c.exp * 1000).unwrap();
            }
            Refusal::Auth => {
                host.event(
                    "tenant",
                    &event(1, TenantEventKind::Admitted, Some(JOB), None),
                    unix_ms(),
                )
                .unwrap();
            }
            Refusal::InternalFailure => {
                panic!("internal failures occur during delivery, not admission waiting")
            }
            Refusal::StorageFull => {
                panic!("a full journal ends admission before it waits")
            }
        }
    }
    assert_eq!(
        read_frame(&mut client).await.unwrap(),
        json!({"type":"lease_refused", "reason":reason.wire()})
    );
    assert_eq!(tokio::time::Instant::now(), before);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn waiting_capacity_refusal_preserves_retryable_reason_without_polling() {
    waiting_refusal(motor_host::state::Refusal::Capacity).await;
}
#[tokio::test]
async fn waiting_host_full_refusal_preserves_retryable_reason_without_polling() {
    waiting_refusal(motor_host::state::Refusal::HostFull).await;
}
#[tokio::test]
async fn waiting_expiry_refusal_preserves_expired_reason_without_polling() {
    waiting_refusal(motor_host::state::Refusal::Expired).await;
}
#[tokio::test]
async fn waiting_admitted_original_refuses_replacement_as_auth_without_polling() {
    waiting_refusal(motor_host::state::Refusal::Auth).await;
}

#[tokio::test]
async fn expired_removed_waiting_lease_does_not_poison_host_or_block_second_connection() {
    use motor_host::state::{Error, Refusal};
    let (runtime, broker, requester, c, mut client, task) = waiting_session(1).await;
    {
        let mut host = runtime.host.lock().unwrap();
        host.expire((c.exp + 60) * 1000).unwrap();
        host.snapshot.leases.remove(JOB);
        assert!(matches!(
            host.pending(JOB),
            Err(Error::Refused(Refusal::Auth))
        ));
    }
    assert_eq!(
        read_frame(&mut client).await.unwrap(),
        json!({"type":"lease_refused", "reason":"expired"})
    );
    task.await.unwrap().unwrap();
    assert!(!runtime.host.is_poisoned());
    let mut fresh = c;
    fresh.jti = JOB2.into();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &fresh).await;
    assert_eq!(
        respond(&mut client, &requester, &fresh, challenge).await["type"],
        "lease_ok"
    );
    drop(client);
    assert!(task.await.unwrap().is_err());
    assert!(!runtime.host.is_poisoned());
}

#[tokio::test]
async fn waiting_lease_uses_expiry_timer_without_host_tick() {
    let (_, _, _, c, mut client, task) = waiting_session(1).await;
    tokio::time::pause();
    let until_expiry = std::time::Duration::from_millis(c.exp * 1000 - unix_ms());
    tokio::time::advance(until_expiry + std::time::Duration::from_millis(1)).await;
    assert_eq!(
        read_frame(&mut client).await.unwrap(),
        json!({"type":"lease_refused", "reason":"expired"})
    );
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn live_relay_replacement_closes_without_advancing_clock() {
    let (runtime, fake, broker, requester, mut c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let guest = peer(&fake).await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    assert_eq!(
        read_frame(&mut guest).await.unwrap()["type"],
        "verified_lease"
    );
    assert_eq!(read_frame(&mut guest).await.unwrap()["type"], "hello");
    tokio::time::pause();
    let before = tokio::time::Instant::now();
    c.iat += 1;
    c.exp += 1;
    let (replacement, _) = runtime.host.lock().unwrap().claim(c, unix_ms()).unwrap();
    // The superseded connection ends its side at once; the host then waits
    // for the client to close rather than resetting it.
    assert!(read_frame(&mut client).await.is_err());
    drop(client);
    task.await.unwrap().unwrap();
    assert_eq!(tokio::time::Instant::now(), before);
    runtime.host.lock().unwrap().close(replacement).unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}

#[derive(Default)]
struct SlowSuspend {
    inner: Fake,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Mutex<bool>,
    released: std::sync::Condvar,
    suspended: std::sync::atomic::AtomicBool,
    quota_writes: Mutex<Vec<(String, u32)>>,
    probes_while_suspended: std::sync::atomic::AtomicUsize,
}
impl SlowSuspend {
    fn release(&self) {
        *self.release.lock().unwrap() = true;
        self.released.notify_all();
    }
}
impl Control for SlowSuspend {
    fn host_available_mib(&self) -> anyhow::Result<u64> {
        Ok(100_000)
    }
    fn online_cpus(&self) -> anyhow::Result<u32> {
        Ok(4)
    }
    fn adopt(&self, tenant: &str) -> Result<bool> {
        if tenant == "tenant" && self.suspended.load(std::sync::atomic::Ordering::SeqCst) {
            self.probes_while_suspended
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.adopt(tenant)
    }
    fn wake(&self, tenant: &str, generation: Option<u64>) -> Result<u64> {
        self.inner.wake(tenant, generation)
    }
    fn quota(&self, tenant: &str, vcpus: u32) -> Result<()> {
        self.quota_writes
            .lock()
            .unwrap()
            .push((tenant.into(), vcpus));
        self.inner.quota(tenant, vcpus)
    }
    fn relay(&self, tenant: &str, port: u32) -> Result<UnixStream> {
        self.inner.relay(tenant, port)
    }
    fn admin(&self, tenant: &str, request: &Value) -> Result<Value> {
        self.inner.admin(tenant, request)
    }
    fn available_bytes(&self) -> Result<u64> {
        self.inner.available_bytes()
    }
    fn suspend(&self, _: &str) -> Result<()> {
        self.suspended
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(entered) = self.entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
        let release = self.release.lock().unwrap();
        let _ = self
            .released
            .wait_timeout_while(release, std::time::Duration::from_secs(4), |release| {
                !*release
            })
            .unwrap();
        self.suspended
            .store(false, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}
// Heartbeats read host memory from /proc/meminfo, which only Linux hosts have.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeat_publication_does_not_queue_helper_probes_behind_suspend() {
    let mut host = host();
    let now = unix_ms();
    host.start_billing(now).unwrap();
    host.guest_ready("tenant", 1).unwrap();
    host.event("tenant", &event(1, TenantEventKind::Idle, None, None), now)
        .unwrap();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let control = Arc::new(SlowSuspend {
        entered: Mutex::new(Some(entered)),
        ..Default::default()
    });
    let _release_on_failure = ReleaseSuspend(control.clone());
    let runtime = Runtime::new("host".into(), host, control.clone());
    runtime.tick(now).unwrap();
    let ticker = runtime.clone();
    let tick = tokio::task::spawn_blocking(move || ticker.tick(now + 60_001));
    tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    let mut heartbeat = motor_host::broker::Heartbeats::new(runtime.clone());
    heartbeat.step(now + 60_002).unwrap();
    assert_eq!(
        control
            .probes_while_suspended
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(runtime.host.lock().unwrap().is_ready("tenant"));
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.last_alive,
        now + 60_002
    );
    control.release();
    tick.await.unwrap().unwrap();
    assert!(!runtime.host.lock().unwrap().is_ready("tenant"));
}
// Unblock a failed test before Tokio waits for its blocking tasks at shutdown.
struct ReleaseSuspend(Arc<SlowSuspend>);
impl Drop for ReleaseSuspend {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_suspend_does_not_block_other_tenant_admission_or_connection_close() {
    let (_, _, broker, requester, c) = fixture();
    let mut host = host();
    let mut other = tenants()["vm"].clone();
    other.tenant = "tenant-b".into();
    other.sub = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAW".into();
    host.tenants.insert("vm-b".into(), other.clone());
    host.guest_ready("tenant", 1).unwrap();
    host.guest_ready("tenant-b", 1).unwrap();
    let now = unix_ms();
    host.event("tenant", &event(1, TenantEventKind::Idle, None, None), now)
        .unwrap();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let control = Arc::new(SlowSuspend {
        entered: Mutex::new(Some(entered)),
        ..Default::default()
    });
    let _release_on_failure = ReleaseSuspend(control.clone());
    let runtime = Runtime::new("host".into(), host, control.clone());
    runtime
        .keys
        .write()
        .unwrap()
        .refresh(Ok(Jwks {
            keys: vec![JwksKey::from_key("key", &broker.verifying_key())],
        }))
        .unwrap();
    let mut old = c.clone();
    old.sub = other.sub.clone();
    old.placement.vm = Some("vm-b".into());
    old.vcpus = 2;
    let (mut old_client, server) = tokio::io::duplex(8192);
    let old_task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut old_client, &broker, &requester, &old).await;
    assert_eq!(
        respond(&mut old_client, &requester, &old, challenge).await["type"],
        "lease_ok"
    );
    let ticker = runtime.clone();
    tokio::task::spawn_blocking(move || ticker.tick(now))
        .await
        .unwrap()
        .unwrap();
    let ticker = runtime.clone();
    let tick = tokio::task::spawn_blocking(move || ticker.tick(now + 60_001));
    tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    let before = std::time::Instant::now();
    drop(old_client);
    let closed = tokio::time::timeout(std::time::Duration::from_secs(1), old_task).await;
    assert!(
        closed.is_ok(),
        "connection cleanup blocked behind another tenant's suspend"
    );
    assert!(closed.unwrap().unwrap().is_err());
    assert!(control
        .quota_writes
        .lock()
        .unwrap()
        .contains(&("tenant-b".into(), 1)));
    let mut fresh = old.clone();
    fresh.jti = JOB3.into();
    fresh.vcpus = 1;
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        hello(&mut client, &broker, &requester, &fresh),
    )
    .await
    .unwrap();
    assert_eq!(
        respond(&mut client, &requester, &fresh, challenge).await["type"],
        "lease_ok"
    );
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let guest = peer(&control.inner).await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    assert_eq!(read_frame(&mut guest).await.unwrap()["jti"], JOB3);
    assert!(
        before.elapsed() < std::time::Duration::from_secs(2),
        "other tenant's admission or close waited for suspend"
    );
    assert!(control.suspended.load(std::sync::atomic::Ordering::SeqCst));
    let mut retry = c;
    retry.jti = JOB2.into();
    let (mut retry_client, retry_server) = tokio::io::duplex(8192);
    let retry_task = tokio::spawn(serve(runtime.clone(), retry_server));
    let challenge = hello(&mut retry_client, &broker, &requester, &retry).await;
    assert_eq!(
        respond(&mut retry_client, &requester, &retry, challenge).await,
        json!({"type":"lease_refused","reason":"capacity"})
    );
    retry_task.await.unwrap().unwrap();
    assert!(!runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .leases
        .contains_key(JOB2));
    tokio::time::timeout(std::time::Duration::from_secs(6), tick)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!runtime.host.lock().unwrap().is_ready("tenant"));
    let (mut retry_client, retry_server) = tokio::io::duplex(8192);
    let retry_task = tokio::spawn(serve(runtime.clone(), retry_server));
    let challenge = hello(&mut retry_client, &broker, &requester, &retry).await;
    assert_eq!(
        respond(&mut retry_client, &requester, &retry, challenge).await["type"],
        "lease_ok"
    );
    drop(retry_client);
    assert!(retry_task.await.unwrap().is_err());
    drop(client);
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant-b");
}

#[test]
fn starting_a_workspace_waiter_refreshes_the_applied_vm_quota() {
    let (runtime, fake, _, _, c) = fixture();
    let now = unix_ms();
    {
        let mut host = runtime.host.lock().unwrap();
        host.tenants.get_mut("vm").unwrap().vcpu_ceiling = 24;
        host.guest_ready("tenant", 1).unwrap();
        for (job, weight, seq) in [(JOB, 8, 1), (JOB2, 12, 3)] {
            let mut c = c.clone();
            c.jti = job.into();
            c.vcpus = weight;
            c.mem_mib = 3584 * u64::from(weight);
            let (id, _) = host.claim(c, now).unwrap();
            host.delivered(id).unwrap();
            host.event(
                "tenant",
                &event(seq, TenantEventKind::Admitted, Some(job), None),
                now,
            )
            .unwrap();
            if job == JOB {
                host.event(
                    "tenant",
                    &event(2, TenantEventKind::Started, Some(JOB), None),
                    now,
                )
                .unwrap();
            }
        }
        assert_eq!(host.quota("tenant", now), 8);
    }
    runtime.tick(now).unwrap();
    runtime
        .host
        .lock()
        .unwrap()
        .event(
            "tenant",
            &event(4, TenantEventKind::Started, Some(JOB2), None),
            now,
        )
        .unwrap();
    runtime.tick(now).unwrap();
    let writes: Vec<_> = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.starts_with("quota:"))
        .cloned()
        .collect();
    assert_eq!(writes, ["quota:8", "quota:20"]);
}

#[test]
fn superseded_quota_generation_cannot_override_a_newer_write() {
    let (runtime, fake, _, _, mut c) = fixture();
    let (older, newer, id) = {
        let mut host = runtime.host.lock().unwrap();
        host.guest_ready("tenant", 1).unwrap();
        let older = host.quota_update("tenant", unix_ms()).unwrap().unwrap();
        c.vcpus = 2;
        let (id, _) = host.claim(c, unix_ms()).unwrap();
        let newer = host.quota_update("tenant", unix_ms()).unwrap().unwrap();
        assert!(newer.generation > older.generation);
        (older, newer, id)
    };
    runtime.apply_quota(newer.clone()).unwrap();
    runtime.apply_quota(older).unwrap();
    let released = {
        let mut host = runtime.host.lock().unwrap();
        host.close(id).unwrap();
        host.quota_update("tenant", unix_ms()).unwrap().unwrap()
    };
    assert!(released.generation > newer.generation);
    runtime.apply_quota(released).unwrap();
    runtime.apply_quota(newer).unwrap();
    let writes: Vec<_> = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.starts_with("quota:"))
        .cloned()
        .collect();
    assert_eq!(writes, ["quota:2", "quota:1"]);
}

#[tokio::test]
async fn host_settled_attach_replays_identically_without_waking_or_relaying_vm() {
    let (runtime, fake, broker, requester, mut c) = fixture();
    {
        let mut h = runtime.host.lock().unwrap();
        let now = unix_ms();
        let (id, _) = h.claim(c.clone(), now).unwrap();
        h.delivered(id).unwrap();
        h.event(
            "tenant",
            &event(1, TenantEventKind::Admitted, Some(JOB), None),
            now,
        )
        .unwrap();
        h.event(
            "tenant",
            &event(2, TenantEventKind::Started, Some(JOB), None),
            now,
        )
        .unwrap();
        h.sample(
            "tenant",
            motor_host::billing::Metrics {
                memory_bytes: 1048576,
                egress_bytes: 0,
            },
        )
        .unwrap();
        h.watermark(JOB, 7).unwrap();
        h.lose_tenant("tenant", now + 3000).unwrap();
        h.close(id).unwrap();
    }
    c.purpose = motor_lease::Purpose::Attach;
    let mut previous = None;
    for from in [0, 0, 8, 8] {
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve(runtime.clone(), server));
        let challenge = hello(&mut client, &broker, &requester, &c).await;
        assert_eq!(
            respond(&mut client, &requester, &c, challenge).await["type"],
            "lease_ok"
        );
        write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
            .await
            .unwrap();
        assert_eq!(read_frame(&mut client).await.unwrap()["type"], "hello");
        write_frame(
            &mut client,
            &json!({"type":"attach","job_id":JOB,"from_seq":from}),
        )
        .await
        .unwrap();
        let mut frames = Vec::new();
        for _ in 0..3 {
            frames.push(read_frame(&mut client).await.unwrap());
        }
        assert_eq!(frames[0]["seq"], 8);
        assert_eq!(frames[1]["outcome"]["type"], "outcome_unknown");
        assert_eq!(frames[2]["type"], "hosted_terminal");
        if let Some(previous) = &previous {
            assert_eq!(&frames, previous);
        }
        previous = Some(frames);
        // The host waits for the client to close after the stored frames.
        drop(client);
        task.await.unwrap().unwrap();
    }
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn real_terminal_is_held_until_billing_record_then_written_before_hosted_terminal_and_usage()
{
    terminal_delivery_with_optional_guest_input_close(false).await;
}

#[tokio::test]
async fn guest_input_close_after_terminal_does_not_cancel_client_billing_drain() {
    terminal_delivery_with_optional_guest_input_close(true).await;
}

async fn terminal_delivery_with_optional_guest_input_close(close_input: bool) {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
        .await
        .unwrap();
    let mut guest = peer(&fake).await;
    guest
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    // Read in a blocking worker: UnixStream is a synchronous test endpoint.
    guest = tokio::task::spawn_blocking(move || {
        assert_eq!(read_json(&mut guest).unwrap()["type"], "verified_lease");
        assert_eq!(read_json(&mut guest).unwrap()["type"], "hello");
        write_json(&mut guest, &json!({"type":"hello","protocol_version":1})).unwrap();
        guest
    })
    .await
    .unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap()["type"], "hello");
    let now = unix_ms();
    {
        let mut h = runtime.host.lock().unwrap();
        h.event(
            "tenant",
            &event(1, TenantEventKind::Admitted, Some(JOB), None),
            now,
        )
        .unwrap();
        h.event(
            "tenant",
            &event(2, TenantEventKind::Started, Some(JOB), None),
            now,
        )
        .unwrap();
        h.sample(
            "tenant",
            motor_host::billing::Metrics {
                memory_bytes: 1048576,
                egress_bytes: 0,
            },
        )
        .unwrap();
    }
    let terminal = json!({"type":"terminal","job_id":JOB,"outcome":{"type":"exit","code":7},"wall_ms":3000,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null});
    write_json(&mut guest, &terminal).unwrap();
    if close_input {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if runtime
                    .host
                    .lock()
                    .unwrap()
                    .snapshot
                    .billing
                    .get(JOB)
                    .is_some_and(|b| b.terminal.is_some())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        guest.shutdown(std::net::Shutdown::Read).unwrap();
        write_frame(&mut client, &json!({"type":"heartbeat"}))
            .await
            .unwrap();
    }
    // Hold the job-relay result until its lifecycle terminal event arrives,
    // or until the 30-second wait for that event expires.
    assert!(tokio::time::timeout(
        std::time::Duration::from_millis(150),
        read_frame(&mut client)
    )
    .await
    .is_err());
    assert!(
        !task.is_finished(),
        "same connection must retain the terminal drain"
    );
    assert!(runtime.host.lock().unwrap().snapshot.outbox.is_empty());
    runtime
        .host
        .lock()
        .unwrap()
        .event(
            "tenant",
            &event(3, TenantEventKind::Terminal, Some(JOB), None),
            now + 3000,
        )
        .unwrap();
    runtime.tick(now + 3000).unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap(), terminal);
    let hosted = read_frame(&mut client).await.unwrap();
    assert_eq!(hosted["billed_vcpu_ms"], 3000);
    // Delivery, which queues usage at once, is recorded only when the client
    // closes cleanly after reading the terminal frames.
    assert!(runtime.host.lock().unwrap().snapshot.outbox.is_empty());
    drop(client);
    task.await.unwrap().unwrap();
    assert_eq!(runtime.host.lock().unwrap().snapshot.outbox.len(), 1);
}

#[tokio::test]
async fn restart_withdrawal_delivers_typed_no_start_terminal_even_after_guest_closes() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
        .await
        .unwrap();
    let mut guest = peer(&fake).await;
    guest = tokio::task::spawn_blocking(move || {
        read_json(&mut guest).unwrap();
        read_json(&mut guest).unwrap();
        write_json(&mut guest, &json!({"type":"hello","protocol_version":1})).unwrap();
        guest
    })
    .await
    .unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap()["type"], "hello");
    {
        let mut host = runtime.host.lock().unwrap();
        host.event(
            "tenant",
            &event(1, TenantEventKind::Admitted, Some(JOB), None),
            unix_ms(),
        )
        .unwrap();
        host.set_stop_pending("tenant", true).unwrap();
        host.restart_withdrawn(JOB, unix_ms()).unwrap();
    }
    drop(guest);
    let terminal = read_frame(&mut client).await.unwrap();
    assert_eq!(
        terminal["outcome"],
        json!({"type":"refused_before_start","reason":"queue_wait_exceeded"})
    );
    assert_eq!(terminal["ran"], "none");
    let hosted = read_frame(&mut client).await.unwrap();
    assert_eq!(hosted["type"], "hosted_terminal");
    assert_eq!(hosted["billed_vcpu_ms"], 0);
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn host_loss_sends_stored_frames_even_when_guest_eof_wins_the_relay_race() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
        .await
        .unwrap();
    let mut guest = peer(&fake).await;
    guest = tokio::task::spawn_blocking(move || {
        read_json(&mut guest).unwrap();
        read_json(&mut guest).unwrap();
        write_json(&mut guest, &json!({"type":"hello","protocol_version":1})).unwrap();
        guest
    })
    .await
    .unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap()["type"], "hello");
    let now = unix_ms();
    {
        let mut h = runtime.host.lock().unwrap();
        h.event(
            "tenant",
            &event(1, TenantEventKind::Admitted, Some(JOB), None),
            now,
        )
        .unwrap();
        h.event(
            "tenant",
            &event(2, TenantEventKind::Started, Some(JOB), None),
            now,
        )
        .unwrap();
        h.sample(
            "tenant",
            motor_host::billing::Metrics {
                memory_bytes: 1048576,
                egress_bytes: 0,
            },
        )
        .unwrap();
        h.watermark(JOB, 7).unwrap();
        h.lose_tenant("tenant", now + 1000).unwrap();
    }
    drop(guest);
    let output = read_frame(&mut client).await.unwrap();
    assert_eq!(output["seq"], 8);
    assert_eq!(
        read_frame(&mut client).await.unwrap()["outcome"]["type"],
        "outcome_unknown"
    );
    assert_eq!(
        read_frame(&mut client).await.unwrap()["type"],
        "hosted_terminal"
    );
    drop(client);
    task.await.unwrap().unwrap();
}

/// When the tenant runner drops a hosted job's relay after Accepted, the close
/// names the side, the step, the job and the cause, not a bare
/// `connection_closed`.
#[tokio::test]
async fn a_guest_that_closes_after_accepted_is_reported_as_a_guest_eof_in_the_relay() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    respond(&mut client, &requester, &c, challenge).await;
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let guest = peer(&fake).await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    assert_eq!(
        read_frame(&mut guest).await.unwrap()["type"],
        "verified_lease"
    );
    // Read everything the host relayed, so closing is a clean EOF, not a reset.
    assert_eq!(read_frame(&mut guest).await.unwrap()["type"], "hello");
    write_frame(
        &mut guest,
        &json!({"type":"accepted","job_id":JOB,"queue_position":0}),
    )
    .await
    .unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap()["type"], "accepted");
    drop(guest);
    // The host ends its side, then waits for the client to close.
    assert!(read_frame(&mut client).await.is_err());
    drop(client);
    let error = task.await.unwrap().unwrap_err();
    let report = motor_host::server::describe_close(&error);
    assert_eq!(
        (
            report.side,
            report.step,
            report.jti.as_deref(),
            report.cause.as_str()
        ),
        ("guest", "relay", Some(JOB), "eof"),
        "{error:#}"
    );
    // Before the job's token is verified, no job is named.
    let (cold, _, _, _, _) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(cold, server));
    write_frame(&mut client, &json!({"type":"hello"}))
        .await
        .unwrap();
    let report = motor_host::server::describe_close(&task.await.unwrap().unwrap_err());
    assert_eq!(
        (report.side, report.step, report.jti),
        ("client", "lease_hello", None)
    );
    runtime.host.lock().unwrap().guest_unready("tenant");
}

#[tokio::test(start_paused = true)]
async fn slow_lease_hello_times_out_and_releases_the_unauthenticated_slot() {
    let (runtime, _, _, _, _) = fixture();
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let slot = slots.clone().try_acquire_owned().unwrap();
    let (_client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(motor_host::server::serve_with_slot(
        runtime,
        server,
        Some(slot),
    ));
    tokio::task::yield_now().await;
    assert_eq!(slots.available_permits(), 0);
    tokio::time::advance(std::time::Duration::from_secs(11)).await;
    let report = motor_host::server::describe_close(&task.await.unwrap().unwrap_err());
    assert_eq!(
        (report.step, report.cause.as_str()),
        ("lease_hello", "timed out")
    );
    assert_eq!(slots.available_permits(), 1);
}

#[tokio::test]
async fn unauthenticated_slot_is_held_until_challenge_verifies_not_until_job_ends() {
    let (runtime, _, broker, requester, c) = fixture();
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let slot = slots.clone().try_acquire_owned().unwrap();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(motor_host::server::serve_with_slot(
        runtime,
        server,
        Some(slot),
    ));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(slots.available_permits(), 0);
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    assert_eq!(slots.available_permits(), 1);
    drop(client);
    let _ = task.await.unwrap();
}

/// A loopback TCP connection whose socket buffers are kept small, so a slow
/// reader leaves job frames queued in the kernel rather than read ahead.
/// Returns (client, accepted host side).
async fn small_buffer_tcp_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
    let listening = tokio::net::TcpSocket::new_v4().unwrap();
    listening.set_recv_buffer_size(16 * 1024).unwrap();
    listening.set_send_buffer_size(16 * 1024).unwrap();
    listening.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = listening.listen(1).unwrap();
    let address = listener.local_addr().unwrap();
    let connecting = tokio::net::TcpSocket::new_v4().unwrap();
    connecting.set_recv_buffer_size(16 * 1024).unwrap();
    let (client, accepted) = tokio::join!(connecting.connect(address), listener.accept());
    (client.unwrap(), accepted.unwrap().0)
}

/// Runs the prelude and relay handshake on `client`, then records the job as
/// admitted and started at `now`. Returns the fake runner's end of the relay.
async fn started_relay(
    runtime: &Arc<Runtime>,
    fake: &Fake,
    broker: &SigningKey,
    requester: &SigningKey,
    c: &Claims,
    client: &mut (impl AsyncRead + AsyncWrite + Unpin),
    now: u64,
) -> UnixStream {
    let challenge = hello(client, broker, requester, c).await;
    assert_eq!(
        respond(client, requester, c, challenge).await["type"],
        "lease_ok"
    );
    write_frame(client, &json!({"type":"hello","protocol_version":1}))
        .await
        .unwrap();
    let mut guest = peer(fake).await;
    guest = tokio::task::spawn_blocking(move || {
        assert_eq!(read_json(&mut guest).unwrap()["type"], "verified_lease");
        assert_eq!(read_json(&mut guest).unwrap()["type"], "hello");
        write_json(&mut guest, &json!({"type":"hello","protocol_version":1})).unwrap();
        guest
    })
    .await
    .unwrap();
    assert_eq!(read_frame(client).await.unwrap()["type"], "hello");
    let mut h = runtime.host.lock().unwrap();
    h.event(
        "tenant",
        &event(1, TenantEventKind::Admitted, Some(JOB), None),
        now,
    )
    .unwrap();
    h.event(
        "tenant",
        &event(2, TenantEventKind::Started, Some(JOB), None),
        now,
    )
    .unwrap();
    h.sample(
        "tenant",
        motor_host::billing::Metrics {
            memory_bytes: 1048576,
            egress_bytes: 0,
        },
    )
    .unwrap();
    guest
}

#[tokio::test]
async fn relay_preserves_gate_capability_and_run_mark_for_the_tenant() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime, server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    let handshake = json!({"type":"hello", "protocol_version":1, "gate_jobs":true});
    write_frame(&mut client, &handshake).await.unwrap();
    let guest = peer(&fake).await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    assert_eq!(
        read_frame(&mut guest).await.unwrap()["type"],
        "verified_lease"
    );
    assert_eq!(read_frame(&mut guest).await.unwrap(), handshake);
    write_frame(&mut guest, &handshake).await.unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap(), handshake);
    let run = json!({
        "type":"run", "job_id":JOB, "gate_job":true,
        "workspace_key":"/repo", "repository_root":"/repo", "cwd":"/repo",
        "command":"true", "env":{}, "queue_wait_limit_s":1800,
        "snapshot_commit":"", "tree_hash":"", "integration_tip":"",
        "siblings":[], "bundles":[]
    });
    assert!(
        matches!(serde_json::from_value::<motor_protocol::Frame>(run.clone()).unwrap(),
        motor_protocol::Frame::Run(run) if run.gate_job)
    );
    write_frame(&mut client, &run).await.unwrap();
    assert_eq!(read_frame(&mut guest).await.unwrap(), run);
    drop(client);
    task.await.unwrap().unwrap();
}

#[derive(Default)]
struct WatermarkGate {
    released: Mutex<bool>,
    release: std::sync::Condvar,
    entered: tokio::sync::Notify,
    failsafe_fired: std::sync::atomic::AtomicBool,
}

impl WatermarkGate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.release.notify_all();
    }

    fn wait(&self) {
        self.entered.notify_one();
        let (released, _) = self
            .release
            .wait_timeout_while(
                self.released.lock().unwrap(),
                std::time::Duration::from_secs(3),
                |released| !*released,
            )
            .unwrap();
        if !*released {
            self.failsafe_fired
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

struct ReleaseWatermark(Arc<WatermarkGate>);
impl Drop for ReleaseWatermark {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct GatedWatermarkJournal {
    inner: MemoryJournal,
    gate: Option<Arc<WatermarkGate>>,
}
impl Journal for GatedWatermarkJournal {
    fn store(&mut self, snapshot: &Snapshot) -> std::io::Result<()> {
        if snapshot.leases[JOB].highest_seq == 1 {
            if let Some(gate) = self.gate.take() {
                gate.wait();
            }
        }
        self.inner.store(snapshot)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_heartbeats_reach_guest_while_watermark_store_is_blocked() {
    use std::time::Duration;
    use tokio::time::timeout;

    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let guest = started_relay(
        &runtime,
        &fake,
        &broker,
        &requester,
        &c,
        &mut client,
        unix_ms(),
    )
    .await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    let gate = Arc::new(WatermarkGate::default());
    let release = ReleaseWatermark(gate.clone());
    let inner = MemoryJournal::default();
    let stored = inner.0.clone();
    runtime
        .host
        .lock()
        .unwrap()
        .replace_journal(Box::new(GatedWatermarkJournal {
            inner,
            gate: Some(gate.clone()),
        }));
    let output = json!({"type":"output","job_id":JOB,"seq":1,"data":"aGVsbG8="});
    write_frame(&mut guest, &output).await.unwrap();
    let entered = timeout(Duration::from_secs(1), gate.entered.notified()).await;
    let heartbeat = json!({"type":"heartbeat"});
    let sent = std::time::Instant::now();
    write_frame(&mut client, &heartbeat).await.unwrap();
    let received = timeout(Duration::from_secs(1), read_frame(&mut guest)).await;
    let heartbeat_elapsed = sent.elapsed();
    let early_output = timeout(Duration::from_millis(50), read_frame(&mut client)).await;
    let persisted_early = !stored.lock().unwrap().is_empty();
    // Always unblock synchronous store() before inspecting Host or asserting.
    drop(release);
    let visible_output = timeout(Duration::from_secs(2), read_frame(&mut client)).await;
    let persisted = stored.lock().unwrap().clone();
    drop(client);
    let cleanup = timeout(Duration::from_secs(2), task).await;
    drop(guest);

    assert!(entered.is_ok(), "watermark store was never entered");
    assert_eq!(
        received
            .expect("heartbeat was starved by watermark store")
            .unwrap(),
        heartbeat
    );
    assert!(heartbeat_elapsed < Duration::from_secs(1));
    assert!(!gate
        .failsafe_fired
        .load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        early_output.is_err(),
        "output became visible before persistence"
    );
    assert!(!persisted_early, "gated store unexpectedly completed");
    assert_eq!(visible_output.unwrap().unwrap(), output);
    assert_eq!(persisted.last().unwrap().leases[JOB].highest_seq, 1);
    assert_eq!(
        runtime.host.lock().unwrap().snapshot.leases[JOB].highest_seq,
        1
    );
    cleanup.unwrap().unwrap().unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guest_heartbeats_reach_client_while_output_waits_for_its_durable_watermark() {
    use std::time::Duration;
    use tokio::time::timeout;

    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let guest = started_relay(
        &runtime,
        &fake,
        &broker,
        &requester,
        &c,
        &mut client,
        unix_ms(),
    )
    .await;
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    let gate = Arc::new(WatermarkGate::default());
    let release = ReleaseWatermark(gate.clone());
    let inner = MemoryJournal::default();
    let stored = inner.0.clone();
    runtime
        .host
        .lock()
        .unwrap()
        .replace_journal(Box::new(GatedWatermarkJournal {
            inner,
            gate: Some(gate.clone()),
        }));
    let output = json!({"type":"output","job_id":JOB,"seq":1,"data":"aGVsbG8="});
    write_frame(&mut guest, &output).await.unwrap();
    let entered = timeout(Duration::from_secs(1), gate.entered.notified()).await;
    let heartbeat = json!({"type":"heartbeat","queue_wait_ms":1234});
    write_frame(&mut guest, &heartbeat).await.unwrap();
    let received = timeout(Duration::from_secs(1), read_frame(&mut client)).await;
    let early_output = timeout(Duration::from_millis(50), read_frame(&mut client)).await;
    let persisted_early = !stored.lock().unwrap().is_empty();
    // Unblock the synchronous store even when a liveness assertion will fail.
    drop(release);
    let visible_output = timeout(Duration::from_secs(2), read_frame(&mut client)).await;
    drop(client);
    let cleanup = timeout(Duration::from_secs(2), task).await;
    drop(guest);

    assert!(entered.is_ok(), "watermark store was never entered");
    assert_eq!(
        received
            .expect("guest heartbeat waited for the Host journal")
            .unwrap(),
        heartbeat
    );
    assert!(
        early_output.is_err(),
        "output became visible before persistence"
    );
    assert!(!persisted_early);
    assert!(!gate
        .failsafe_fired
        .load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(visible_output.unwrap().unwrap(), output);
    assert_eq!(
        stored.lock().unwrap().last().unwrap().leases[JOB].highest_seq,
        1
    );
    cleanup.unwrap().unwrap().unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}

struct SlowWatermarkJournal {
    inner: MemoryJournal,
    start: Option<Arc<WatermarkGate>>,
    last_seq: u64,
}
impl Journal for SlowWatermarkJournal {
    fn store(&mut self, snapshot: &Snapshot) -> std::io::Result<()> {
        let seq = snapshot.leases[JOB].highest_seq;
        if seq > self.last_seq {
            self.last_seq = seq;
            if let Some(start) = self.start.take() {
                start.wait();
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        self.inner.store(snapshot)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_heartbeats_reach_guest_during_ready_output_burst() {
    use std::time::Duration;
    use tokio::time::timeout;

    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let mut guest = started_relay(
        &runtime,
        &fake,
        &broker,
        &requester,
        &c,
        &mut client,
        unix_ms(),
    )
    .await;
    let start = Arc::new(WatermarkGate::default());
    let release = ReleaseWatermark(start.clone());
    let inner = MemoryJournal::default();
    let stored = inner.0.clone();
    runtime
        .host
        .lock()
        .unwrap()
        .replace_journal(Box::new(SlowWatermarkJournal {
            inner,
            start: Some(start.clone()),
            last_seq: 0,
        }));
    // Hold the first store until the burst is queued and a heartbeat is sent.
    // Releasing it starts slow successful stores with the remaining frames ready.
    let guest = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut burst = Vec::new();
        for seq in 1..=64 {
            write_json(
                &mut burst,
                &json!({"type":"output","job_id":JOB,"seq":seq,"data":""}),
            )
            .unwrap();
        }
        guest.write_all(&burst).unwrap();
        guest
    })
    .await
    .unwrap();
    guest.set_nonblocking(true).unwrap();
    let mut guest = tokio::net::UnixStream::from_std(guest).unwrap();
    timeout(Duration::from_secs(2), start.entered.notified())
        .await
        .unwrap();
    let heartbeat = json!({"type":"heartbeat"});
    let sent = std::time::Instant::now();
    write_frame(&mut client, &heartbeat).await.unwrap();
    drop(release);
    let received = timeout(Duration::from_millis(100), read_frame(&mut guest)).await;
    let heartbeat_elapsed = sent.elapsed();
    let mut ordered = true;
    for seq in 1..=64 {
        let frame = timeout(Duration::from_secs(2), read_frame(&mut client))
            .await
            .unwrap()
            .unwrap();
        ordered &= frame["seq"] == seq;
        ordered &= stored.lock().unwrap().last().unwrap().leases[JOB].highest_seq >= seq;
    }
    drop(client);
    let cleanup = timeout(Duration::from_secs(2), task).await;
    drop(guest);

    assert_eq!(
        received
            .expect("heartbeat was starved by output burst")
            .unwrap(),
        heartbeat
    );
    // Tokio timeout can return a ready frame after its deadline if its timer
    // fires late, so also assert wall-clock elapsed time.
    assert!(
        heartbeat_elapsed < Duration::from_millis(100),
        "heartbeat took {heartbeat_elapsed:?}"
    );
    assert!(!start
        .failsafe_fired
        .load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        ordered,
        "output order or durability-before-visibility was lost"
    );
    cleanup.unwrap().unwrap().unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}

/// A burst the guest has already delivered goes out behind one durable
/// watermark store, not one per frame. Paid per frame, a busy host forwarded
/// about one frame a second, so the output after a cancel never reached its
/// terminal before the client gave up and the job ended as outcome unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_output_burst_is_forwarded_behind_one_watermark_store() {
    use std::time::Duration;
    use tokio::time::timeout;

    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let mut guest = started_relay(
        &runtime,
        &fake,
        &broker,
        &requester,
        &c,
        &mut client,
        unix_ms(),
    )
    .await;
    let start = Arc::new(WatermarkGate::default());
    let release = ReleaseWatermark(start.clone());
    let inner = MemoryJournal::default();
    let stored = inner.0.clone();
    runtime
        .host
        .lock()
        .unwrap()
        .replace_journal(Box::new(SlowWatermarkJournal {
            inner,
            start: Some(start.clone()),
            last_seq: 0,
        }));
    // The first frame's store is held until the rest of the burst is queued,
    // so at most the first frame is forwarded on its own.
    use std::io::Write;
    write_json(
        &mut guest,
        &json!({"type":"output","job_id":JOB,"seq":1,"data":""}),
    )
    .unwrap();
    timeout(Duration::from_secs(2), start.entered.notified())
        .await
        .unwrap();
    let mut burst = Vec::new();
    for seq in 2..=64 {
        write_json(
            &mut burst,
            &json!({"type":"output","job_id":JOB,"seq":seq,"data":""}),
        )
        .unwrap();
    }
    guest.write_all(&burst).unwrap();
    drop(release);
    guest.set_nonblocking(true).unwrap();
    let guest = tokio::net::UnixStream::from_std(guest).unwrap();
    let mut ordered = true;
    for seq in 1..=64 {
        let frame = timeout(Duration::from_secs(5), read_frame(&mut client))
            .await
            .unwrap()
            .unwrap();
        ordered &= frame["seq"] == seq;
    }
    let mut stores: Vec<u64> = stored
        .lock()
        .unwrap()
        .iter()
        .map(|snapshot| snapshot.leases[JOB].highest_seq)
        .collect();
    stores.dedup();
    drop(client);
    let cleanup = timeout(Duration::from_secs(2), task).await;
    drop(guest);

    assert!(ordered, "output order was lost");
    // Seq 1 alone, then the queued remainder in one batch. A per-frame store
    // would record 64 distinct watermarks.
    assert!(stores.len() <= 3, "watermark stores per frame: {stores:?}");
    assert_eq!(stores.last(), Some(&64));
    cleanup.unwrap().unwrap().unwrap();
    runtime.host.lock().unwrap().guest_unready("tenant");
}

fn exit_terminal() -> Value {
    json!({"type":"terminal","job_id":JOB,"outcome":{"type":"exit","code":0},"wall_ms":3000,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null})
}

/// Reading past the job's frames must end in a clean EOF (the host's FIN),
/// never in a reset.
async fn assert_clean_eof(client: &mut (impl AsyncRead + Unpin)) {
    let error = read_frame(client)
        .await
        .expect_err("nothing follows hosted_terminal");
    let io = error
        .downcast_ref::<std::io::Error>()
        .unwrap_or_else(|| panic!("{error:#}"));
    assert_eq!(
        io.kind(),
        std::io::ErrorKind::UnexpectedEof,
        "host must close with FIN, not reset: {io}"
    );
}

/// The live soak's failure: the job ends while a slow client is still behind,
/// the client keeps sending its one-per-second heartbeats, and the host used to
/// drop the socket as soon as it had written the terminal frames. That close
/// reset the connection and the client lost its last output and the terminal.
/// Here a slow TCP client must receive every output frame, the terminal and
/// the hosted terminal, then a clean EOF; billing must still end at the job's
/// real end, not when the drain finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_client_heartbeating_past_job_end_receives_every_frame_through_the_terminal() {
    slow_client_through_job_end(false).await;
}

/// The tenant runner closes its job stream right after writing the terminal,
/// without reading the heartbeats the client sent meanwhile. The host's next
/// heartbeat write to the guest then fails with a broken pipe while most of
/// the job's output is still queued for a slow client. That failed write must
/// not end the relay: the client still receives every output frame, the
/// terminal and the hosted terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_client_receives_every_frame_after_the_runner_closes_its_job_stream() {
    slow_client_through_job_end(true).await;
}

async fn slow_client_through_job_end(runner_closes_after_terminal: bool) {
    const FRAMES: u64 = 400;
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = small_buffer_tcp_pair().await;
    let task = tokio::spawn(serve(runtime.clone(), server));
    let now = unix_ms();
    let guest = started_relay(&runtime, &fake, &broker, &requester, &c, &mut client, now).await;
    let (mut reader, mut writer) = client.into_split();
    let heartbeats = tokio::spawn(async move {
        // Like ck-motor, keep heartbeating until the connection is gone; a
        // failed write just means the host has closed.
        loop {
            if write_frame(&mut writer, &json!({"type":"heartbeat"}))
                .await
                .is_err()
            {
                return writer;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    let runner = std::thread::spawn(move || {
        let mut guest = guest;
        let data = "A".repeat(8 * 1024);
        for seq in 1..=FRAMES {
            write_json(
                &mut guest,
                &json!({"type":"output","job_id":JOB,"seq":seq,"data":data}),
            )
            .unwrap();
        }
        write_json(&mut guest, &exit_terminal()).unwrap();
        if runner_closes_after_terminal {
            drop(guest);
            return None;
        }
        Some(guest)
    });
    // The job ends now, while nearly all of its output is still unread.
    runtime
        .host
        .lock()
        .unwrap()
        .event(
            "tenant",
            &event(3, TenantEventKind::Terminal, Some(JOB), None),
            now + 3000,
        )
        .unwrap();
    for seq in 1..=FRAMES {
        let frame = read_frame(&mut reader)
            .await
            .unwrap_or_else(|error| panic!("output {seq}: {error:#}"));
        assert_eq!(frame["seq"], seq);
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(read_frame(&mut reader).await.unwrap(), exit_terminal());
    let hosted = read_frame(&mut reader).await.unwrap();
    assert_eq!(hosted["type"], "hosted_terminal");
    assert_clean_eof(&mut reader).await;
    // The host holds the connection, and with it the lease's hold on the
    // tenant, until the client closes.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !task.is_finished(),
        "host must wait for the client to close"
    );
    heartbeats.abort();
    drop(heartbeats.await);
    drop(reader);
    tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let _guest = runner.join().unwrap();
    let h = runtime.host.lock().unwrap();
    let billing = &h.snapshot.billing[JOB];
    let usage = billing.usage.as_ref().unwrap();
    assert_eq!((usage.started_at_ms, usage.ended_at_ms), (now, now + 3000));
    assert_eq!(hosted["billed_vcpu_ms"], 3000);
    assert!(
        billing.delivered,
        "a clean close after the terminal is delivery"
    );
    assert_eq!(h.snapshot.outbox.len(), 1);
}

/// Unread client data at lease end is what turns a close into a reset. The
/// client here sends far more than the host will ever forward (the runner
/// never reads), so the host's receive queue is full when the job ends. The
/// client must still read the terminal frames and then a clean EOF.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_never_resets_a_client_with_unread_data_at_lease_end() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = small_buffer_tcp_pair().await;
    let task = tokio::spawn(serve(runtime.clone(), server));
    let now = unix_ms();
    let mut guest = started_relay(&runtime, &fake, &broker, &requester, &c, &mut client, now).await;
    let (mut reader, mut writer) = client.into_split();
    let flood = tokio::spawn(async move {
        let padding = "h".repeat(1024);
        while write_frame(&mut writer, &json!({"type":"heartbeat","pad":padding}))
            .await
            .is_ok()
        {}
        writer
    });
    // Let the flood fill the runner relay and the host's receive queue.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    runtime
        .host
        .lock()
        .unwrap()
        .event(
            "tenant",
            &event(3, TenantEventKind::Terminal, Some(JOB), None),
            now + 3000,
        )
        .unwrap();
    guest = tokio::task::spawn_blocking(move || {
        write_json(
            &mut guest,
            &json!({"type":"output","job_id":JOB,"seq":1,"data":"aGVsbG8="}),
        )
        .unwrap();
        write_json(&mut guest, &exit_terminal()).unwrap();
        guest
    })
    .await
    .unwrap();
    // Give a host that drops the socket now time to do it before reading.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(read_frame(&mut reader).await.unwrap()["seq"], 1);
    assert_eq!(read_frame(&mut reader).await.unwrap(), exit_terminal());
    assert_eq!(
        read_frame(&mut reader).await.unwrap()["type"],
        "hosted_terminal"
    );
    assert_clean_eof(&mut reader).await;
    flood.abort();
    drop(flood.await);
    drop(reader);
    tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(guest);
}

/// A client that stops reading after the terminal and never closes is bounded
/// by the drain deadline; it is not recorded as delivered, so usage waits for
/// the delivery grace instead.
#[tokio::test(start_paused = true)]
async fn a_client_that_never_closes_is_released_at_the_drain_deadline_without_delivery() {
    let (runtime, fake, broker, requester, c) = fixture();
    let (mut client, server) = tokio::io::duplex(1 << 20);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let now = unix_ms();
    let mut guest = started_relay(&runtime, &fake, &broker, &requester, &c, &mut client, now).await;
    runtime
        .host
        .lock()
        .unwrap()
        .event(
            "tenant",
            &event(3, TenantEventKind::Terminal, Some(JOB), None),
            now + 3000,
        )
        .unwrap();
    write_json(&mut guest, &exit_terminal()).unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap(), exit_terminal());
    assert_eq!(
        read_frame(&mut client).await.unwrap()["type"],
        "hosted_terminal"
    );
    assert_clean_eof(&mut client).await;
    tokio::time::sleep(motor_host::server::CLIENT_DRAIN_DEADLINE / 2).await;
    assert!(!task.is_finished());
    tokio::time::sleep(motor_host::server::CLIENT_DRAIN_DEADLINE).await;
    task.await.unwrap().unwrap();
    let h = runtime.host.lock().unwrap();
    assert!(!h.snapshot.billing[JOB].delivered);
    assert!(h.snapshot.outbox.is_empty());
    drop(client);
}

/// Motor's side of reattaching after the job ended: an attach token for an
/// ended job whose output the runner still holds is relayed to the runner, and
/// the client receives the remaining output, the terminal and the hosted
/// terminal. Today the broker refuses that reattach once usage is settled.
#[tokio::test]
async fn attach_after_the_job_ended_replays_the_rest_through_the_hosted_terminal() {
    let (runtime, fake, broker, requester, mut c) = fixture();
    let now = unix_ms();
    {
        let mut h = runtime.host.lock().unwrap();
        let (id, _) = h.claim(c.clone(), now).unwrap();
        h.delivered(id).unwrap();
        for (seq, kind, at) in [
            (1, TenantEventKind::Admitted, now),
            (2, TenantEventKind::Started, now),
            (3, TenantEventKind::Terminal, now + 3000),
        ] {
            h.event("tenant", &event(seq, kind, Some(JOB), None), at)
                .unwrap();
        }
        h.sample(
            "tenant",
            motor_host::billing::Metrics {
                memory_bytes: 1048576,
                egress_bytes: 0,
            },
        )
        .unwrap();
        h.watermark(JOB, 4).unwrap();
        h.receive_terminal(JOB, exit_terminal(), now + 3100)
            .unwrap();
        h.close(id).unwrap();
        assert!(h.snapshot.billing[JOB].hosted_terminal.is_some());
    }
    c.purpose = motor_lease::Purpose::Attach;
    let (mut client, server) = tokio::io::duplex(1 << 20);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &c).await;
    assert_eq!(
        respond(&mut client, &requester, &c, challenge).await["type"],
        "lease_ok"
    );
    write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
        .await
        .unwrap();
    write_frame(
        &mut client,
        &json!({"type":"attach","job_id":JOB,"from_seq":3}),
    )
    .await
    .unwrap();
    let mut guest = peer(&fake).await;
    tokio::task::spawn_blocking(move || {
        let verified = read_json(&mut guest).unwrap();
        assert_eq!(
            (verified["type"].as_str(), verified["purpose"].as_str()),
            (Some("verified_lease"), Some("attach"))
        );
        assert_eq!(read_json(&mut guest).unwrap()["type"], "hello");
        assert_eq!(read_json(&mut guest).unwrap()["from_seq"], 3);
        write_json(&mut guest, &json!({"type":"hello","protocol_version":1})).unwrap();
        for seq in 3..=4 {
            write_json(
                &mut guest,
                &json!({"type":"output","job_id":JOB,"seq":seq,"data":""}),
            )
            .unwrap();
        }
        write_json(&mut guest, &exit_terminal()).unwrap();
        guest
    })
    .await
    .unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap()["type"], "hello");
    assert_eq!(read_frame(&mut client).await.unwrap()["seq"], 3);
    assert_eq!(read_frame(&mut client).await.unwrap()["seq"], 4);
    assert_eq!(read_frame(&mut client).await.unwrap(), exit_terminal());
    let hosted = read_frame(&mut client).await.unwrap();
    assert_eq!(hosted["billed_vcpu_ms"], 3000);
    assert_clean_eof(&mut client).await;
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn untyped_wake_failure_withdraws_cold_capacity_and_refreshes_the_retry_deadline() {
    let (runtime, fake, broker, requester, claims) = fixture();
    *fake.fail.lock().unwrap() = Some("wake");
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(serve(runtime.clone(), server));
    let challenge = hello(&mut client, &broker, &requester, &claims).await;
    assert_eq!(
        respond(&mut client, &requester, &claims, challenge).await,
        json!({"type":"lease_ok"})
    );
    write_frame(&mut client, &json!({"type":"hello","protocol_version":1}))
        .await
        .unwrap();
    assert_eq!(
        read_frame(&mut client).await.unwrap(),
        json!({"type":"lease_refused","reason":"internal_failure"})
    );
    assert!(task.await.unwrap().is_err());
    let retry_at = {
        let host = runtime.host.lock().unwrap();
        assert!(!host.is_ready("tenant"));
        assert_eq!(host.start_refusal_case("tenant"), Some("initialization"));
        assert_eq!(host.heartbeat(unix_ms(), 0, true).free_vcpus, 0);
        host.start_retry_at("tenant").unwrap()
    };
    assert!(runtime.retry_refused_starts(retry_at).is_err());
    let next = runtime
        .host
        .lock()
        .unwrap()
        .start_retry_at("tenant")
        .unwrap();
    assert_eq!(next, retry_at + motor_host::state::START_RETRY_MS);
    *fake.fail.lock().unwrap() = None;
    runtime.retry_refused_starts(next).unwrap();
    let host = runtime.host.lock().unwrap();
    assert!(host.is_ready("tenant"));
    assert_eq!(host.start_retry_at("tenant"), None);
    assert_eq!(host.heartbeat(unix_ms(), 0, true).free_vcpus, 2);
}

/// CLOUD's `default-memory-lease.json`: four broker replies with the reduced
/// default, burst emission and workspace hashes on, plus one hand-signed
/// overbound token. Each `job_token` is fed to connect-time verification
/// exactly as recorded, with the vector's broker key, host id and registry
/// ceiling. All four cases are accepted, and the enforced limit is the
/// token's stated memory plus its burst. The overbound token is refused for
/// its allowance instead.
#[test]
fn default_memory_lease_vectors_authenticate_with_registry_ceiling() {
    use base64::Engine;
    let vector: Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/default-memory-lease.json"
    ))
    .unwrap();
    let seed_hex = vector["test_only_job_seed_hex"].as_str().unwrap();
    let broker = SigningKey::from_bytes(&std::array::from_fn(|i| {
        u8::from_str_radix(&seed_hex[i * 2..i * 2 + 2], 16).unwrap()
    }));
    let kid = vector["key_id"].as_str().unwrap();
    let host_id = vector["host"]["host_id"].as_str().unwrap();
    let ceiling = vector["host_registry"]["max_job_mem_mib"].as_u64().unwrap();
    let account = format!("acct:{}", vector["account"].as_str().unwrap());
    let mut tenants = BTreeMap::new();
    tenants.insert(
        "warm-vm-1".into(),
        Tenant {
            tenant: "tenant".into(),
            sub: account,
            vcpu_ceiling: vector["host_registry"]["max_job_vcpus"].as_u64().unwrap() as u32,
            max_weight: None,
            guest_ram_mib: ceiling + 2048,
            idle_suspend_s: 60,
            host_floor_bytes: 2147483648,
        },
    );
    let runtime = Runtime::new(
        host_id.into(),
        Host::new(
            tenants,
            Snapshot::default(),
            Box::<MemoryJournal>::default(),
        ),
        Arc::new(Fake::default()),
    );
    runtime
        .keys
        .write()
        .unwrap()
        .refresh(Ok(Jwks {
            keys: vec![JwksKey::from_key(kid, &broker.verifying_key())],
        }))
        .unwrap();
    runtime.host.lock().unwrap().observe_storage(
        Ok(motor_host::capacity::Capacity {
            windows_vm_bytes: 1,
            host_reserve_bytes: 1,
            jobs_min_bytes: 1,
            storage_margin_bytes: 1,
            growth_allowance_bytes: 1,
            tenant_memory_reserve_bytes: 2048 * 1024 * 1024,
        }),
        Ok(u64::MAX),
    );
    // The placed tenant's ceiling is the registry bound the broker clamped the
    // unstated 20-vCPU default to. The unstated cases match the broker's retained
    // default formula; the two stated-memory figures must fit under the ceiling.
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(
            host.stated_memory_ceiling_mib(&host.tenants["warm-vm-1"]),
            Some(ceiling)
        );
    }
    let now = vector["clock_ms"].as_u64().unwrap() / 1000;
    let cases = vector["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 4);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let body: motor_lease::LeaseRequest =
            serde_json::from_value(case["request"]["body"].clone()).unwrap();
        let reply: motor_lease::LeaseResponse =
            serde_json::from_value(case["reply"]["body"].clone()).unwrap();
        let claims: Claims = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(reply.job_token.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        // The connect frame carries the requester key from the vector's
        // request; it must bind the token's confirmation.
        assert!(
            motor_lease::bind_requester(&claims, &body.requester_jwk).is_ok(),
            "{name}"
        );
        let burst = claims.mem_burst_mib.unwrap();
        let limit = claims.mem_mib.checked_add(burst).unwrap();
        println!(
            "case {name}: vcpus={} mem_mib={} mem_burst_mib={burst} limit={limit}",
            claims.vcpus, claims.mem_mib
        );
        // The token's workspace hash matches the request's, and the requester
        // key from the connect frame binds its confirmation.
        assert_eq!(
            claims.workspace_key_hash,
            Some(body.workspace_key_hash.clone()),
            "{name}"
        );
        assert!(
            motor_lease::bind_requester(&claims, &body.requester_jwk).is_ok(),
            "{name}"
        );
        let accepted = runtime
            .authenticate(&reply.job_token, &body.requester_jwk, now)
            .unwrap();
        assert_eq!(accepted.mem_mib, claims.mem_mib, "{name}");
        assert_eq!(accepted.mem_burst_mib, Some(burst), "{name}");
        assert_eq!(
            motor_lease::memory_limit_mib(&accepted),
            Some(limit),
            "{name}"
        );
    }
    // One MiB above the host bound: refused for the allowance, with no limit.
    let token = vector["host_must_refuse"]["job_token"].as_str().unwrap();
    let refused: Claims = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    let jwk: RequesterJwk =
        serde_json::from_value(cases[0]["request"]["body"]["requester_jwk"].clone()).unwrap();
    println!(
        "host_must_refuse: vcpus={} mem_mib={} mem_burst_mib=12289 limit=None",
        refused.vcpus, refused.mem_mib
    );
    assert_eq!(
        runtime.authenticate(token, &jwk, now).unwrap_err().check,
        "mem_burst_mib"
    );
    assert_eq!(motor_lease::memory_limit_mib(&refused), None);
}
