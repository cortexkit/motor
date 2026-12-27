use super::*;
use crate::state::settlement::{StopCause, Winner};

const MIB: u64 = 1024 * 1024;
const THIRD: &str = "00000000-0000-7000-8000-000000000003";

fn running(runtime: &Arc<Runtime>, fake: &Fake, job: &str, at: u64, resident_mib: u64) {
    let mut c = claims(job);
    let mut hash = [5; 32];
    hash[0] = job.as_bytes()[job.len() - 1];
    c.workspace_key_hash = Some(motor_lease::base64url(&hash));
    let id = claim(runtime, &c);
    let mut host = runtime.host.lock().unwrap();
    boot_at(&mut host, job, at);
    host.job_runner_hello(job).unwrap();
    host.delivered(id).unwrap();
    host.job_started(job, at).unwrap();
    fake.resident
        .lock()
        .unwrap()
        .insert(job.into(), resident_mib * MIB);
    fake.balloon_supported.store(true, Ordering::Release);
}
fn tick(runtime: &Arc<Runtime>, now: u64, available: u64) {
    runtime
        .host
        .lock()
        .unwrap()
        .record_host_resources(HostResources {
            at_ms: now,
            job_vm_headroom_mib: u64::MAX,
            available_mem_mib: available,
            vcpu_ceiling: 2,
            permit_budget: 4,
        });
    runtime.tick_balloon(now);
}
fn balloons(fake: &Fake) -> Vec<(String, u64)> {
    fake.balloons.lock().unwrap().clone()
}
fn stopped(runtime: &Arc<Runtime>, job: &str) -> bool {
    runtime.host.lock().unwrap().snapshot.per_job.executions[job].ended
}

#[test]
fn invalid_recorded_limit_stops_vm_instead_of_ballooning_it() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 140);
    runtime
        .host
        .lock()
        .unwrap()
        .snapshot
        .per_job
        .executions
        .get_mut(JOB)
        .unwrap()
        .claims
        .mem_burst_mib = Some(u64::MAX);

    tick(&runtime, 1000, 49);

    assert!(stopped(&runtime, JOB));
    assert!(fake.calls.lock().unwrap().contains(&format!("stop:{JOB}")));
    assert!(balloons(&fake).is_empty());
}

#[test]
fn job_slice_pressure_overrides_high_host_available_memory() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 140);
    fake.capacity_available.store(true, Ordering::SeqCst);
    *fake.slice_headroom_mib.lock().unwrap() = Some(49);
    runtime.host.lock().unwrap().enforce_storage();
    runtime.probe_storage_at(1000);
    {
        let host = runtime.host.lock().unwrap();
        let sample = host.fresh_host_resources(1000).unwrap();
        assert_eq!(sample.available_mem_mib, 1000);
        assert_eq!(host.job_free_mem_mib(1000), 0);
        assert_eq!(
            host.heartbeat(1000, host.job_free_mem_mib(1000), true)
                .free_mem_mib,
            0
        );
    }
    runtime.tick_balloon(1000);
    assert_eq!(balloons(&fake), vec![(JOB.into(), 30)]);

    // Slice recovery obeys the same reserve and hysteresis as host pressure.
    for (now, headroom) in [(1001, 50), (1002, 60)] {
        *fake.slice_headroom_mib.lock().unwrap() = Some(headroom);
        runtime.probe_storage_at(now);
        runtime.tick_balloon(now);
        assert_eq!(balloons(&fake), vec![(JOB.into(), 30)]);
    }
    *fake.slice_headroom_mib.lock().unwrap() = Some(61);
    runtime.probe_storage_at(1003);
    runtime.tick_balloon(1003);
    assert_eq!(balloons(&fake), vec![(JOB.into(), 30), (JOB.into(), 0)]);
    assert_eq!(runtime.host.lock().unwrap().job_free_mem_mib(1003), 11);
}

