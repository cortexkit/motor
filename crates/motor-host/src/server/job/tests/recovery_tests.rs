use super::*;
use crate::state::jobs::recovery::{Phase, Retries};
use crate::state::jobs::WorkspaceDisk;

fn unclean(runtime: &Arc<Runtime>) -> String {
    let id = claim(runtime, &claims(JOB));
    let mut host = runtime.host.lock().unwrap();
    let e = host.begin_job_boot(JOB).unwrap().unwrap();
    host.delivered(id).unwrap();
    host.job_started(JOB, unix_ms()).unwrap();
    let event = serde_json::from_value(json!({"event_seq":1,"event":"mirror_refs","mirror_refs":{
        "imported":true,"refs":[{"repository":"/repo","reference":"refs/snapshots/held","commit":"held"}]}})).unwrap();
    host.event(JOB, &event, unix_ms()).unwrap();
    assert_eq!(host.snapshot.per_job.disks[&e.disk_id].have.len(), 1);
    host.job_stop_intent(JOB, true).unwrap();
    assert!(host.snapshot.per_job.disks[&e.disk_id].quarantined);
    host.job_stopped(JOB, true).unwrap();
    e.disk_id
}

fn restart(runtime: Arc<Runtime>, fake: Arc<Fake>, storage: Arc<Storage>) -> Arc<Runtime> {
    let settings = runtime.host.lock().unwrap().settings.clone();
    drop(runtime);
    let (journal, snapshot) = crate::journal::FileJournal::open(storage.root.path()).unwrap();
    let mut host = Host::new(settings, snapshot, Box::new(journal));
    host.record_host_resources(HostResources {
        at_ms: unix_ms(),
        job_vm_headroom_mib: u64::MAX,
        available_mem_mib: 1000,
        vcpu_ceiling: 2,
        permit_budget: 4,
    });
    Runtime::with_job_resources("host".into(), host, fake, storage)
}

/// Waits until no thread works on a recovery any more.
fn settled(runtime: &Runtime) {
    let began = std::time::Instant::now();
    while !runtime.recovery_work.lock().unwrap().is_empty() {
        assert!(began.elapsed() < STUCK, "a recovery step is stuck");
        std::thread::yield_now();
    }
}

/// One tick, and the helper work it started.
fn tick(runtime: &Arc<Runtime>, now_ms: u64) {
    runtime.tick_recoveries(now_ms).unwrap();
    settled(runtime);
}

/// Makes the next check without an answer the last one.
fn no_retries_left(runtime: &Runtime, disk: &str) {
    let mut host = runtime.host.lock().unwrap();
    let disk = host.snapshot.per_job.disks.get_mut(disk).unwrap();
    disk.recovery_retries = Some(Retries {
        failed: 3,
        timed_out: 1,
        not_before_ms: None,
    });
}

/// A tick at `now_ms`, for which the host has just measured its free memory and
/// processors. Without a fresh measurement it starts no check.
fn tick_at(runtime: &Arc<Runtime>, now_ms: u64) {
    let resources = HostResources {
        at_ms: now_ms,
        job_vm_headroom_mib: u64::MAX,
        available_mem_mib: 1000,
        vcpu_ceiling: 2,
        permit_budget: 4,
    };
    let mut host = runtime.host.lock().unwrap();
    host.record_host_resources(resources);
    drop(host);
    tick(runtime, now_ms);
}

