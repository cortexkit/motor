use super::*;
use motor_host::state::jobs::{guest_ram_mib, HostResources};
use motor_host::state::{Admission, Error, LeaseState, Refusal};
use motor_host::store::SqliteJournal;
use motor_lease::memory_limit_mib;
mod heartbeats;
mod residency;
mod storage;

const AT: u64 = NOW * 1000;

fn job(job: &str) -> Claims {
    let mut c = claims(job);
    c.mem_mib = 100;
    c.placement.vm = None;
    c
}

fn configure(mut h: Host, available_mem_mib: u64) -> Host {
    let mut settings = host_settings()[1].clone();
    if let motor_host::config::HostSettings::PerJob(settings) = &mut settings {
        settings.host_reserve_mib = 50;
        settings.boot_reserve_mib = 20;
    }
    h.settings = settings;
    sample(&mut h, available_mem_mib);
    h
}

fn sample(h: &mut Host, available_mem_mib: u64) {
    h.record_host_resources(HostResources {
        at_ms: AT,
        available_mem_mib,
        job_vm_headroom_mib: u64::MAX,
        vcpu_ceiling: 2,
        permit_budget: 4,
    });
}

fn memory_host(available: u64) -> Host {
    configure(
        Host::new(
            settings(),
            Snapshot::default(),
            Box::<MemoryJournal>::default(),
        ),
        available,
    )
}

fn durable_host(path: &std::path::Path, available: u64) -> Host {
    let (journal, snapshot) = SqliteJournal::open(path).unwrap();
    configure(
        Host::new(settings(), snapshot, Box::new(journal)),
        available,
    )
}

fn full(result: Result<(u64, Admission), Error>) {
    assert!(
        matches!(result, Err(Error::Refused(Refusal::HostFull))),
        "{result:?}"
    );
}

fn auth(result: Result<(u64, Admission), Error>) {
    assert!(
        matches!(result, Err(Error::Refused(Refusal::Auth))),
        "{result:?}"
    );
}

fn disk_limit_host() -> Host {
    let mut h = memory_host(100_000);
    h.record_host_resources(HostResources {
        at_ms: AT,
        job_vm_headroom_mib: u64::MAX,
        available_mem_mib: 100_000,
        vcpu_ceiling: 64,
        permit_budget: 256,
    });
    h
}

fn workspace_job(index: u8) -> Claims {
    let mut c = job(&format!("00000000-0000-7000-8000-{index:012x}"));
    c.vcpus = 1;
    c.workspace_key_hash = Some(motor_lease::base64url(&[index; 32]));
    c
}

#[test]
fn job_disk_limit_admits_64th_refuses_new_and_queues_same_workspace() {
    let mut h = disk_limit_host();
    for i in 0..64 {
        let c = workspace_job(i);
        assert_eq!(h.claim(c.clone(), AT).unwrap().1, Admission::Ready);
        h.begin_job_boot(&c.jti).unwrap().unwrap();
    }
    assert_eq!(h.snapshot.per_job.disks.len(), 64);
    let before = h.snapshot.clone();
    full(h.claim(workspace_job(64), AT));
    assert_eq!(h.snapshot, before);
    let warm = h.heartbeat(AT, 0, true).warm;
    assert_eq!(warm.len(), 64);
    assert!(h
        .snapshot
        .per_job
        .disks
        .keys()
        .all(|id| warm.iter().any(|entry| &entry.vm == id && entry.busy)));

    let mut queued = workspace_job(0);
    queued.jti = workspace_job(65).jti;
    assert_eq!(h.claim(queued.clone(), AT).unwrap().1, Admission::Ready);
    assert!(h.begin_job_boot(&queued.jti).unwrap().is_none());
    assert_eq!(h.snapshot.per_job.disks.len(), 64);

    // An idle cached disk still needs a slot when it is used again. Stopping
    // a disk with a queued successor, however, keeps its slot reserved.
    h.job_stopped(&workspace_job(0).jti, false).unwrap();
    full(h.claim(workspace_job(64), AT));
    h.begin_job_boot(&queued.jti).unwrap().unwrap();
    h.job_stopped(&workspace_job(1).jti, false).unwrap();
    let new = workspace_job(64);
    h.claim(new.clone(), AT).unwrap();
    h.begin_job_boot(&new.jti).unwrap().unwrap();
    let mut cached = workspace_job(1);
    cached.jti = workspace_job(66).jti;
    full(h.claim(cached, AT));
}

