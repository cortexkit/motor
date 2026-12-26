//! The storage refusal latch and the capacity file motor-host reads its margin
//! from.
use super::*;
use anyhow::Result;
use motor_host::broker::Heartbeats;
use motor_host::capacity::{self, Capacity};
use motor_host::helper::Control;
use motor_host::server::Runtime;
use motor_host::state::jobs::HostResources;
use motor_host::wire::heartbeat_violation;
use std::os::unix::fs::PermissionsExt;

const GIB: u64 = 1 << 30;
/// The free space below which the host takes no new work, and the free space
/// it needs before it takes work again.
const THRESHOLD: u64 = 8 * GIB;
const RELEASE: u64 = 16 * GIB;

fn capacity_values() -> Capacity {
    Capacity {
        windows_vm_bytes: 16 * GIB,
        host_reserve_bytes: 6 * GIB,
        jobs_min_bytes: 24 * GIB,
        storage_margin_bytes: THRESHOLD,
        growth_allowance_bytes: 64 * GIB,
        tenant_memory_reserve_bytes: 2 * GIB,
    }
}

/// A per-job host with four free vCPUs that enforces the storage refusal.
fn job_host() -> Host {
    let mut h = Host::new(
        host_settings()[1].clone(),
        Snapshot::default(),
        Box::<MemoryJournal>::default(),
    );
    h.record_host_resources(HostResources {
        at_ms: NOW * 1000,
        job_vm_headroom_mib: u64::MAX,
        available_mem_mib: 100_000,
        vcpu_ceiling: 2,
        permit_budget: 4,
    });
    h.enforce_storage();
    h
}

fn observe(h: &mut Host, free: u64) {
    h.observe_storage(Ok(capacity_values()), Ok(free));
}

fn free_vcpus(h: &Host) -> u64 {
    let heartbeat = h.heartbeat(NOW * 1000, 0, true);
    assert_eq!(heartbeat_violation(&heartbeat), None);
    heartbeat.free_vcpus
}

thread_local! {
    static CAPTURED: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}
/// Appends to the calling thread's capture buffer.
struct ThreadBuffer;
impl std::io::Write for ThreadBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        CAPTURED.with(|captured| captured.borrow_mut().extend_from_slice(bytes));
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
/// The capture subscriber shared by every test in this file. While exactly
/// one subscriber is registered, tracing decides a log statement's interest
/// from whichever thread first reaches it, so a statement first reached on a
/// thread without a subscriber stays disabled for every thread. Two
/// subscribers that are never dropped keep that shortcut off for the rest of
/// the test run; `Logs::capture` also rebuilds interest, re-enabling any
/// statement disabled before they existed.
fn capture_dispatch() -> &'static tracing::Dispatch {
    static DISPATCH: std::sync::OnceLock<(tracing::Dispatch, tracing::Dispatch)> =
        std::sync::OnceLock::new();
    &DISPATCH
        .get_or_init(|| {
            let capture = tracing::Dispatch::new(motor_protocol::logging::LineSubscriber::new(
                "[host]",
                ThreadBuffer,
            ));
            let spare = tracing::Dispatch::new(motor_protocol::logging::LineSubscriber::new(
                "[host]",
                std::io::sink(),
            ));
            (capture, spare)
        })
        .0
}
/// Captures the log lines the calling thread (one test) emits inside
/// `capture`. Each test starts with an empty buffer.
struct Logs;
impl Logs {
    fn new() -> Self {
        CAPTURED.with(|captured| captured.borrow_mut().clear());
        Self
    }
    fn capture<T>(&self, f: impl FnOnce() -> T) -> T {
        tracing::dispatcher::with_default(capture_dispatch(), || {
            tracing::callsite::rebuild_interest_cache();
            f()
        })
    }
    fn text(&self) -> String {
        CAPTURED.with(|captured| String::from_utf8(captured.borrow().clone()).unwrap())
    }
    fn count(&self, name: &str) -> usize {
        self.text().lines().filter(|l| l.contains(name)).count()
    }
}