/// The token values are the ones the broker's memory rules give (`Memory rules
/// for a registered host` in the runners contract).
#[test]
fn the_memory_share_is_the_one_from_before_the_smaller_default() {
    const GIB: u64 = 1024;
    // What was named, vCPUs, reserved and extra memory in the token, the share.
    for (named, vcpus, reserved, extra, share) in [
        ("nothing", 1, 2 * GIB, GIB, 2 * GIB),
        ("nothing", 3, 5 * GIB, 4 * GIB, 6 * GIB),
        ("nothing", 4, 6 * GIB, 6 * GIB, 8 * GIB),
        ("nothing", 8, 12 * GIB, 12 * GIB, 16 * GIB),
        ("nothing", 16, 24 * GIB, 16 * GIB, 32 * GIB),
        // Before the smaller default.
        ("nothing", 8, 16 * GIB, 8 * GIB, 16 * GIB),
        // Between the two defaults.
        ("5 GiB", 3, 5 * GIB, 4 * GIB, 6 * GIB),
        ("7 GiB", 4, 7 * GIB, 5 * GIB, 8 * GIB),
        ("14 GiB", 8, 14 * GIB, 10 * GIB, 16 * GIB),
        ("31 GiB", 16, 31 * GIB, 9 * GIB, 32 * GIB),
        // The larger default and more.
        ("16 GiB", 8, 16 * GIB, 8 * GIB, 16 * GIB),
        ("17 GiB", 8, 17 * GIB, 8 * GIB, 17 * GIB),
        ("5 GiB", 1, 5 * GIB, 2560, 5 * GIB),
        ("64 GiB", 16, 64 * GIB, 8 * GIB, 64 * GIB),
        // Servers that take builds of at most 16, 24 and 32 GiB.
        ("nothing", 12, 16 * GIB, 8 * GIB, 16 * GIB),
        ("nothing", 16, 24 * GIB, 8 * GIB, 24 * GIB),
        ("nothing", 20, 30 * GIB, 10 * GIB, 32 * GIB),
        ("31 GiB", 20, 31 * GIB, 9 * GIB, 32 * GIB),
        ("32 GiB", 20, 32 * GIB, 8 * GIB, 32 * GIB),
    ] {
        let mut c = claims(JOB);
        c.vcpus = vcpus;
        c.mem_mib = reserved;
        c.mem_burst_mib = Some(extra);
        let limit = motor_lease::memory_limit_mib(&c).expect("a token the host accepts");
        assert_eq!(
            balloon::share_mib(&c, limit),
            share,
            "{named} with {vcpus} vCPUs"
        );
        // Without the extra the reservation is the limit too.
        c.mem_burst_mib = None;
        assert_eq!(balloon::share_mib(&c, reserved), reserved);
    }
}

#[test]
fn a_build_that_named_no_memory_is_not_stopped_for_its_smaller_reservation() {
    let (runtime, fake, _) = fixture();
    // The first used 14 of its 16 GiB, the second is 100 MiB over what it named.
    let builds = [
        (JOB, 12 * 1024, 12 * 1024, 14 * 1024),
        (JOB2, 20 * 1024, 8 * 1024, 20 * 1024 + 110),
    ];
    for (job, _, _, resident) in builds {
        running(&runtime, &fake, job, 100, resident);
    }
    for (job, reserved, extra, _) in builds {
        let mut host = runtime.host.lock().unwrap();
        let executions = &mut host.snapshot.per_job.executions;
        let execution = executions.get_mut(job).unwrap();
        execution.claims.vcpus = 8;
        execution.claims.mem_mib = reserved;
        execution.claims.mem_burst_mib = Some(extra);
        execution.guest_ram_mib = (reserved + extra) * 4 / 3;
    }
    tick(&runtime, 1000, 49);
    assert_eq!(balloons(&fake), vec![(JOB2.into(), 100)]);
    tick(&runtime, 1100, 10);
    assert!(!stopped(&runtime, JOB));
    assert!(stopped(&runtime, JOB2));
}