#[test]
fn queued_workspaces_reserve_disk_slots_before_boot() {
    let mut h = disk_limit_host();
    for i in 0..64 {
        h.claim(workspace_job(i), AT).unwrap();
    }
    assert!(h
        .snapshot
        .per_job
        .disks
        .values()
        .all(|disk| disk.attached_job.is_none()));
    // Each of the 64 fresh claims reserves 100 MiB plus 20 MiB before boot.
    assert_eq!(h.job_free_mem_mib(AT), 92_270);
    let heartbeat = h.heartbeat(AT, h.job_free_mem_mib(AT), true);
    assert_eq!(heartbeat.free_mem_mib, 92_270);
    assert_eq!(heartbeat.queued, 64);
    assert_eq!(heartbeat.running.len(), 64);
    assert_eq!(heartbeat.warm.len(), 64);
    assert!(heartbeat.warm.iter().all(|disk| disk.busy));
    full(h.claim(workspace_job(64), AT));
    for i in 0..64 {
        h.begin_job_boot(&workspace_job(i).jti).unwrap().unwrap();
    }
}

#[test]
fn disk_identity_uses_account_and_hash_ignoring_cold_and_foreign_hints() {
    let mut h = memory_host(10_000);
    h.claim(job(JOB), AT).unwrap();
    let first = h.snapshot.per_job.executions[JOB].disk_id.clone();
    assert!((1..=64).contains(&first.len()));
    assert!(first
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)));
    h.begin_job_boot(JOB).unwrap().unwrap();
    // A cold placement for an existing pair still queues on the same disk.
    assert_eq!(h.claim(job(JOB2), AT).unwrap().1, Admission::Ready);
    assert_eq!(h.snapshot.per_job.executions[JOB2].disk_id, first);
    assert!(h.begin_job_boot(JOB2).unwrap().is_none());

    let mut other_account = job(JOB3);
    other_account.sub.push_str("-other");
    other_account.placement.vm = Some(first.clone());
    h.claim(other_account.clone(), AT).unwrap();
    let second = h.snapshot.per_job.executions[JOB3].disk_id.clone();
    assert_ne!(first, second);
    h.begin_job_boot(JOB3).unwrap().unwrap();

    // A different workspace in the original account cannot attach either disk.
    let fourth = "00000000-0000-7000-8000-000000000004";
    let mut other_hash = job(fourth);
    other_hash.workspace_key_hash = Some(motor_lease::base64url(&[6; 32]));
    other_hash.placement.vm = Some(second.clone());
    h.claim(other_hash, AT).unwrap();
    assert_ne!(h.snapshot.per_job.executions[fourth].disk_id, first);
    assert_ne!(h.snapshot.per_job.executions[fourth].disk_id, second);
    assert_eq!(h.snapshot.per_job.disks.len(), 3);
    assert_eq!(
        h.snapshot.per_job.disks[&first].attached_job.as_deref(),
        Some(JOB)
    );
    h.job_stopped(JOB, false).unwrap();
    h.begin_job_boot(JOB2).unwrap().unwrap();
    assert_eq!(
        h.snapshot.per_job.disks[&first].attached_job.as_deref(),
        Some(JOB2)
    );
    let fifth = "00000000-0000-7000-8000-000000000005";
    let mut foreign_hint = job(fifth);
    foreign_hint.placement.vm = Some(second);
    h.claim(foreign_hint, AT).unwrap();
    assert_eq!(h.snapshot.per_job.executions[fifth].disk_id, first);
    assert!(h.begin_job_boot(fifth).unwrap().is_none());
}

#[test]
fn cache_write_admission_is_persisted_and_not_changed_by_reconnect_or_attach() {
    for admitted in [None, Some(false), Some(true)] {
        let root = cortexkit_test_support::scratch_root();
        std::fs::create_dir_all(&root).unwrap();
        let dir = tempfile::tempdir_in(root).unwrap();
        let mut h = durable_host(dir.path(), 10_000);
        let mut c = job(JOB);
        c.cache_write = admitted;
        let (connection, _) = h.claim(c.clone(), AT).unwrap();
        assert_eq!(h.snapshot.per_job.executions[JOB].claims, c);
        h.close(connection).unwrap();
        drop(h);

        let mut h = durable_host(dir.path(), 10_000);
        assert_eq!(h.snapshot.per_job.executions[JOB].claims, c);
        for purpose in [Purpose::Run, Purpose::Attach] {
            for later in [None, Some(false), Some(true)] {
                let mut reconnect = c.clone();
                reconnect.purpose = purpose;
                reconnect.cache_write = later;
                let (connection, admission) = h.claim(reconnect, AT).unwrap();
                assert_eq!(admission, Admission::Ready);
                assert_eq!(h.snapshot.per_job.executions[JOB].claims, c);
                h.close(connection).unwrap();
            }
        }
        drop(h);
        let (_, snapshot) = SqliteJournal::open(dir.path()).unwrap();
        assert_eq!(snapshot.per_job.executions[JOB].claims, c);
        assert_eq!(snapshot.leases[JOB].claims.cache_write, admitted);
    }
}

