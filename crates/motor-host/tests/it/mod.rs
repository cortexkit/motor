mod admission;
mod admission_capacity;
mod billing;
#[cfg(target_os = "linux")]
mod broker;
mod capacity;
mod claim_log;
mod closure;
mod drain;
mod enroll;
#[cfg(target_os = "linux")]
mod have_record;
mod helper;
mod job_admission;
#[cfg(target_os = "linux")]
mod job_contract;
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
))]
mod local_runner;
mod replacement;
mod resize;
#[cfg(target_os = "linux")]
mod resize_operator;
mod rollback;
mod store;
mod transport;

use motor_host::journal::{FileJournal, Journal};
use motor_host::state::{Host, Snapshot, Tenant};
use motor_lease::{Claims, Confirmation, Placement, Purpose};
use motor_protocol::{RefusedCause, TenantEvent, TenantEventKind};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const NOW: u64 = 1_800_000_000;
const JOB: &str = "00000000-0000-7000-8000-000000000001";
const JOB2: &str = "00000000-0000-7000-8000-000000000002";
const JOB3: &str = "00000000-0000-7000-8000-000000000003";

fn claims(job: &str) -> Claims {
    Claims {
        cache_write: None,
        mem_burst_mib: None,
        workspace_key_hash: Some(motor_lease::base64url(&[5; 32])),
        iss: motor_lease::ISSUER.into(),
        aud: "host".into(),
        jti: job.into(),
        sub: "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        purpose: Purpose::Run,
        iat: NOW,
        exp: NOW + 300,
        vcpus: 1,
        mem_mib: 16_384,
        platform: "linux-x64".into(),
        net: false,
        placement: Placement {
            host: "host".into(),
            vm: Some("vm".into()),
        },
        max_s: 30,
        cnf: Confirmation {
            jkt: motor_lease::base64url(&[1; 32]),
        },
    }
}
fn tenants() -> BTreeMap<String, Tenant> {
    BTreeMap::from([(
        "vm".into(),
        Tenant {
            tenant: "tenant".into(),
            sub: claims(JOB).sub,
            vcpu_ceiling: 2,
            max_weight: None,
            guest_ram_mib: 18432,
            idle_suspend_s: 60,
            host_floor_bytes: 2147483648,
        },
    )])
}
#[derive(Default)]
struct MemoryJournal(Arc<Mutex<Vec<Snapshot>>>);
impl Journal for MemoryJournal {
    fn store(&mut self, snapshot: &Snapshot) -> std::io::Result<()> {
        self.0.lock().unwrap().push(snapshot.clone());
        Ok(())
    }
}
fn host() -> Host {
    Host::new(
        tenants(),
        Snapshot::default(),
        Box::<MemoryJournal>::default(),
    )
}

fn host_settings() -> [motor_host::config::HostSettings; 2] {
    use motor_host::config::{HostSettings, PerJobSettings};
    [
        HostSettings::Tenant,
        HostSettings::PerJob(PerJobSettings {
            fork_checkouts: false,
            vcpu_ceiling: 2,
            permit_budget: 4,
            host_reserve_mib: 1024,
            critical_free_mib: 10,
            boot_reserve_mib: 256,
            per_vm_overhead_mib: 128,
            unused_memory_hold_percent: 0,
            reclaim_timeout_ms: 5000,
            hysteresis_mib: 512,
            workspace_disk_cap_bytes: 10737418240,
            workspace_growth_reservation_bytes: 10737418240,
            boot_deadline_ms: 30000,
            recovery_timeout_ms: 120000,
            exit_evidence_bound_ms: 10000,
            teardown_timeout_ms: 5000,
        }),
    ]
}
fn event(
    seq: u64,
    kind: TenantEventKind,
    job: Option<&str>,
    cause: Option<RefusedCause>,
) -> TenantEvent {
    TenantEvent {
        event_seq: seq,
        event: kind,
        jti: job.map(|s| s.parse().unwrap()),
        cause,
        setup: None,
        mem_peak_mib: None,
        mem_working_peak_mib: None,
        mem_over_mib_ms: None,
        remote_cache_totals: None,
        mirror_refs: None,
    }
}
fn disk_host(path: &std::path::Path) -> Host {
    let (journal, snapshot) = FileJournal::open(path).unwrap();
    Host::new(tenants(), snapshot, Box::new(journal))
}

fn scratch() -> tempfile::TempDir {
    let root = cortexkit_test_support::scratch_root();
    std::fs::create_dir_all(&root).unwrap();
    tempfile::tempdir_in(root).unwrap()
}
