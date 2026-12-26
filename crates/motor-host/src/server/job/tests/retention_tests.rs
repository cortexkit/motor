//! Deleting the executions and replay files of jobs past their retention.
use super::scale_tests::{held_by, insert_finished, retained_host, LIVE};
use super::*;
use crate::server::job::retention::FORGET_BATCH;
use crate::store::SqliteJournal;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

fn job_id(index: usize) -> String {
    format!("00000000-0000-7000-8000-{:012x}", index + 0x1000)
}

/// What an earlier motor-host left of a job once it had deleted its lease,
/// billing record and checkout disk: the execution, the event cursor, the
/// deleted disk's record, and a replay folder with an empty index.
fn insert_leftover(snapshot: &mut Snapshot, directory: &std::path::Path, job: &str) {
    insert_finished(snapshot, job, 1_000_000);
    snapshot.leases.remove(job);
    snapshot.billing.remove(job);
    let vm = crate::state::Vm {
        event_seq: 4,
        ..Default::default()
    };
    snapshot.vms.insert(job.into(), vm);
    let execution = snapshot.per_job.executions.get_mut(job).unwrap();
    execution.final_replay_reservation_bytes = None;
    execution.replay_completion = Some(crate::state::jobs::storage::ReplayCompletion::Quarantined);
    let disk = json!({
        "sub": execution.claims.sub, "workspace_key_hash": job, "queue": [],
        "attached_job": null, "quarantined": false, "deleted": true
    });
    let disk_id = execution.disk_id.clone();
    let disk = serde_json::from_value(disk).unwrap();
    snapshot.per_job.disks.insert(disk_id, disk);
    write_replay(directory, job, &[]);
    crate::replay::remove(directory, job).unwrap();
}

/// Creates `job`'s replay folder holding `files`.
fn write_replay(directory: &std::path::Path, job: &str, files: &[(std::ffi::OsString, Vec<u8>)]) {
    let folder = directory.join("replay").join(job);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&folder)
        .unwrap();
    for (name, bytes) in files {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(folder.join(name))
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }
}

fn restart(storage: &Arc<Storage>, fake: &Arc<Fake>) -> Arc<Runtime> {
    let (journal, snapshot) = SqliteJournal::open(storage.root.path()).unwrap();
    let host = Host::new(
        fixture().0.host.lock().unwrap().settings.clone(),
        snapshot,
        Box::new(journal),
    );
    Runtime::with_job_resources("host".into(), host, fake.clone(), storage.clone())
}

fn kept(runtime: &Runtime) -> Vec<String> {
    let host = runtime.host.lock().unwrap();
    host.snapshot.per_job.executions.keys().cloned().collect()
}

#[test]
fn records_found_at_start_are_deleted_over_several_passes() {
    let storage = Storage::new();
    let directory = storage.root.path();
    let jobs = FORGET_BATCH + 100;
    // A record that belongs to no job: the event cursor of a sandbox's runner.
    let runner = crate::state::Vm {
        initialized_generation: Some(1),
        ..Default::default()
    };
    {
        let (mut journal, mut snapshot) = SqliteJournal::open(directory).unwrap();
        for index in 0..jobs {
            insert_leftover(&mut snapshot, directory, &job_id(index));
        }
        let key = crate::state::SANDBOX_KEY.to_owned();
        snapshot.vms.insert(key, runner.clone());
        crate::journal::Journal::store(&mut journal, &snapshot).unwrap();
    }
    let fake = Arc::new(Fake::default());
    let runtime = restart(&storage, &fake);
    runtime.recover().unwrap();
    assert!(runtime.job_streams.lock().unwrap().is_empty());
    let counts = || {
        let host = runtime.host.lock().unwrap();
        let ledger = &host.snapshot.per_job;
        [
            ledger.executions.len(),
            ledger.disks.len(),
            host.snapshot.vms.len() - 1,
        ]
    };
    assert_eq!(counts(), [jobs; 3]);
    let mut now = unix_ms();
    let mut before = counts();
    let mut passes = 0;
    while before != [0; 3] {
        runtime.tick_jobs(now).unwrap();
        let after = counts();
        for (before, after) in before.into_iter().zip(after) {
            assert!(before - after <= FORGET_BATCH);
        }
        assert!(after[0] < before[0] || before[0] == 0);
        assert!(after[1] >= after[0], "an execution kept without its disk");
        assert_eq!(
            std::fs::read_dir(directory.join("replay")).unwrap().count(),
            after[0],
            "a deleted execution leaves no replay"
        );
        // Only the paced pass deletes, not the ticks between.
        runtime.tick_jobs(now + 100).unwrap();
        assert_eq!(counts(), after);
        before = after;
        now += FINISHED_PASS_MS;
        passes += 1;
    }
    assert!(passes >= 2);
    assert!(fake.calls.lock().unwrap().is_empty());
    drop(runtime);
    let (_, stored) = SqliteJournal::open(directory).unwrap();
    assert!(stored.per_job.executions.is_empty());
    assert!(stored.per_job.disks.is_empty());
    let vms: Vec<_> = stored.vms.iter().collect();
    assert_eq!(vms, [(&crate::state::SANDBOX_KEY.to_owned(), &runner)]);
}