#[test]
fn only_the_newest_admitted_run_token_extends_the_persisted_billing_window() {
    let dir = scratch();
    let mut h = durable_host(dir.path(), 10_000);
    h.claim(job(JOB), AT).unwrap();
    let original = job(JOB2);
    let (id, _) = h.claim(original.clone(), AT).unwrap();
    let disk_id = h.snapshot.per_job.executions[JOB2].disk_id.clone();
    let mut newer = original.clone();
    newer.iat += 1;
    newer.exp += 1;
    auth(h.claim(newer.clone(), AT + 1000));
    assert_eq!(h.snapshot.leases[JOB2].claims.exp, original.exp);
    h.close(id).unwrap();

    let (id, _) = h.claim(newer.clone(), AT + 1000).unwrap();
    assert_eq!(h.snapshot.leases[JOB2].claims.exp, newer.exp);
    h.close(id).unwrap();
    let mut attach = newer.clone();
    attach.purpose = Purpose::Attach;
    attach.iat += 1;
    attach.exp += 1;
    h.claim(attach, AT + 2000).unwrap();
    h.claim(original, AT + 2000).unwrap();
    drop(h);

    let h = durable_host(dir.path(), 10_000);
    assert_eq!(h.snapshot.leases[JOB2].claims.exp, newer.exp);
    assert_eq!(h.snapshot.leases[JOB2].claims.max_s, newer.max_s);
    assert_eq!(h.snapshot.per_job.disks[&disk_id].queue, [JOB, JOB2]);
}

#[test]
fn reconnect_uses_recorded_disk_and_rejects_another_account_or_hash() {
    let mut h = memory_host(10_000);
    let (id, _) = h.claim(job(JOB), AT).unwrap();
    let first = h.snapshot.per_job.executions[JOB].disk_id.clone();
    h.begin_job_boot(JOB).unwrap().unwrap();
    h.close(id).unwrap();
    let mut reconnect = job(JOB);
    reconnect.placement.vm = Some("unrelated-disk".into());
    let (id, _) = h.claim(reconnect.clone(), AT).unwrap();
    assert_eq!(h.snapshot.per_job.executions[JOB].disk_id, first);
    assert!(h.begin_job_boot(JOB).unwrap().is_none());
    h.close(id).unwrap();

    for purpose in [Purpose::Run, Purpose::Attach] {
        let mut wrong = reconnect.clone();
        wrong.purpose = purpose;
        wrong.sub.push_str("-other");
        auth(h.claim(wrong, AT));
        let mut wrong = reconnect.clone();
        wrong.purpose = purpose;
        wrong.workspace_key_hash = Some(motor_lease::base64url(&[7; 32]));
        auth(h.claim(wrong, AT));
    }
    assert_eq!(h.snapshot.per_job.disks.len(), 1);
    assert_eq!(h.snapshot.per_job.executions.len(), 1);
}