/// Ticks at `now_ms` until the disk has no check left to end or start.
async fn checked_at(runtime: &Arc<Runtime>, disk: &str, now_ms: u64) -> WorkspaceDisk {
    tokio::time::timeout(Duration::from_secs(10), async {
        tick_at(runtime, now_ms);
        loop {
            tick_at(runtime, now_ms);
            let host = runtime.host.lock().unwrap();
            let disk = host.snapshot.per_job.disks[disk].clone();
            drop(host);
            if disk.recovery.is_none() {
                return disk;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap()
}

fn deleted(fake: &Fake) -> bool {
    let calls = fake.calls.lock().unwrap();
    calls.iter().any(|call| call.starts_with("delete:"))
}

async fn finish(runtime: &Arc<Runtime>, disk: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            runtime.tick_recoveries(unix_ms()).unwrap();
            if !runtime.host.lock().unwrap().snapshot.per_job.disks[disk].quarantined {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unclean_mark_refuses_claim_and_keeps_warm_busy_across_restart_and_capacity_wait() {
    let (runtime, fake, storage) = fixture();
    let disk = unclean(&runtime);
    let runtime = restart(runtime, fake, storage);
    let mut host = runtime.host.lock().unwrap();
    host.record_host_resources(HostResources {
        at_ms: unix_ms(),
        job_vm_headroom_mib: u64::MAX,
        available_mem_mib: 50,
        vcpu_ceiling: 2,
        permit_budget: 4,
    });
    host.reserve_recovery(&disk, unix_ms()).unwrap();
    assert!(host.snapshot.per_job.disks[&disk].recovery.is_none());
    assert!(matches!(
        host.claim(claims(JOB2), unix_ms()),
        Err(crate::state::Error::Refused(
            crate::state::Refusal::HostFull
        ))
    ));
    assert!(host.heartbeat(unix_ms(), 0, true).warm[0].busy);
    assert!(host.snapshot.per_job.disks[&disk].quarantined);
}

#[tokio::test]
async fn killed_started_job_recovers_without_lease_before_next_workspace_boot() {
    let (runtime, fake, storage) = fixture();
    let id = claim(&runtime, &claims(JOB));
    let disk = {
        let mut host = runtime.host.lock().unwrap();
        let e = host.begin_job_boot(JOB).unwrap().unwrap();
        host.delivered(id).unwrap();
        host.job_started(JOB, unix_ms()).unwrap();
        e.disk_id
    };
    claim(&runtime, &claims(JOB2));
    assert!(runtime
        .host
        .lock()
        .unwrap()
        .begin_job_boot(JOB2)
        .unwrap()
        .is_none());
    fake.exits
        .lock()
        .unwrap()
        .push(motor_vm_helper::job::ExitReport {
            job_id: JOB.into(),
            oom_kill: 0,
            egress_bytes: None,
        });
    runtime.collect_job_exits(unix_ms()).unwrap();
    assert!(runtime.host.lock().unwrap().snapshot.per_job.disks[&disk].quarantined);
    storage.recovery_available.store(true, Ordering::Release);
    finish(&runtime, &disk).await;
    let host = runtime.host.lock().unwrap();
    assert_eq!(host.snapshot.leases.len(), 2);
    assert_eq!(
        host.snapshot.per_job.disks[&disk]
            .recovery_result
            .as_deref(),
        Some("repaired")
    );
    assert!(host.snapshot.per_job.disks[&disk].have.is_empty());
    drop(host);
    let start = fake.recovery_starts.lock().unwrap()[0].clone();
    assert_eq!(start.kind, motor_vm_helper::job::VmKind::Recovery);
    assert_eq!(start.vcpus, 1);
    assert_eq!(start.burst_mib, None);
    let request = serde_json::to_value(start).unwrap();
    for key in ["nonce", "keys", "lease", "caller", "tap_index"] {
        assert!(request.get(key).is_none());
    }
    assert!(runtime
        .host
        .lock()
        .unwrap()
        .begin_job_boot(JOB2)
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn recovery_timeout_counts_from_start_stops_deletes_and_next_job_has_fresh_disk() {
    let (runtime, fake, storage) = fixture();
    let disk = unclean(&runtime);
    // This is the second try, which has twice the configured 10 seconds.
    no_retries_left(&runtime, &disk);
    storage.recovery_available.store(true, Ordering::Release);
    *fake.hang.lock().unwrap() = "recovery";
    runtime.tick_recoveries(unix_ms()).unwrap();
    fake.entered.notified().await;
    let at = runtime.host.lock().unwrap().snapshot.per_job.disks[&disk]
        .recovery
        .as_ref()
        .unwrap()
        .started_at_ms
        .unwrap();
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(
            host.heartbeat(at, host.job_free_mem_mib(at), true)
                .free_vcpus,
            3
        );
        assert_eq!(host.job_free_mem_mib(at), 830);
    }
    tick(&runtime, at + 19_999);
    assert!(!fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.starts_with("delete:")));
    tick(&runtime, at + 20_000);
    assert!(fake
        .calls
        .lock()
        .unwrap()
        .contains(&format!("delete:{disk}")));
    assert!(runtime.host.lock().unwrap().snapshot.per_job.disks[&disk].deleted);
    claim(&runtime, &claims(JOB2));
    assert_ne!(
        runtime.host.lock().unwrap().snapshot.per_job.executions[JOB2].disk_id,
        disk
    );
}

#[tokio::test]
async fn a_disk_the_guest_cannot_repair_goes_at_once_and_reformatted_reply_clears_have() {
    for reply in [
        json!({"ok":false,"error":"mkfs.xfs: status=ExitStatus(unix_wait_status(256)) stdout= stderr=I/O error"}),
        json!({"ok":true,"recovery":"reformatted"}),
    ] {
        let (runtime, fake, storage) = fixture();
        let disk = unclean(&runtime);
        storage.recovery_available.store(true, Ordering::Release);
        *fake.recovery_reply.lock().unwrap() = Some(reply.clone());
        finish(&runtime, &disk).await;
        let host = runtime.host.lock().unwrap();
        assert_eq!(
            host.snapshot.per_job.disks[&disk].deleted,
            reply["ok"] != true
        );
        assert!(host.snapshot.per_job.disks[&disk].have.is_empty());
        let reply = host.job_have(
            JOB,
            vec![motor_protocol::RepositoryCandidates {
                repository: "/repo".into(),
                commits: vec!["held".into()],
            }],
            vec![],
        );
        assert_eq!(
            serde_json::to_value(reply).unwrap()["repositories"][0]["commits"],
            json!([])
        );
    }
}

#[tokio::test]
async fn every_durable_recovery_phase_resumes_after_host_restart() {
    for phase in [
        Phase::Reserved,
        Phase::Running,
        Phase::Stopping,
        Phase::Deleting,
    ] {
        let (runtime, fake, storage) = fixture();
        let disk = unclean(&runtime);
        storage.recovery_available.store(true, Ordering::Release);
        {
            let mut host = runtime.host.lock().unwrap();
            host.reserve_recovery(&disk, unix_ms()).unwrap();
            let id = host.snapshot.per_job.disks[&disk]
                .recovery
                .as_ref()
                .unwrap()
                .id
                .clone();
            host.recovery_phase(&disk, &id, phase, unix_ms(), None)
                .unwrap();
        }
        let runtime = restart(runtime, fake.clone(), storage);
        assert!(runtime.host.lock().unwrap().snapshot.per_job.disks[&disk].quarantined);
        finish(&runtime, &disk).await;
        let host = runtime.host.lock().unwrap();
        assert_eq!(
            host.snapshot.per_job.disks[&disk].deleted,
            phase == Phase::Deleting
        );
        assert_eq!(
            fake.recovery_starts.lock().unwrap().len(),
            usize::from(phase == Phase::Reserved)
        );
    }
}

#[tokio::test]
async fn evidence_gap_held_disk_refusal_does_not_pin_debit_or_loop_delete() {
    let (runtime, fake, storage) = fixture();
    let id = claim(&runtime, &claims(JOB));
    let now = unix_ms();
    let disk = {
        let mut host = runtime.host.lock().unwrap();
        let execution = host.begin_job_boot(JOB).unwrap().unwrap();
        host.delivered(id).unwrap();
        host.job_started(JOB, now).unwrap();
        host.job_vmm_gone(JOB, now - 1000).unwrap();
        host.job_vmm_gone(JOB, now).unwrap();
        // Reopen the state left by an older host's evidence-gap path.
        host.job_stopped_at(JOB, true, now).unwrap();
        execution.disk_id
    };
    fake.disk_holders
        .lock()
        .unwrap()
        .insert(disk.clone(), JOB.into());
    storage.recovery_available.store(true, Ordering::Release);
    runtime.tick_recoveries(now).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            tick(&runtime, now);
            if runtime.host.lock().unwrap().snapshot.per_job.disks[&disk]
                .recovery
                .as_ref()
                .is_none_or(|r| r.phase == Phase::Deleting)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for _ in 0..10 {
        tick(&runtime, now);
    }
    let host = runtime.host.lock().unwrap();
    assert_eq!(
        host.job_free_mem_mib(now),
        950,
        "finished recovery must not pin its VM debit"
    );
    assert!(
        !fake.disk_holders.lock().unwrap().contains_key(&disk),
        "finished holder must be stopped before recovery"
    );
    let calls = fake.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .filter(|call| *call == &format!("delete:{disk}"))
            .count()
            <= 1,
        "held-disk deletion must not run every tick"
    );
}

#[tokio::test]
async fn foreign_holder_backs_off_deletion_without_vm_capacity_across_restart() {
    let (runtime, fake, storage) = fixture();
    let disk = unclean(&runtime);
    no_retries_left(&runtime, &disk);
    let now = unix_ms();
    fake.disk_holders
        .lock()
        .unwrap()
        .insert(disk.clone(), "foreign-vm".into());
    storage.recovery_available.store(true, Ordering::Release);
    runtime.tick_recoveries(now).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            tick(&runtime, now);
            if runtime.host.lock().unwrap().snapshot.per_job.disks[&disk]
                .recovery
                .as_ref()
                .unwrap()
                .retry_after_ms
                .is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fake.recovery_starts.lock().unwrap().len(), 1);
    let runtime = restart(runtime, fake.clone(), storage);
    for at in now..now + 5000 {
        tick(&runtime, at);
    }
    let host = runtime.host.lock().unwrap();
    assert_eq!(host.job_free_mem_mib(now), 950);
    assert_eq!(host.recovery_permits(), 0);
    assert_eq!(
        host.snapshot.per_job.disks[&disk]
            .recovery
            .as_ref()
            .unwrap()
            .phase,
        Phase::Deleting
    );
    drop(host);
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == &format!("delete:{disk}"))
            .count(),
        1
    );
    tick(&runtime, now + 5000);
    assert_eq!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == &format!("delete:{disk}"))
            .count(),
        2
    );
    assert!(!fake
        .calls
        .lock()
        .unwrap()
        .contains(&"stop:foreign-vm".into()));
    fake.disk_holders.lock().unwrap().clear();
    tick(&runtime, now + 10000);
    assert!(runtime.host.lock().unwrap().snapshot.per_job.disks[&disk].deleted);
}