#[test]
fn largest_positive_overage_then_later_start_then_job_id() {
    for (residents, starts, expected) in [
        ([130, 150, 140], [100, 100, 200], JOB2),
        ([140, 140, 140], [100, 200, 100], JOB2),
        ([140, 140, 140], [100, 100, 100], THIRD),
    ] {
        let (runtime, fake, _) = fixture();
        for ((job, resident), start) in [JOB, JOB2, THIRD].into_iter().zip(residents).zip(starts) {
            running(&runtime, &fake, job, start, resident);
        }
        tick(&runtime, 1000, 49);
        assert_eq!(
            balloons(&fake),
            vec![(
                expected.into(),
                residents[if expected == JOB2 { 1 } else { 2 }] - 110
            )]
        );
        assert!(![JOB, JOB2, THIRD].iter().any(|job| stopped(&runtime, job)));
    }
}

#[test]
fn file_cache_heavy_vm_reclaims_without_a_stop_and_deflates_after_hysteresis() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 140);
    tick(&runtime, 1000, 49);
    assert_eq!(balloons(&fake), vec![(JOB.into(), 30)]);
    fake.resident.lock().unwrap().insert(JOB.into(), 110 * MIB);
    tick(&runtime, 1050, 49);
    tick(&runtime, 1100, 49);
    assert!(!stopped(&runtime, JOB));
    tick(&runtime, 1200, 60);
    assert_eq!(balloons(&fake), vec![(JOB.into(), 30)]);
    tick(&runtime, 1300, 61);
    assert_eq!(balloons(&fake), vec![(JOB.into(), 30), (JOB.into(), 0)]);
    assert!(!stopped(&runtime, JOB));
}

#[test]
fn working_set_heavy_vm_stops_after_timeout_with_durable_host_pressure() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 190);
    running(&runtime, &fake, JOB2, 200, 150);
    tick(&runtime, 1000, 11);
    // Guest RAM is 200: stated 100 plus the sizing floor 50 must survive.
    assert_eq!(balloons(&fake), vec![(JOB.into(), 50)]);
    tick(&runtime, 1099, 11);
    assert!(!stopped(&runtime, JOB));
    tick(&runtime, 1100, 11);
    let host = runtime.host.lock().unwrap();
    let e = host.snapshot.per_job.executions[JOB]
        .evidence
        .as_ref()
        .unwrap();
    assert_eq!(e.stop.as_ref().unwrap().cause, StopCause::HostPressure);
    assert!(matches!(e.winner, Some(Winner::HostStop)));
    let terminal = host.snapshot.billing[JOB].terminal.clone().unwrap();
    assert_eq!(terminal["oom_kill"]["cause"], "host_pressure");
    // The caller needs the reservation for sizing the next job, not the
    // higher limit that includes memory available only when the server has room.
    let record: motor_protocol::TerminalRecord = serde_json::from_value(terminal).unwrap();
    assert_eq!(record.oom_kill().map(|k| k.cause()), Some("host_pressure"));
    let claims = &host.snapshot.leases[JOB].claims;
    assert_eq!(motor_lease::memory_limit_mib(claims), Some(150));
    assert_eq!(record.memory_stated_mib(), Some(100));
    assert!(
        host.snapshot.per_job.disks[&host.snapshot.per_job.executions[JOB].disk_id].quarantined
    );
    drop(host);
    assert!(stopped(&runtime, JOB));
    assert!(!stopped(&runtime, JOB2));
    tick(&runtime, 1200, 49);
    assert_eq!(balloons(&fake), vec![(JOB.into(), 50), (JOB2.into(), 40)]);
    tick(&runtime, 1300, 49);
    assert!(stopped(&runtime, JOB2));
}

#[test]
fn critical_job_slice_headroom_stops_largest_overage_immediately_with_durable_cause() {
    let (runtime, fake, storage) = fixture();
    running(&runtime, &fake, JOB, 100, 190);
    running(&runtime, &fake, JOB2, 200, 150);
    fake.capacity_available.store(true, Ordering::SeqCst);
    *fake.slice_headroom_mib.lock().unwrap() = Some(10);
    runtime.host.lock().unwrap().enforce_storage();
    runtime.probe_storage_at(1000);

    runtime.tick_balloon(1000);

    assert!(
        stopped(&runtime, JOB),
        "the critical tick must stop the VM without waiting for reclaim"
    );
    assert!(!stopped(&runtime, JOB2));
    assert!(balloons(&fake).is_empty());
    drop(runtime);
    let (_, snapshot) = crate::journal::FileJournal::open(storage.root.path()).unwrap();
    let evidence = snapshot.per_job.executions[JOB].evidence.as_ref().unwrap();
    let stop = evidence.stop.as_ref().unwrap();
    assert_eq!(stop.cause, StopCause::HostPressure);
    assert_eq!(stop.at_ms, 1000);
    assert_eq!(
        snapshot.billing[JOB].terminal.as_ref().unwrap()["oom_kill"]["cause"],
        "host_pressure"
    );
}