#[test]
fn attach_never_creates_disk_or_execution_live_ended_or_after_restart() {
    let dir = scratch();
    let mut h = durable_host(dir.path(), 10_000);
    let mut unknown = job(JOB2);
    unknown.purpose = Purpose::Attach;
    auth(h.claim(unknown.clone(), AT));
    assert!(h.snapshot.per_job.is_empty());
    let (id, _) = h.claim(job(JOB), AT).unwrap();
    h.begin_job_boot(JOB).unwrap().unwrap();
    h.close(id).unwrap();
    let mut attach = job(JOB);
    attach.purpose = Purpose::Attach;
    attach.placement.vm = Some("deleted-vm".into());
    let before = h.snapshot.clone();
    let (id, _) = h.claim(attach.clone(), AT).unwrap();
    assert_eq!(h.snapshot, before);
    h.close(id).unwrap();
    // job_stopped is called after VM deletion; replay keeps the execution only.
    h.job_stopped(JOB, false).unwrap();
    assert!(h
        .snapshot
        .per_job
        .disks
        .values()
        .all(|disk| disk.attached_job.is_none()));
    let before = h.snapshot.clone();
    h.claim(attach.clone(), AT).unwrap();
    assert_eq!(h.snapshot, before);
    drop(h);
    let mut h = durable_host(dir.path(), 10_000);
    h.claim(attach, AT).unwrap();
    auth(h.claim(unknown, AT));
    assert_eq!(h.snapshot, before);
    assert!(h.begin_job_boot(JOB).unwrap().is_none());
}

#[test]
fn cancelled_lease_cannot_boot_before_execution_cleanup() {
    let mut h = memory_host(1_000);
    h.claim(job(JOB), AT).unwrap();
    assert!(h.job_boot_disk_ready(JOB));
    h.job_refused(
        JOB,
        serde_json::json!({
            "type":"terminal", "job_id":JOB, "outcome":{"type":"cancelled"},
            "ran":"none", "wall_ms":0, "queue_wait_ms":0, "bundle_bytes":0,
            "tree_hash":null, "workspace_changes":null
        }),
        AT,
    )
    .unwrap();
    assert_eq!(h.snapshot.leases[JOB].state, LeaseState::Ended);
    assert!(!h.snapshot.per_job.executions[JOB].ended);
    let cancelled = h.snapshot.clone();
    assert!(h.begin_job_boot_at(JOB, AT).unwrap().is_none());
    assert_eq!(h.snapshot, cancelled);
    // The claim's 120 MiB stays reserved until execution cleanup, not lease end.
    assert_eq!(h.job_free_mem_mib(AT), 830);
}

#[test]
fn disk_queued_job_leaves_memory_for_another_checkout() {
    let mut h = memory_host(290);
    h.claim(job(JOB), AT).unwrap();
    h.begin_job_boot(JOB).unwrap().unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 120);

    assert_eq!(h.claim(job(JOB2), AT).unwrap().1, Admission::Ready);
    assert!(h.begin_job_boot(JOB2).unwrap().is_none());
    assert_eq!(h.job_free_mem_mib(AT), 120);
    let heartbeat = h.heartbeat(AT, h.job_free_mem_mib(AT), true);
    assert_eq!((heartbeat.free_vcpus, heartbeat.free_mem_mib), (2, 120));
    assert!(heartbeat.running.iter().any(|job| job.job_id == JOB2));
    assert_eq!(heartbeat.warm.len(), 1);
    assert!(heartbeat.warm[0].busy);

    let mut other = job(JOB3);
    other.workspace_key_hash = Some(motor_lease::base64url(&[6; 32]));
    assert_eq!(h.claim(other, AT).unwrap().1, Admission::Ready);
    h.begin_job_boot(JOB3).unwrap().unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 0);
}

#[test]
fn disk_queued_job_waits_for_memory_before_booting() {
    let mut h = memory_host(1_000);
    h.claim(job(JOB), AT).unwrap();
    h.begin_job_boot(JOB).unwrap().unwrap();
    h.job_runner_hello(JOB).unwrap();
    sample(&mut h, 50);
    // Disk contention admits the job even with no memory available now.
    h.claim(job(JOB2), AT).unwrap();
    assert!(h.begin_job_boot(JOB2).unwrap().is_none());
    h.job_stopped(JOB, false).unwrap();

    // Stated memory fits, but the boot reserve must fit too.
    sample(&mut h, 169);
    let waiting = h.snapshot.clone();
    assert!(h.begin_job_boot_at(JOB2, AT).unwrap().is_none());
    assert_eq!(h.snapshot, waiting);
    assert_eq!(h.job_free_mem_mib(AT), 119);

    sample(&mut h, 170);
    let stale = AT + motor_host::state::MEMORY_FRESH_MS + 1;
    assert!(h.begin_job_boot_at(JOB2, stale).unwrap().is_none());
    assert_eq!(h.snapshot, waiting);
    let launch = h.begin_job_boot_at(JOB2, AT).unwrap().unwrap();
    assert!(launch.boot_started);
    assert_eq!(launch.boot_started_at_ms, Some(AT));
    assert_eq!(h.job_free_mem_mib(AT), 0);
    h.job_runner_hello(JOB2).unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 120);
}