#[test]
fn recovery_waiting_for_images_does_not_debit_a_nonexistent_vm() {
    let (runtime, _, _) = fixture();
    let disk = unclean(&runtime);
    let now = unix_ms();
    tick(&runtime, now);
    let host = runtime.host.lock().unwrap();
    let recovery = host.snapshot.per_job.disks[&disk]
        .recovery
        .as_ref()
        .unwrap();
    assert_eq!(recovery.phase, Phase::Reserved);
    assert_eq!(host.job_free_mem_mib(now), 950);
    assert_eq!(host.recovery_permits(), 0);
    let mut old = serde_json::to_value(recovery).unwrap();
    old.as_object_mut().unwrap().remove("retry_after_ms");
    let old: crate::state::jobs::recovery::Recovery = serde_json::from_value(old).unwrap();
    assert_eq!(old.retry_after_ms, None);
    assert!(serde_json::to_value(old)
        .unwrap()
        .get("retry_after_ms")
        .is_none());
}

#[tokio::test]
async fn a_recovery_stops_only_unproved_holders_and_never_holds_up_the_tick() {
    let (runtime, fake, storage) = fixture();
    // JOB ended without an exit report, so its VM may still hold the disk.
    let disk = unclean(&runtime);
    storage.recovery_available.store(true, Ordering::Release);
    let acknowledged: Vec<String> = (0x100..0x140)
        .map(|index| format!("00000000-0000-7000-8000-{index:012x}"))
        .collect();
    {
        let mut host = runtime.host.lock().unwrap();
        for job in &acknowledged {
            let mut earlier = host.snapshot.per_job.executions[JOB].clone();
            earlier.claims.jti = job.clone();
            earlier.boot_started_at_ms = Some(1);
            let evidence = earlier.evidence.as_mut().unwrap();
            evidence.exit = Some(crate::state::settlement::Receipt {
                job_id: job.clone(),
                oom_kill: 0,
                egress_bytes: None,
            });
            evidence.acknowledged = true;
            evidence.evidence_expired = false;
            let executions = &mut host.snapshot.per_job.executions;
            executions.insert(job.clone(), earlier);
        }
    }
    let (arrived, go_on) = fake.park_stop(JOB);
    let (ticked, tick_ended) = std::sync::mpsc::channel();
    let r = runtime.clone();
    std::thread::spawn(move || {
        for _ in 0..3 {
            r.tick_recoveries(unix_ms()).unwrap();
        }
        ticked.send(()).unwrap();
    });
    arrived.recv_timeout(STUCK).unwrap();
    tick_ended
        .recv_timeout(STUCK)
        .expect("the tick must not wait for the helper's stop");
    assert!(fake.recovery_starts.lock().unwrap().is_empty());
    go_on.send(()).unwrap();
    finish(&runtime, &disk).await;
    settled(&runtime);
    let recovery = fake.recovery_starts.lock().unwrap()[0].job_id.clone();
    let calls = fake.calls.lock().unwrap();
    let stops: Vec<_> = calls.iter().filter(|c| c.starts_with("stop:")).collect();
    assert_eq!(
        stops,
        [&format!("stop:{JOB}"), &format!("stop:{recovery}")],
        "the acknowledged VMs need no second stop"
    );
}

