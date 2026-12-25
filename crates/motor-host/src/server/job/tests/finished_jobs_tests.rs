//! What a tick does for finished jobs, and how many records it reads.
use super::scale_tests::insert_finished;
use super::*;
use crate::state::table::reads;
use crate::state::LeaseState;

fn job_id(index: usize) -> String {
    format!("00000000-0000-7000-8000-{:012x}", index + 0x1000)
}

/// Adds `finished` jobs that ended in the last half hour and `live` running
/// ones, spread among them in key order.
fn retain(runtime: &Runtime, finished: usize, live: usize, now: u64) {
    let mut host = runtime.host.lock().unwrap();
    let mut next = host.snapshot.clone();
    for index in 0..finished + live {
        let job = job_id(index);
        insert_finished(&mut next, &job, now - 60_000 - index as u64 % 1_000_000);
        let execution = next.per_job.executions.get_mut(&job).unwrap();
        execution.claims.max_s = 3_600;
        let disk_id = execution.disk_id.clone();
        let running = index % (finished / live + 1) == 0;
        if running {
            execution.ended = false;
            execution.evidence = None;
            execution.replay_completion = None;
            let lease = next.leases.get_mut(&job).unwrap();
            lease.state = LeaseState::Started;
            lease.ended_at_ms = None;
            lease.claims.max_s = 3_600;
            next.billing.insert(job.clone(), Default::default());
        }
        next.per_job.disks.insert(
            disk_id,
            serde_json::from_value(json!({
                "sub": claims(&job).sub, "workspace_key_hash": job, "queue": [],
                "attached_job": running.then_some(&job), "quarantined": false
            }))
            .unwrap(),
        );
    }
    // A closed account backing off a failed removal stays pending across ticks
    // without starting a removal worker during the measured tick.
    let closed = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAW";
    let last = job_id(finished + live - 1);
    next.leases.get_mut(&last).unwrap().claims.sub = closed.into();
    next.closed.insert(
        closed.into(),
        crate::closure::ClosedTenant {
            sub: closed.into(),
            since_ms: now,
            retry_at_ms: now + 3_600_000,
            ..Default::default()
        },
    );
    host.save(next).unwrap();
}

/// Records read by one tick, and by what the heartbeat and the sampler do
/// between ticks.
fn periodic_reads(finished: usize, live: usize) -> (u64, u64) {
    let (runtime, fake, _) = fixture();
    fake.balloon_supported.store(true, Ordering::Release);
    let now = unix_ms();
    retain(&runtime, finished, live, now);
    // The first tick after a start goes over every finished job once.
    runtime.tick_jobs(now).unwrap();
    let (_, tick) = reads::during(|| runtime.tick_jobs(now + 100).unwrap());
    let (_, others) = reads::during(|| {
        runtime.sample_job_residents(now + 100);
        let host = runtime.host.lock().unwrap();
        // The disks of finished jobs are warm: the heartbeat lists them.
        let warm = host.snapshot.per_job.disks.len() as u64;
        let before = reads::during(|| {
            assert_eq!(
                host.heartbeat_unlogged(now + 100, 0, true).running.len(),
                live
            );
            host.job_free_mem_mib(now + 100);
        });
        assert!(before.1 >= warm);
    });
    let warm = (finished + live) as u64;
    (tick, others - warm)
}

#[test]
fn periodic_work_reads_only_live_jobs_however_many_have_finished() {
    let few = periodic_reads(30, 3);
    let many = periodic_reads(3_000, 3);
    println!(
        "records read (tick, heartbeat and sampler): 30 finished {few:?}, 3000 finished {many:?}"
    );
    assert_eq!(few, many);
    assert!(many.0 < 200, "one tick read {} records", many.0);
    assert!(many.1 < 100, "heartbeat read {} records", many.1);
}

#[test]
fn a_job_that_ends_between_ticks_is_released_by_the_next_one() {
    let (runtime, _, storage) = fixture();
    let now = unix_ms();
    claim(&runtime, &claims(JOB));
    runtime.tick_jobs(now).unwrap();
    assert!(storage.held.lock().unwrap().contains(JOB));
    runtime
        .host
        .lock()
        .unwrap()
        .job_refused(JOB, refusal(JOB, "queue_wait_exceeded", "test"), now + 50)
        .unwrap();
    runtime
        .host
        .lock()
        .unwrap()
        .job_stopped_at(JOB, false, now + 50)
        .unwrap();
    runtime.tick_jobs(now + 100).unwrap();
    assert!(!storage.held.lock().unwrap().contains(JOB));
    let host = runtime.host.lock().unwrap();
    let execution = &host.snapshot.per_job.executions[JOB];
    assert_eq!(
        execution.replay_completion,
        Some(crate::state::jobs::storage::ReplayCompletion::Terminal)
    );
    assert_eq!(host.snapshot.per_job.executions.open().count(), 0);
}

#[test]
fn a_release_missed_between_ticks_is_repeated_by_the_next_full_pass() {
    let (runtime, _, storage) = fixture();
    let now = unix_ms();
    runtime.tick_jobs(now).unwrap();
    // This job comes and goes without any tick seeing it unfinished.
    claim(&runtime, &claims(JOB));
    {
        let mut host = runtime.host.lock().unwrap();
        host.job_refused(JOB, refusal(JOB, "queue_wait_exceeded", "test"), now)
            .unwrap();
        host.job_stopped_at(JOB, false, now).unwrap();
        host.job_replay_closed(JOB, crate::state::jobs::storage::ReplayCompletion::Terminal)
            .unwrap();
    }
    runtime.tick_jobs(now + FINISHED_PASS_MS - 1).unwrap();
    assert!(storage.held.lock().unwrap().contains(JOB));
    runtime.tick_jobs(now + FINISHED_PASS_MS).unwrap();
    assert!(!storage.held.lock().unwrap().contains(JOB));
}

#[test]
fn reconnecting_to_a_shutting_down_vm_is_not_a_failure() {
    let (runtime, fake, _) = fixture();
    let now = unix_ms();
    claim(&runtime, &claims(JOB));
    {
        let mut host = runtime.host.lock().unwrap();
        boot_at(&mut host, JOB, now);
        host.job_refused(JOB, refusal(JOB, "request_rejected", "test"), now)
            .unwrap();
        assert_eq!(host.snapshot.leases[JOB].state, LeaseState::Ended);
    }
    runtime.start_job_events(JOB.into());
    let began = std::time::Instant::now();
    while fake.ending_events.load(Ordering::SeqCst) == 0 {
        assert!(began.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fake.lifecycle_relays.load(Ordering::SeqCst), 0);
    runtime.stop_job(JOB, true, false).unwrap();
}