#[test]
fn restart_keeps_disk_queued_memory_available() {
    let dir = scratch();
    let mut h = durable_host(dir.path(), 290);
    h.claim(job(JOB), AT).unwrap();
    h.begin_job_boot(JOB).unwrap().unwrap();
    h.claim(job(JOB2), AT).unwrap();
    let saved = h.snapshot.clone();
    drop(h);

    let mut h = durable_host(dir.path(), 290);
    assert_eq!(h.snapshot, saved);
    assert_eq!(h.job_free_mem_mib(AT), 120);
    assert!(!h.snapshot.per_job.executions[JOB2].boot_started);
    assert_eq!(h.claim(job(JOB2), AT).unwrap().1, Admission::Ready);
    assert!(h.begin_job_boot(JOB2).unwrap().is_none());
    assert_eq!(h.job_free_mem_mib(AT), 120);
    h.job_stopped(JOB, false).unwrap();
    h.begin_job_boot(JOB2).unwrap().unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 120);
}

#[test]
fn boot_debits_fixed_sample_durably_before_next_launch() {
    let dir = scratch();
    let mut h = durable_host(dir.path(), 289);
    let mut burst = job(JOB);
    burst.mem_burst_mib = Some(50);
    h.claim(burst, AT).unwrap();
    // Claim-time reservation charges the 120 MiB before launch, excluding burst.
    assert_eq!(h.job_free_mem_mib(AT), 119);
    h.begin_job_boot(JOB).unwrap().unwrap();
    // 289 available - 50 host - (100 stated + 20 boot) = 119, not 169 or 69.
    assert_eq!(h.job_free_mem_mib(AT), 119);
    assert_eq!(h.snapshot.per_job.executions[JOB].memory_debit_mib, 120);
    h.claim(job(JOB2), AT).unwrap();
    let mut other = job(JOB3);
    other.workspace_key_hash = Some(motor_lease::base64url(&[6; 32]));
    full(h.claim(other.clone(), AT));
    assert_eq!(h.snapshot.per_job.executions.len(), 2);
    let saved = h.snapshot.clone();
    drop(h);
    let mut h = durable_host(dir.path(), 289);
    assert_eq!(h.snapshot, saved);
    assert_eq!(h.job_free_mem_mib(AT), 119);
    full(h.claim(other.clone(), AT));
    sample(&mut h, 290);
    h.claim(other, AT).unwrap();
    // The other checkout reserves the remaining 120 MiB as soon as it is claimed.
    assert_eq!(h.job_free_mem_mib(AT), 0);
    h.begin_job_boot(JOB3).unwrap().unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 0);
    assert_eq!(h.snapshot.per_job.disks.len(), 2);
    assert_eq!(
        h.snapshot.per_job.disks[&h.snapshot.per_job.executions[JOB].disk_id].queue,
        [JOB, JOB2]
    );
}

#[test]
fn only_booting_debits_end_once_on_hello() {
    let mut h = memory_host(1_000);
    h.claim(job(JOB), AT).unwrap();
    h.claim(job(JOB2), AT).unwrap();
    // Only the first claim reserves 120 MiB; its same-disk waiter reserves none.
    assert_eq!(h.job_free_mem_mib(AT), 830);
    assert!(h.job_runner_hello(JOB2).is_err());
    h.begin_job_boot(JOB).unwrap().unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 830);
    h.job_runner_hello(JOB).unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 950);
    h.job_runner_hello(JOB).unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 950);
    assert!(h.begin_job_boot(JOB2).unwrap().is_none());
    h.job_stopped(JOB, false).unwrap();
    h.begin_job_boot(JOB2).unwrap().unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 830);
    h.job_runner_hello(JOB2).unwrap();
    assert_eq!(h.job_free_mem_mib(AT), 950);
}