#[test]
fn critical_stop_waits_for_a_new_sample_before_stopping_another_vm() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 190);
    running(&runtime, &fake, JOB2, 200, 150);
    tick(&runtime, 1000, 10);
    assert!(stopped(&runtime, JOB));
    assert!(!stopped(&runtime, JOB2));

    runtime.tick_balloon(1001);
    assert!(!stopped(&runtime, JOB2));
    tick(&runtime, 1002, 10);
    assert!(stopped(&runtime, JOB2));
}

#[test]
fn failed_helper_stop_still_consumes_the_critical_sample() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 190);
    running(&runtime, &fake, JOB2, 200, 150);
    fake.fail_stop.store(true, Ordering::Release);
    tick(&runtime, 1000, 10);
    {
        let host = runtime.host.lock().unwrap();
        let evidence = host.snapshot.per_job.executions[JOB]
            .evidence
            .as_ref()
            .unwrap();
        assert_eq!(
            evidence.stop.as_ref().unwrap().cause,
            StopCause::HostPressure
        );
    }
    assert!(!stopped(&runtime, JOB));

    fake.fail_stop.store(false, Ordering::Release);
    runtime.tick_balloon(1001);
    assert!(!stopped(&runtime, JOB2));
    tick(&runtime, 1002, 10);
    assert!(stopped(&runtime, JOB2));
}

#[test]
fn critical_pressure_ignores_balloon_backoff_and_pending_reclaim() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 150);
    running(&runtime, &fake, JOB2, 200, 140);
    fake.fail_balloons.lock().unwrap().insert(JOB.into());
    tick(&runtime, 1000, 49);
    tick(&runtime, 1001, 49);
    let attempts = vec![(JOB.into(), 40), (JOB2.into(), 30)];
    assert_eq!(balloons(&fake), attempts);

    tick(&runtime, 1002, 9);
    assert!(stopped(&runtime, JOB));
    assert!(!stopped(&runtime, JOB2));
    assert_eq!(balloons(&fake), attempts);
}

#[test]
fn pressure_clearing_before_deadline_stops_neither_pending_nor_other_vm() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 150);
    running(&runtime, &fake, JOB2, 200, 130);
    tick(&runtime, 1000, 49);
    tick(&runtime, 1099, 50);
    tick(&runtime, 1500, 50);
    assert!(!stopped(&runtime, JOB));
    assert!(!stopped(&runtime, JOB2));
    assert_eq!(balloons(&fake), vec![(JOB.into(), 40)]);
}

#[test]
fn vms_within_their_limits_are_left_alone_until_memory_is_critical() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 110);
    running(&runtime, &fake, JOB2, 200, 1);
    tick(&runtime, 1000, 49);
    tick(&runtime, 100_000, 11);
    assert!(balloons(&fake).is_empty());
    assert!(!stopped(&runtime, JOB));
    assert!(!stopped(&runtime, JOB2));
    assert_eq!(runtime.host.lock().unwrap().job_free_mem_mib(100_000), 0);
}