#[test]
fn storage_latch_sets_one_byte_below_the_threshold_and_releases_only_after_the_margin() {
    let logs = Logs::new();
    let mut h = job_host();
    // A host starts latched: nothing is offered before a probe.
    assert!(h.storage_refusing());
    assert_eq!(free_vcpus(&h), 0);
    logs.capture(|| observe(&mut h, RELEASE - 1));
    assert!(h.storage_refusing());
    logs.capture(|| observe(&mut h, RELEASE));
    assert!(!h.storage_refusing());
    assert_eq!(logs.count("host_storage_recovered"), 1);
    assert_eq!(free_vcpus(&h), 4);
    // Exactly the threshold is not below it.
    logs.capture(|| observe(&mut h, THRESHOLD));
    assert!(!h.storage_refusing());

    logs.capture(|| observe(&mut h, THRESHOLD - 1));
    assert!(h.storage_refusing());
    assert_eq!(free_vcpus(&h), 0);
    // One log per transition, however often the low reading repeats.
    logs.capture(|| {
        observe(&mut h, THRESHOLD - 1);
        observe(&mut h, THRESHOLD + 1);
        observe(&mut h, THRESHOLD - 1);
        observe(&mut h, RELEASE - 1);
    });
    assert_eq!(logs.count("host_storage_low"), 1, "{}", logs.text());
    assert!(h.storage_refusing());
    logs.capture(|| observe(&mut h, RELEASE));
    assert!(!h.storage_refusing());
    assert_eq!(free_vcpus(&h), 4);
}

#[test]
fn restarted_host_between_threshold_and_release_still_refuses() {
    let logs = Logs::new();
    let mut h = job_host();
    logs.capture(|| observe(&mut h, THRESHOLD + 1));
    assert!(h.storage_refusing());
    assert_eq!(free_vcpus(&h), 0);
    // Above the threshold is not low, so nothing is logged yet.
    assert_eq!(logs.count("host_storage_low"), 0);
}

/// A probe that fails sets the latch, both on a host that starts latched and
/// on one whose latch had cleared, logs the failure once, and clears only at
/// the release point.
fn failed_probe_fails_closed(capacity: Result<Capacity, String>, free: Result<u64, String>) {
    let detail = match (&capacity, &free) {
        (Err(detail), _) | (_, Err(detail)) => detail.clone(),
        _ => unreachable!("a failed probe"),
    };
    let logs = Logs::new();
    let mut h = job_host();
    logs.capture(|| h.observe_storage(capacity.clone(), free.clone()));
    assert!(h.storage_refusing());
    assert!(logs.text().contains(&detail), "{}", logs.text());
    assert_eq!(logs.count("host_storage_low"), 1);
    observe(&mut h, RELEASE);
    assert!(!h.storage_refusing());
    // A released latch sets again on the next failed probe.
    logs.capture(|| h.observe_storage(capacity, free));
    assert!(h.storage_refusing());
    assert_eq!(free_vcpus(&h), 0);
    assert_eq!(logs.count("host_storage_low"), 2, "{}", logs.text());
    // After a failed probe the latch clears only at the release point.
    observe(&mut h, RELEASE - 1);
    assert!(h.storage_refusing());
    observe(&mut h, RELEASE);
    assert!(!h.storage_refusing());
}

#[test]
fn failed_free_space_probe_refuses_until_the_release_point() {
    failed_probe_fails_closed(Ok(capacity_values()), Err("statvfs failed".to_owned()));
}

#[test]
fn invalid_capacity_file_refuses_until_the_release_point() {
    failed_probe_fails_closed(Err("capacity.json missing".to_owned()), Ok(u64::MAX));
}