/// An error of the host's own says nothing about the disk.
#[tokio::test]
async fn a_check_that_nobody_could_make_is_repeated_three_times_before_the_disk_goes() {
    // The helper refuses the start, a guest of another version doesn't know the
    // request, or a command fails that says nothing about the disk's contents.
    for error in [
        None,
        Some("unknown operation"),
        Some("sync: status=ExitStatus(unix_wait_status(256)) stdout= stderr="),
        Some("umount: status=ExitStatus(unix_wait_status(8192)) stdout= stderr=target is busy"),
    ] {
        let (runtime, fake, storage) = fixture();
        let disk = unclean(&runtime);
        storage.recovery_available.store(true, Ordering::Release);
        fake.refuse_recovery_start
            .store(error.is_none(), Ordering::Release);
        *fake.recovery_reply.lock().unwrap() = error.map(|e| json!({"ok":false,"error":e}));
        let mut now = unix_ms();
        for (tries, pause_ms) in [(1, 10_000), (2, 30_000), (3, 90_000)] {
            let checked = checked_at(&runtime, &disk, now).await;
            assert!(checked.quarantined && !checked.deleted);
            let starts = || fake.recovery_starts.lock().unwrap().len();
            assert_eq!(starts(), tries);
            // The next one waits, so that a short fault can pass.
            tick_at(&runtime, now + pause_ms - 1);
            assert_eq!(starts(), tries);
            now += pause_ms;
        }
        assert!(!deleted(&fake));
        let checked = checked_at(&runtime, &disk, now).await;
        assert!(checked.deleted && deleted(&fake));
        // Every try has a VM of its own.
        let starts = fake.recovery_starts.lock().unwrap();
        let ids: BTreeSet<_> = starts.iter().map(|start| &start.job_id).collect();
        assert_eq!(ids.len(), 4);
    }
}