#[test]
fn critical_memory_without_overage_stops_one_vm_that_frees_enough() {
    // Stated 100 MiB plus 10 MiB overhead each; the critical level is 10 MiB.
    for (residents, expected) in [
        // The latest start, unless stopping it would free next to nothing.
        ([110, 60, 40], THIRD),
        ([110, 60, 9], JOB2),
        // Nobody holds much: the largest one.
        ([9, 8, 7], JOB),
    ] {
        let (runtime, fake, _) = fixture();
        for ((job, resident), start) in [JOB, JOB2, THIRD]
            .into_iter()
            .zip(residents)
            .zip([100, 200, 300])
        {
            running(&runtime, &fake, job, start, resident);
        }
        tick(&runtime, 1000, 10);
        for job in [JOB, JOB2, THIRD] {
            assert_eq!(
                stopped(&runtime, job),
                job == expected,
                "{residents:?} {job}"
            );
        }
        let host = runtime.host.lock().unwrap();
        let evidence = host.snapshot.per_job.executions[expected].evidence.as_ref();
        assert_eq!(
            evidence.unwrap().stop.as_ref().unwrap().cause,
            StopCause::HostPressure
        );
        drop(host);
        // The next one waits for a sample taken after the first stop.
        runtime.tick_balloon(1001);
        let ended = [JOB, JOB2, THIRD]
            .iter()
            .filter(|job| stopped(&runtime, job))
            .count();
        assert_eq!(ended, 1);
    }
}

#[test]
fn an_unreadable_vm_does_not_keep_critical_memory_from_being_relieved() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 190);
    running(&runtime, &fake, JOB2, 200, 150);
    fake.resident.lock().unwrap().remove(JOB);
    tick(&runtime, 1000, 10);
    assert!(!stopped(&runtime, JOB));
    assert!(stopped(&runtime, JOB2));
}

#[test]
fn a_lone_vm_within_its_limit_is_never_stopped_for_memory() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 110);
    tick(&runtime, 1000, 0);
    assert!(!stopped(&runtime, JOB));
}

#[test]
fn stale_critical_sample_cannot_authorize_a_stop() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 150);
    runtime
        .host
        .lock()
        .unwrap()
        .record_host_resources(HostResources {
            at_ms: 1000,
            job_vm_headroom_mib: u64::MAX,
            available_mem_mib: 10,
            vcpu_ceiling: 2,
            permit_budget: 4,
        });
    runtime.tick_balloon(1000 + crate::state::MEMORY_FRESH_MS + 1);
    assert!(!stopped(&runtime, JOB));
    assert!(balloons(&fake).is_empty());
}

#[test]
fn stale_capacity_cannot_authorize_timeout_stop() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 150);
    tick(&runtime, 1000, 49);
    runtime.tick_balloon(1200);
    assert!(!stopped(&runtime, JOB));
    tick(&runtime, 1201, 50);
    assert!(!stopped(&runtime, JOB));
}

#[test]
fn per_job_lifecycle_tick_runs_the_controller() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 140);
    runtime
        .host
        .lock()
        .unwrap()
        .record_host_resources(HostResources {
            at_ms: 1000,
            job_vm_headroom_mib: u64::MAX,
            available_mem_mib: 49,
            vcpu_ceiling: 2,
            permit_budget: 4,
        });
    runtime.tick(1000).unwrap();
    assert_eq!(balloons(&fake), vec![(JOB.into(), 30)]);
}

#[test]
fn false_runner_and_balloon_statistics_do_not_affect_targets_order_or_capacity() {
    let mut observed = Vec::new();
    for false_peak in [0, u64::MAX] {
        let (runtime, fake, _) = fixture();
        running(&runtime, &fake, JOB, 100, 130);
        running(&runtime, &fake, JOB2, 200, 140);
        runtime
            .host
            .lock()
            .unwrap()
            .record_host_resources(HostResources {
                at_ms: 900,
                job_vm_headroom_mib: u64::MAX,
                available_mem_mib: 1000,
                vcpu_ceiling: 2,
                permit_budget: 4,
            });
        runtime
            .host
            .lock()
            .unwrap()
            .job_memory_sample(motor_protocol::MemorySample {
                jti: JOB.parse().unwrap(),
                mem_working_peak_mib: Some(false_peak),
                mem_over_mib_ms: Some(Some(false_peak)),
            })
            .unwrap();
        // An unsolicited balloon-statistics-shaped frame is not a control input.
        runtime.observe_job_frame(JOB, &json!({"type":"balloon_statistics", "actual_mib":false_peak, "free_memory":false_peak, "available_memory":false_peak})).unwrap();
        let capacity = runtime.host.lock().unwrap().job_free_mem_mib(900);
        tick(&runtime, 1000, 49);
        observed.push((balloons(&fake), capacity));
    }
    assert_eq!(observed[0], observed[1]);
    assert_eq!(observed[0], (vec![(JOB2.into(), 30)], 950));
}