#[test]
fn restart_before_and_after_launch_never_authorizes_a_second_execution() {
    let dir = scratch();
    let mut h = durable_host(dir.path(), 10_000);
    h.claim(job(JOB), AT).unwrap();
    let disk = h.snapshot.per_job.executions[JOB].disk_id.clone();
    drop(h);
    // Crash after admission, before launch: resume the one recorded execution.
    let mut h = durable_host(dir.path(), 10_000);
    h.claim(job(JOB), AT).unwrap();
    let launch = h.begin_job_boot(JOB).unwrap().unwrap();
    assert_eq!(launch.disk_id, disk);
    assert!(launch.boot_started);
    drop(h);
    // Crash after the authorization committed, even before the helper replied:
    // adoption/settlement is required instead of another launch.
    let mut h = durable_host(dir.path(), 10_000);
    h.claim(job(JOB), AT).unwrap();
    assert!(h.begin_job_boot(JOB).unwrap().is_none());
    assert_eq!(h.snapshot.per_job.executions.len(), 1);
    assert_eq!(h.snapshot.per_job.disks.len(), 1);
    h.job_runner_hello(JOB).unwrap();
    drop(h);
    let mut h = durable_host(dir.path(), 10_000);
    assert_eq!(h.job_free_mem_mib(AT), 9_950);
    assert!(h.begin_job_boot(JOB).unwrap().is_none());
}

#[test]
fn permits_include_overcommit_and_queued_jobs_and_are_released_only_on_stop() {
    let mut h = memory_host(10_000);
    let mut c = job(JOB);
    c.vcpus = 2;
    h.claim(c, AT).unwrap();
    let mut c = job(JOB2);
    c.vcpus = 2;
    h.claim(c, AT).unwrap();
    full(h.claim(job(JOB3), AT));
    h.begin_job_boot(JOB).unwrap().unwrap();
    h.job_runner_hello(JOB).unwrap();
    full(h.claim(job(JOB3), AT));
    h.job_stopped(JOB, false).unwrap();
    h.claim(job(JOB3), AT).unwrap();
    let mut c = job("00000000-0000-7000-8000-000000000004");
    c.vcpus = 3;
    full(h.claim(c, AT));
}

#[test]
fn slightly_ahead_memory_sample_keeps_admission_capacity() {
    let mut h = memory_host(1_000);
    assert_eq!(h.job_free_mem_mib(AT - 500), 950);
    // A caller that captured its clock seconds before another thread published
    // the sample still sees capacity.
    assert_eq!(h.job_free_mem_mib(AT - 5_000), 950);
    assert_eq!(h.claim(job(JOB), AT - 500).unwrap().1, Admission::Ready);
}

#[test]
fn missing_stale_or_far_future_memory_samples_refuse_without_reservations() {
    let mut h = memory_host(1_000);
    full(h.claim(job(JOB), AT + motor_host::state::MEMORY_FRESH_MS + 1));
    full(h.claim(job(JOB), AT - motor_host::state::MEMORY_FRESH_MS - 1));
    assert!(h.snapshot.per_job.is_empty());
    let mut h = configure(
        Host::new(
            settings(),
            Snapshot::default(),
            Box::<MemoryJournal>::default(),
        ),
        1000,
    );
    // A restarted host must take a trusted host sample before accepting work.
    let snapshot = h.snapshot.clone();
    h = Host::new(
        host_settings()[1].clone(),
        snapshot,
        Box::<MemoryJournal>::default(),
    );
    full(h.claim(job(JOB), AT));
    assert!(h.snapshot.per_job.is_empty());
}

#[test]
fn quarantine_refuses_new_run_but_not_its_recorded_execution_reconnect() {
    let dir = scratch();
    let mut h = durable_host(dir.path(), 10_000);
    let (id, _) = h.claim(job(JOB), AT).unwrap();
    h.begin_job_boot(JOB).unwrap().unwrap();
    h.close(id).unwrap();
    h.job_stopped(JOB, true).unwrap();
    drop(h);
    let mut h = durable_host(dir.path(), 10_000);
    full(h.claim(job(JOB2), AT));
    assert_eq!(h.claim(job(JOB), AT).unwrap().1, Admission::Ready);
    let mut attach = job(JOB);
    attach.purpose = Purpose::Attach;
    h.claim(attach, AT).unwrap();
    assert!(h.begin_job_boot(JOB).unwrap().is_none());
}