/// Prints how long the first passes after a start take with as many old
/// records as a server has gathered in weeks.
#[test]
#[ignore = "measurement; run with cargo test and --ignored --nocapture"]
fn large_backlog_pass_time() {
    let jobs: usize = std::env::var("MOTOR_BACKLOG_JOBS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(75_000);
    let storage = Storage::new();
    let directory = storage.root.path();
    {
        let (mut journal, mut snapshot) = SqliteJournal::open(directory).unwrap();
        for index in 0..jobs {
            let job = job_id(index);
            if index == 0 {
                insert_leftover(&mut snapshot, directory, &job);
                continue;
            }
            // Enough folders for the first passes; more could fill a small
            // scratch disk.
            if index < 5_000 {
                let index = br#"{"version":1,"entries":[],"last_seq":null,"terminal":false}"#;
                write_replay(directory, &job, &[("index.json".into(), index.to_vec())]);
            }
            let template = snapshot.per_job.executions[&job_id(0)].clone();
            let mut execution = template;
            execution.claims.jti = job.clone();
            execution.disk_id = format!("ws-{}", &job[24..]);
            let disk = snapshot.per_job.disks.values().next().unwrap().clone();
            snapshot
                .per_job
                .disks
                .insert(execution.disk_id.clone(), disk);
            let vm = snapshot.vms.values().next().unwrap().clone();
            snapshot.vms.insert(job.clone(), vm);
            snapshot.per_job.executions.insert(job, execution);
        }
        crate::journal::Journal::store(&mut journal, &snapshot).unwrap();
    }
    let runtime = restart(&storage, &Arc::new(Fake::default()));
    let began = std::time::Instant::now();
    // Releases every finished job once, as each start does.
    runtime.settle_finished_jobs(unix_ms(), &mut None);
    println!("{jobs} jobs; first settle: {:?}", began.elapsed());
    let mut slowest = Duration::ZERO;
    let mut passes = 0;
    let mut total = Duration::ZERO;
    while !kept(&runtime).is_empty() || !runtime.host.lock().unwrap().snapshot.vms.is_empty() {
        let left = kept(&runtime).len();
        let began = std::time::Instant::now();
        runtime.forget_finished_jobs().unwrap();
        let elapsed = began.elapsed();
        if passes < 5 {
            println!(
                "  pass {}: {elapsed:?}, {} executions",
                passes + 1,
                left - kept(&runtime).len()
            );
        }
        slowest = slowest.max(elapsed);
        total += elapsed;
        passes += 1;
    }
    println!(
        "  {passes} passes, slowest {slowest:?}, mean {:?}",
        total / passes
    );
}

#[test]
fn a_replay_that_cannot_be_deleted_keeps_its_execution_and_no_other() {
    let storage = Storage::new();
    let directory = storage.root.path();
    let (stuck, other) = (job_id(0), job_id(1));
    {
        let (mut journal, mut snapshot) = SqliteJournal::open(directory).unwrap();
        for job in [&stuck, &other] {
            insert_leftover(&mut snapshot, directory, job);
        }
        crate::journal::Journal::store(&mut journal, &snapshot).unwrap();
    }
    let unknown = directory.join("replay").join(&stuck).join("unknown");
    std::fs::write(&unknown, "kept by hand").unwrap();
    let runtime = restart(&storage, &Arc::new(Fake::default()));
    let now = unix_ms();
    runtime.tick_jobs(now).unwrap_err();
    assert_eq!(kept(&runtime), [stuck.as_str()]);
    std::fs::remove_file(unknown).unwrap();
    runtime.tick_jobs(now + FINISHED_PASS_MS).unwrap();
    assert_eq!(kept(&runtime), [""; 0]);
}

#[test]
fn a_vm_without_an_exit_report_is_stopped_before_its_execution_is_deleted() {
    let storage = Storage::new();
    let directory = storage.root.path();
    let job = job_id(0);
    {
        let (mut journal, mut snapshot) = SqliteJournal::open(directory).unwrap();
        insert_leftover(&mut snapshot, directory, &job);
        let execution = snapshot.per_job.executions.get_mut(&job).unwrap();
        let evidence = execution.evidence.as_mut().unwrap();
        evidence.exit = None;
        evidence.acknowledged = false;
        evidence.evidence_expired = true;
        crate::journal::Journal::store(&mut journal, &snapshot).unwrap();
    }
    let fake = Arc::new(Fake::default());
    fake.fail_stop.store(true, Ordering::Release);
    fake.defer_stop_exit.store(true, Ordering::Release);
    let runtime = restart(&storage, &fake);
    let now = unix_ms();
    runtime.tick_jobs(now).unwrap_err();
    assert_eq!(kept(&runtime), [job.as_str()]);
    fake.fail_stop.store(false, Ordering::Release);
    // After a failure the next pass takes the jobs behind this one, here none.
    runtime.tick_jobs(now + FINISHED_PASS_MS).unwrap();
    assert_eq!(fake.calls.lock().unwrap().len(), 1);
    runtime.tick_jobs(now + 2 * FINISHED_PASS_MS).unwrap();
    assert_eq!(fake.calls.lock().unwrap().len(), 2);
    assert_eq!(kept(&runtime), [job.as_str()], "its report may still come");
    runtime.tick_jobs(now + 3 * FINISHED_PASS_MS).unwrap();
    assert_eq!(kept(&runtime), [""; 0]);
    assert_eq!(
        *fake.calls.lock().unwrap(),
        [format!("stop:{job}"), format!("stop:{job}")]
    );
}

/// Prints what finished jobs hold in memory: with every replay still open, as
/// before replays were closed, once they are closed, and after the retention.
#[test]
#[ignore = "measurement; run with cargo test and --ignored --nocapture, and ulimit -n 10000"]
fn finished_job_memory() {
    const JOBS: usize = 5_000;
    let frames: usize = std::env::var("MOTOR_REPLAY_FRAMES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(200);
    let storage = Storage::new();
    let directory = storage.root.path();
    let (host, records) = held_by(|| {
        let mut host = retained_host(directory, JOBS);
        let mut next = host.snapshot.clone();
        next.per_job.executions.remove(LIVE);
        next.leases.remove(LIVE);
        next.billing.remove(LIVE);
        host.save(next).unwrap();
        host
    });
    // One replay written frame by frame, then copied for every job.
    let template = "00000000-0000-7000-8000-00000000fffe";
    let mut store = crate::replay::Store::open(directory, template).unwrap();
    let output = "x".repeat(4096);
    for seq in 1..=frames {
        let frame = json!({"type":"output","seq":seq,"stream":"stdout","bytes":output});
        store.append(&encoded(&frame)).unwrap();
    }
    store
        .append(&encoded(&refusal(template, "queue_wait_exceeded", "test")))
        .unwrap();
    drop(store);
    let folder = directory.join("replay").join(template);
    let files: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), std::fs::read(entry.path()).unwrap())
        })
        .collect();
    for index in 0..JOBS {
        write_replay(directory, &job_id(index), &files);
    }
    let runtime =
        Runtime::with_job_resources("host".into(), host, Arc::new(Fake::default()), storage);
    let (_, streams) = held_by(|| {
        for index in 0..JOBS {
            // An open replay is a file descriptor: this fails, rather than
            // measuring closed replays, when the process may not hold enough.
            let stream = runtime.job_stream(&job_id(index)).unwrap();
            let stored = stream.with_store(|store| Ok(store.len())).unwrap();
            assert_eq!(stored, frames + 1);
        }
    });
    let (_, launches) = held_by(|| {
        for index in 0..JOBS {
            let mut launches = runtime.job_launches.lock().unwrap();
            launches.insert(job_id(index), Default::default());
            let mut stops = runtime.job_stops.lock().unwrap();
            stops.insert(job_id(index), Default::default());
        }
    });
    let per_job = |bytes: i64| bytes / JOBS as i64;
    println!("{JOBS} finished jobs of {frames} output frames, bytes per job:");
    println!(
        "  lease, billing and execution records: {}",
        per_job(records)
    );
    println!("  open replays: {}", per_job(streams));
    println!("  launch state and stop locks: {}", per_job(launches));

    let now = unix_ms();
    let (_, unloaded) = held_by(|| runtime.tick_jobs(now).unwrap());
    assert!(runtime.job_streams.lock().unwrap().is_empty());
    let day = records + streams + launches + unloaded;
    println!("  kept within the retention now: {}", per_job(day));

    let mut at = now + 2 * crate::billing::REPLAY_RETENTION_MS;
    let mut slowest = Duration::ZERO;
    let (_, forgotten) = held_by(|| {
        while !kept(&runtime).is_empty() {
            let began = std::time::Instant::now();
            runtime.tick_jobs(at).unwrap();
            // The first ticks delete the leases and billing records.
            slowest = slowest.max(began.elapsed());
            at += FINISHED_PASS_MS;
        }
        runtime.tick_jobs(at).unwrap();
    });
    println!(
        "  kept after the retention now: {}",
        per_job(day + forgotten)
    );
    println!("  slowest tick while deleting: {slowest:?}");
}

fn encoded(frame: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(frame).unwrap();
    [(body.len() as u32).to_be_bytes().as_slice(), &body].concat()
}