#[test]
fn repeated_inflation_never_crosses_stated_memory_plus_the_sizing_floor() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 140);
    tick(&runtime, 1000, 49);
    tick(&runtime, 1050, 50);
    tick(&runtime, 1100, 49);
    assert_eq!(balloons(&fake), vec![(JOB.into(), 30), (JOB.into(), 50)]);
    tick(&runtime, 1200, 49);
    assert!(stopped(&runtime, JOB));
}

#[test]
fn no_burst_preserves_the_entire_stated_allocation_and_floor_before_pressure_stop() {
    let (runtime, fake, _) = fixture();
    let mut c = claims(JOB);
    c.mem_burst_mib = None;
    let id = claim(&runtime, &c);
    {
        let mut host = runtime.host.lock().unwrap();
        assert_eq!(host.snapshot.per_job.executions[JOB].guest_ram_mib, 134);
        boot_at(&mut host, JOB, 100);
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
        host.job_started(JOB, 100).unwrap();
    }
    fake.balloon_supported.store(true, Ordering::Release);
    fake.resident.lock().unwrap().insert(JOB.into(), 130 * MIB);
    tick(&runtime, 1000, 49);
    assert!(balloons(&fake).is_empty());
    assert!(!stopped(&runtime, JOB));
    tick(&runtime, 1100, 49);
    assert!(stopped(&runtime, JOB));
}

#[test]
fn older_helper_disables_controller_without_failing_or_stopping_jobs() {
    let (runtime, fake, _) = fixture();
    running(&runtime, &fake, JOB, 100, 150);
    fake.balloon_supported.store(false, Ordering::Release);
    tick(&runtime, 1000, 49);
    fake.balloon_supported.store(true, Ordering::Release);
    tick(&runtime, 2000, 49);
    assert!(balloons(&fake).is_empty());
    assert!(!stopped(&runtime, JOB));
}

#[test]
fn booting_vms_are_not_balloon_targets() {
    for available in [49, 1000] {
        let (runtime, fake, _) = fixture();
        claim(&runtime, &claims(JOB));
        boot_at(&mut runtime.host.lock().unwrap(), JOB, 100);
        fake.balloon_supported.store(true, Ordering::Release);
        fake.resident.lock().unwrap().insert(JOB.into(), 140 * MIB);

        tick(&runtime, 1000, available);
        assert!(balloons(&fake).is_empty(), "booting VM was ballooned");
        assert!(fake.resident_reads.lock().unwrap().is_empty());

        runtime.host.lock().unwrap().job_runner_hello(JOB).unwrap();
        tick(&runtime, 1001, available);
        assert_eq!(
            balloons(&fake),
            vec![(JOB.into(), if available == 49 { 30 } else { 0 })]
        );
    }
}

#[test]
fn failed_balloon_is_paced_per_vm_and_does_not_block_other_vms() {
    for available in [49, 1000] {
        let (runtime, fake, _) = fixture();
        running(&runtime, &fake, JOB, 100, 150);
        running(&runtime, &fake, JOB2, 200, 140);
        fake.fail_balloons.lock().unwrap().insert(JOB.into());

        tick(&runtime, 1000, available);
        for now in 1001..1100 {
            tick(&runtime, now, available);
        }
        let attempts = balloons(&fake);
        assert_eq!(attempts.iter().filter(|(job, _)| job == JOB).count(), 1);
        assert_eq!(attempts.iter().filter(|(job, _)| job == JOB2).count(), 1);
        assert!(!stopped(&runtime, JOB));
        assert!(!stopped(&runtime, JOB2));

        fake.fail_balloons.lock().unwrap().clear();
        tick(&runtime, 6000, 1000);
        assert_eq!(
            balloons(&fake).iter().filter(|(job, _)| job == JOB).count(),
            2,
            "transient failures must not disable the VM's controller"
        );
    }
}