#[test]
fn failed_transaction_publishes_no_identity_queue_debit_or_launch() {
    struct FailedJournal;
    impl Journal for FailedJournal {
        fn store(&mut self, _: &Snapshot) -> std::io::Result<()> {
            Err(std::io::Error::other("injected fsync failure"))
        }
    }
    let mut h = memory_host(1_000);
    h.replace_journal(Box::new(FailedJournal));
    assert!(matches!(h.claim(job(JOB), AT), Err(Error::Journal(_))));
    assert!(h.snapshot.per_job.is_empty());
    assert_eq!(h.job_free_mem_mib(AT), 950);
    assert!(h.begin_job_boot(JOB).is_err());

    h.replace_journal(Box::<MemoryJournal>::default());
    h.claim(job(JOB), AT).unwrap();
    let before = h.snapshot.clone();
    h.replace_journal(Box::new(FailedJournal));
    assert!(matches!(h.begin_job_boot(JOB), Err(Error::Journal(_))));
    assert_eq!(h.snapshot, before);
    h.replace_journal(Box::<MemoryJournal>::default());
    h.begin_job_boot(JOB).unwrap().unwrap();
    h.replace_journal(Box::new(FailedJournal));
    assert!(h.job_runner_hello(JOB).is_err());
    assert_eq!(h.job_free_mem_mib(AT), 830);
}

#[test]
fn guest_ram_rounds_limit_up_after_contract_burst_not_admission_debit() {
    for (stated, burst, limit, ram) in [
        (1, None, 1, 2),
        (2, None, 2, 3),
        (3, None, 3, 4),
        (5, Some(2), 7, 10),
        (16_385, Some(8192), 24_577, 32_770),
        (32_768, Some(8192), 40_960, 54_614),
    ] {
        let mut c = job(JOB);
        c.mem_mib = stated;
        c.mem_burst_mib = burst;
        assert_eq!(memory_limit_mib(&c), Some(limit));
        assert_eq!(guest_ram_mib(&c), Some(ram));
        let mut h = memory_host(100_000);
        h.claim(c, AT).unwrap();
        let execution = &h.snapshot.per_job.executions[JOB];
        assert_eq!(execution.guest_ram_mib, ram);
        assert_eq!(execution.memory_debit_mib, stated + 20);
    }
    let mut c = job(JOB);
    c.mem_burst_mib = Some(u64::MAX);
    assert_eq!(memory_limit_mib(&c), None);
    c.mem_mib = u64::MAX;
    assert_eq!(memory_limit_mib(&c), None);
    c.mem_burst_mib = None;
    assert_eq!(guest_ram_mib(&c), None);
}

#[test]
fn smaller_default_debits_less_memory_at_the_same_limit_and_guest_ram() {
    for (stated, burst) in [(12_288, 12_288), (16_384, 8192)] {
        let mut h = disk_limit_host();
        let mut c = job(JOB);
        c.vcpus = 8;
        c.mem_mib = stated;
        c.mem_burst_mib = Some(burst);
        let before = h.job_free_mem_mib(AT);
        h.claim(c, AT).unwrap();
        assert_eq!(before - h.job_free_mem_mib(AT) - 20, stated);
        let launch = h.begin_job_boot(JOB).unwrap().unwrap();
        assert_eq!(memory_limit_mib(&launch.claims), Some(24_576));
        assert_eq!(launch.guest_ram_mib, 32_768);
        assert_eq!(launch.memory_debit_mib, stated + 20);
    }
}

#[test]
fn invalid_burst_cannot_be_admitted_or_booted() {
    let mut h = disk_limit_host();
    let mut c = job(JOB);
    c.vcpus = 8;
    c.mem_mib = 12_288;
    c.mem_burst_mib = Some(12_289);
    let before = h.job_free_mem_mib(AT);
    full(h.claim(c.clone(), AT));
    assert_eq!(h.job_free_mem_mib(AT), before);
    assert!(h.snapshot.per_job.executions.is_empty());

    c.mem_burst_mib = Some(12_288);
    h.claim(c, AT).unwrap();
    // Simulate an invalid recorded claim that did not pass the admission check.
    let execution = h.snapshot.per_job.executions.get_mut(JOB).unwrap();
    execution.claims.mem_burst_mib = Some(12_289);
    assert!(matches!(
        h.begin_job_boot(JOB),
        Err(Error::Refused(Refusal::Auth))
    ));
    assert!(!h.snapshot.per_job.executions[JOB].boot_started);
}

#[test]
fn hashless_run_and_attach_cannot_enter_job_admission_ledger() {
    let mut h = memory_host(1_000);
    for purpose in [Purpose::Run, Purpose::Attach] {
        let mut c = job(JOB);
        c.purpose = purpose;
        c.workspace_key_hash = None;
        auth(h.claim(c, AT));
    }
    assert!(h.snapshot.leases.is_empty());
    assert!(h.snapshot.per_job.is_empty());
}