#[tokio::test]
async fn a_repeated_check_that_works_keeps_the_disk_and_forgets_the_failures() {
    let (runtime, fake, storage) = fixture();
    let disk = unclean(&runtime);
    storage.recovery_available.store(true, Ordering::Release);
    fake.refuse_recovery_start.store(true, Ordering::Release);
    let now = unix_ms();
    let checked = checked_at(&runtime, &disk, now).await;
    assert_eq!(checked.recovery_retries.unwrap().failed, 1);
    fake.refuse_recovery_start.store(false, Ordering::Release);
    let runtime = restart(runtime, fake.clone(), storage);
    let checked = checked_at(&runtime, &disk, now + 10_000).await;
    assert!(!checked.quarantined && !checked.deleted && !deleted(&fake));
    assert_eq!(checked.recovery_retries, None);
    assert_eq!(checked.recovery_result.as_deref(), Some("repaired"));
}

/// Puts a second disk into the records whose check goes on: its next step is far
/// off. `memory_mib` is what its VM holds, 0 once the VM is gone.
fn other_check(runtime: &Runtime, like: &WorkspaceDisk, memory_mib: u64, retries: Option<Retries>) {
    let mut other = like.clone();
    other.recovery_retries = retries;
    let recovery = json!({"id":JOB2,"memory_debit_mib":memory_mib,"guest_ram_mib":1,
        "started_at_ms":1,"phase":"running","retry_after_ms":u64::MAX});
    other.recovery = Some(serde_json::from_value(recovery).unwrap());
    let mut host = runtime.host.lock().unwrap();
    host.snapshot.per_job.disks.insert("other".into(), other);
}