/// The host measurements the heartbeat publisher reads.
#[derive(Default)]
struct Probe {
    capacity: Mutex<Option<Capacity>>,
    free: Mutex<Option<u64>>,
}
impl Control for Probe {
    fn host_available_mib(&self) -> Result<u64> {
        Ok(100_000)
    }
    fn job_vm_headroom_mib(&self) -> Result<u64> {
        Ok(100_000)
    }
    fn online_cpus(&self) -> Result<u32> {
        Ok(4)
    }
    fn available_bytes(&self) -> Result<u64> {
        self.free
            .lock()
            .unwrap()
            .ok_or_else(|| anyhow::anyhow!("statvfs failed"))
    }
    fn capacity(&self) -> Result<Capacity> {
        self.capacity
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("capacity.json missing"))
    }
}

fn last_heartbeat(runtime: &Runtime) -> motor_lease::Heartbeat {
    let host = runtime.host.lock().unwrap();
    let request = host
        .snapshot
        .outbox
        .iter()
        .rev()
        .find(|r| r.path.ends_with("/heartbeat"))
        .expect("queued heartbeat");
    serde_json::from_slice(&request.body).unwrap()
}

#[test]
fn heartbeats_continue_while_latched() {
    let probe = Arc::new(Probe::default());
    let runtime = Runtime::new("host".into(), job_host(), probe.clone());
    let mut publisher = Heartbeats::new(runtime.clone());
    let t0 = NOW * 1000;
    // No capacity file: latched, but the heartbeat is still queued.
    publisher.step(t0).unwrap();
    let heartbeat = last_heartbeat(&runtime);
    assert_eq!(heartbeat.free_vcpus, 0);
    assert_eq!(heartbeat_violation(&heartbeat), None);

    *probe.capacity.lock().unwrap() = Some(capacity_values());
    *probe.free.lock().unwrap() = Some(RELEASE);
    publisher.step(t0 + 1).unwrap();
    assert_eq!(last_heartbeat(&runtime).free_vcpus, 4);

    // Free space below the threshold latches again; heartbeats go on.
    *probe.free.lock().unwrap() = Some(THRESHOLD - 1);
    publisher.step(t0 + 2).unwrap();
    let heartbeat = last_heartbeat(&runtime);
    assert_eq!(heartbeat.free_vcpus, 0);
    assert_eq!(heartbeat_violation(&heartbeat), None);
    assert!(runtime.host.lock().unwrap().storage_refusing());
}

#[test]
fn capacity_file_must_be_complete_owned_and_protected() {
    let directory = scratch();
    let path = directory.path().join("capacity.json");
    let me = std::fs::metadata(directory.path()).unwrap();
    let uid = std::os::unix::fs::MetadataExt::uid(&me);
    let good = r#"{"windows_vm_bytes":17179869184,"host_reserve_bytes":6442450944,"jobs_min_bytes":25769803776,"storage_margin_bytes":8589934592,"growth_allowance_bytes":68719476736,"tenant_memory_reserve_bytes":2147483648}"#;
    let write = |body: &str, mode: u32| {
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    write(good, 0o644);
    assert_eq!(capacity::read(&path, uid).unwrap(), capacity_values());
    assert!(capacity::read(&path, uid.wrapping_add(1)).is_err());
    for mode in [0o664, 0o646, 0o666] {
        write(good, mode);
        assert!(capacity::read(&path, uid).is_err(), "{mode:o}");
    }
    write(good, 0o600);
    let link = directory.path().join("link.json");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(capacity::read(&link, uid).is_err());
    assert!(capacity::read(&directory.path().join("absent.json"), uid).is_err());
    for body in [
        String::new(),
        "{".into(),
        "[]".into(),
        good.replace(",\"tenant_memory_reserve_bytes\":2147483648", ""),
        good.replace('}', ",\"extra_bytes\":1}"),
        good.replace("8589934592", "8589934592.0"),
        good.replace("8589934592", "-1"),
        good.replace("8589934592", "\"8589934592\""),
        good.replace("8589934592", "18446744073709551616"),
        good.replace("25769803776", "0"),
        good.replace("17179869184", "18446744073709551615"),
        good.replace('}', ",\"storage_margin_bytes\":1}"),
    ] {
        write(&body, 0o644);
        assert!(capacity::read(&path, uid).is_err(), "{body}");
    }
}