/// Whether a tick has begun a check of this disk. The start of its VM follows on
/// another thread, so looking only for that would be too early.
fn check_reserved(runtime: &Runtime, disk: &str) -> bool {
    let host = runtime.host.lock().unwrap();
    host.snapshot.per_job.disks[disk].recovery.is_some()
}

#[tokio::test]
async fn no_other_check_starts_beside_a_second_try() {
    let second_try = Retries {
        failed: 0,
        timed_out: 1,
        not_before_ms: None,
    };
    let (runtime, fake, storage) = fixture();
    let disk = unclean(&runtime);
    storage.recovery_available.store(true, Ordering::Release);
    let now = unix_ms();
    let fresh = runtime.host.lock().unwrap().snapshot.per_job.disks[&disk].clone();
    assert_eq!(fresh.recovery_retries, None);
    other_check(&runtime, &fresh, 1, Some(second_try.clone()));
    tick_at(&runtime, now);
    assert!(!check_reserved(&runtime, &disk));
    assert!(fake.recovery_starts.lock().unwrap().is_empty());
    // Beside a first try it starts, and also once the second try's VM is gone.
    for (memory_mib, retries) in [(1, None), (0, Some(second_try))] {
        let (runtime, fake, storage) = fixture();
        let disk = unclean(&runtime);
        storage.recovery_available.store(true, Ordering::Release);
        other_check(&runtime, &fresh, memory_mib, retries);
        let checked = checked_at(&runtime, &disk, now).await;
        assert!(!checked.quarantined && !checked.deleted);
        assert_eq!(fake.recovery_starts.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn a_check_out_of_time_gets_one_second_try_with_twice_the_time_and_alone() {
    let (runtime, fake, storage) = fixture();
    let disk = unclean(&runtime);
    storage.recovery_available.store(true, Ordering::Release);
    let exhausted = json!({"ok":false,"error":"recovery budget exhausted"});
    *fake.recovery_reply.lock().unwrap() = Some(exhausted);
    let now = unix_ms();
    let checked = checked_at(&runtime, &disk, now).await;
    assert!(checked.quarantined && !checked.deleted);
    // While another disk is checked, the second try waits.
    other_check(&runtime, &checked, 1, None);
    tick_at(&runtime, now + 1);
    assert!(!check_reserved(&runtime, &disk));
    assert_eq!(fake.recovery_starts.lock().unwrap().len(), 1);
    // The other check's VM is gone. Its disk can't be deleted yet, which holds up
    // nobody.
    other_check(&runtime, &checked, 0, None);
    let checked = checked_at(&runtime, &disk, now + 2).await;
    assert!(checked.deleted && deleted(&fake));
    let requests = fake.recovery_budgets.lock().unwrap().clone();
    assert_eq!(requests, [10_000, 20_000]);
}

#[tokio::test]
async fn after_a_long_outage_the_guest_is_asked_before_the_time_limit_decides() {
    for gone in [false, true] {
        let (runtime, fake, storage) = fixture();
        let disk = unclean(&runtime);
        storage.recovery_available.store(true, Ordering::Release);
        let now = unix_ms();
        let id = {
            let mut host = runtime.host.lock().unwrap();
            host.reserve_recovery(&disk, now).unwrap();
            let recovery = host.snapshot.per_job.disks[&disk].recovery.clone().unwrap();
            host.recovery_phase(&disk, &recovery.id, Phase::Running, now, None)
                .unwrap();
            let mut next = host.snapshot.clone();
            let stored = next.per_job.disks.get_mut(&disk).unwrap();
            stored.recovery.as_mut().unwrap().started_at_ms = Some(now - 60 * 60 * 1000);
            host.save(next).unwrap();
            recovery.id
        };
        if gone {
            // The server went down during the check.
            fake.gone.lock().unwrap().insert(id);
        }
        let runtime = restart(runtime, fake.clone(), storage);
        let checked = checked_at(&runtime, &disk, now).await;
        assert!(!checked.deleted && !deleted(&fake));
        assert_eq!(checked.quarantined, gone);
        if gone {
            assert_eq!(checked.recovery_retries.unwrap().failed, 1);
            let checked = checked_at(&runtime, &disk, now + 10_000).await;
            assert!(!checked.quarantined && !checked.deleted);
        } else {
            assert_eq!(checked.recovery_result.as_deref(), Some("repaired"));
            assert_eq!(*fake.recovery_budgets.lock().unwrap(), [10_000]);
        }
    }
}
