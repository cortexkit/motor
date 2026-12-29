use super::{claims, JOB, JOB2, JOB3, RUNNER};
use motor_host::billing::{JobBilling, Request};
use motor_host::closure::ClosedTenant;
use motor_host::journal::{FileJournal, Journal};
use motor_host::state::{Lease, LeaseState, Refusal, Snapshot, Vm};
use motor_host::store::SqliteJournal;
use motor_lease::{Usage, UsageOutcome};
use std::path::Path;

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap()
}

fn lease(job: &str, state: LeaseState) -> Lease {
    Lease {
        claims: claims(job),
        cache_write: true,
        tenant: RUNNER.into(),
        state,
        delivered: true,
        replacing: false,
        started_at_ms: Some(1),
        ended_at_ms: (state == LeaseState::Ended).then_some(2),
        highest_seq: 7,
        refusal: None,
        ignored: true,
        confirmed_deadline_ms: None,
    }
}

fn request(job: Option<&str>, created_ms: u64) -> Request {
    Request {
        path: "/v1/hosts/host/usage".into(),
        body: b"{\"usage\":1}".to_vec(),
        created_ms,
        job: job.map(Into::into),
    }
}

/// A snapshot with every field set away from its default, so a field the
/// store forgets to write or read changes the round trip.
fn full() -> Snapshot {
    let mut s = Snapshot::default();
    s.leases.insert(JOB.into(), lease(JOB, LeaseState::Started));
    s.leases.insert(JOB2.into(), lease(JOB2, LeaseState::Ended));
    s.nonces.insert("nonce".into(), 99);
    s.vms.insert(
        RUNNER.into(),
        Vm {
            initialized_generation: Some(3),
            stop_pending: true,
            event_seq: 11,
        },
    );
    s.zero_usage.insert(
        JOB3.into(),
        Usage {
            job_id: JOB3.into(),
            vcpus: 2,
            started_at_ms: 0,
            ended_at_ms: 5,
            mem_peak_mib: None,
            egress_bytes: Some(1),
            outcome: UsageOutcome::Lost,
            mem_working_peak_mib: None,
            mem_over_mib_ms: None,
            oom_kill: None,
        },
    );
    s.pending_cancels.insert(JOB.into(), RUNNER.into());
    s.billing.insert(
        JOB2.into(),
        JobBilling {
            terminal_live: true,
            host_settled: true,
            mem_peak_mib: Some(512),
            terminal: Some(serde_json::json!({"type": "terminal"})),
            ..Default::default()
        },
    );
    s.closed.insert(RUNNER.into(), ClosedTenant::default());
    s.outbox.push(request(Some(JOB2), 10));
    s.expired_outbox.push(request(Some(JOB3), 4));
    s.rejected_outbox.push(request(None, 3));
    s.counter = 42;
    s.last_alive = 1_800_000_000_000;
    s.draining = true;
    s.accept_until_ms = Some(1_800_000_030_000);
    s.per_job.disks.insert(
        "ws-test".into(),
        motor_host::state::jobs::WorkspaceDisk {
            repository_key: Some("repository-key".into()),
            forked_from: Some("ws-donor".into()),
            forked: true,
            storage: Some(motor_host::state::jobs::storage::Disk::new(1024, 123)),
            sub: claims(JOB).sub,
            workspace_key_hash: claims(JOB).workspace_key_hash.unwrap(),
            queue: vec![JOB.into()],
            attached_job: Some(JOB.into()),
            quarantined: false,
            recovery: None,
            recovery_result: None,
            recovery_retries: Some(motor_host::state::jobs::recovery::Retries {
                failed: 2,
                timed_out: 1,
                not_before_ms: Some(131),
            }),
            deleted: false,
            have: vec![motor_protocol::MirrorRef {
                repository: Some("/repo".into()),
                dependency: None,
                reference: "refs/snapshots/held".into(),
                commit: "held".into(),
            }],
        },
    );
    s.per_job.executions.insert(
        JOB.into(),
        motor_host::state::jobs::Execution {
            relayed_return_paths: None,
            usage_accepted_at_ms: None,
            usage_refused: None,
            image_generation: None,
            final_replay_reservation_bytes: None,
            replay_completion: Some(motor_host::state::jobs::storage::ReplayCompletion::Terminal),
            replay_reservation_bytes: Some(
                motor_host::state::jobs::storage::REPLAY_RESERVATION_BYTES,
            ),
            evidence: Some(motor_host::state::settlement::Evidence {
                winner: Some(motor_host::state::settlement::Winner::HostStop),
                stop: Some(motor_host::state::settlement::Stop {
                    cause: motor_host::state::settlement::StopCause::HostOom,
                    at_ms: 123,
                }),
                exit: Some(motor_host::state::settlement::Receipt {
                    job_id: JOB.into(),
                    oom_kill: 3,
                    egress_bytes: Some(23),
                }),
                acknowledged: true,
                unclean_stop: Some(true),
                usage_inputs: Some(motor_host::state::settlement::UsageInputs {
                    started_at_ms: 1,
                    ended_at_ms: 2,
                    outcome: UsageOutcome::Signal,
                    mem_peak_mib: Some(3),
                    mem_working_peak_mib: Some(Some(4)),
                    mem_over_mib_ms: Some(Some(5)),
                    oom_kill: Some(motor_lease::OomKill::HostOom),
                }),
                evidence_expired: true,
                gone_at_ms: Some(122),
                last_known_ms: Some(121),
                memory: Some(motor_protocol::MemorySample {
                    jti: JOB.parse().unwrap(),
                    mem_working_peak_mib: Some(123),
                    mem_over_mib_ms: Some(Some(456)),
                }),
            }),
            boot_started_at_ms: None,
            claims: claims(JOB),
            disk_id: "ws-test".into(),
            memory_debit_mib: 16_640,
            guest_ram_mib: 21_846,
            boot_started: true,
            runner_hello: false,
            ended: false,
            have_invalidated: true,
        },
    );
    s
}

fn reopen(dir: &Path) -> Snapshot {
    SqliteJournal::open(dir).unwrap().1
}

#[test]
fn discarded_heartbeats_expire_by_creation_time_even_across_a_restart() {
    use motor_host::billing::{RECORD_RETENTION_MS, RETENTION_INTERVAL_MS};
    use motor_host::state::Host;

    let dir = scratch();
    let open = || {
        let (journal, snapshot) = SqliteJournal::open(dir.path()).unwrap();
        let [_, per_job] = super::host_settings();
        Host::new(per_job, snapshot, Box::new(journal))
    };
    let mut host = open();
    let created = super::NOW * 1000;
    let heartbeat = Request {
        path: "/v1/hosts/host/heartbeat".into(),
        body: br#"{"warm":[{"workspace_key_hash":"test-folder"}]}"#.to_vec(),
        created_ms: created,
        job: None,
    };
    host.snapshot.expired_outbox.push(heartbeat.clone());
    host.reject_request(&heartbeat).unwrap();
    let cutoff = created + RECORD_RETENTION_MS;
    host.retention_tick(cutoff).unwrap();
    assert_eq!(
        host.snapshot.rejected_outbox,
        std::slice::from_ref(&heartbeat)
    );
    drop(host);

    // The next sweep after startup uses wall time, not the age of this process.
    let mut restarted = open();
    assert_eq!(
        restarted.snapshot.rejected_outbox,
        restarted.snapshot.expired_outbox
    );
    assert_eq!(restarted.snapshot.rejected_outbox, [heartbeat]);
    let now = cutoff + RETENTION_INTERVAL_MS;
    restarted.start_billing(now).unwrap();
    restarted.retention_tick(now).unwrap();
    drop(restarted);
    let persisted = reopen(dir.path());
    assert!(persisted.rejected_outbox.is_empty());
    assert!(persisted.expired_outbox.is_empty());
}

#[test]
fn sqlite_journal_round_trips_every_field_through_each_change() {
    let dir = scratch();
    let (mut journal, start) = SqliteJournal::open(dir.path()).unwrap();
    assert_eq!(start, Snapshot::default());
    let mut s = full();
    journal.store(&s).unwrap();
    // An update, a removal of a non-job entry, a new job and new values.
    s.leases.get_mut(JOB).unwrap().highest_seq = 8;
    s.pending_cancels.clear();
    s.leases
        .insert(JOB3.into(), lease(JOB3, LeaseState::Reserved));
    s.outbox.clear();
    s.counter = 43;
    s.draining = false;
    s.per_job.executions.get_mut(JOB).unwrap().runner_hello = true;
    journal.store(&s).unwrap();
    // A finished job leaving the host, as the retention pass removes it.
    s.leases.remove(JOB2);
    s.billing.remove(JOB2);
    s.per_job.disks.get_mut("ws-test").unwrap().quarantined = true;
    s.leases.get_mut(JOB).unwrap().refusal = Some(Refusal::Auth);
    journal.store(&s).unwrap();
    drop(journal);
    assert_eq!(reopen(dir.path()), s);
}

#[test]
fn first_open_imports_the_whole_file_journal_once_and_sets_it_aside() {
    let dir = scratch();
    let (mut file, _) = FileJournal::open(dir.path()).unwrap();
    file.store(&full()).unwrap();
    let (_, imported) = SqliteJournal::open(dir.path()).unwrap();
    assert_eq!(imported, full());
    assert!(!dir.path().join("journal.json").exists());
    assert!(dir.path().join("journal.json.imported").exists());
    // A stray file journal appearing later is not imported over the store.
    let (mut file, _) = FileJournal::open(dir.path()).unwrap();
    file.store(&Snapshot::default()).unwrap();
    assert_eq!(reopen(dir.path()), full());
}

#[test]
fn a_removed_job_stays_removed_when_an_older_copy_of_the_database_returns() {
    let dir = scratch();
    let db = dir.path().join("store.db");
    let (mut journal, _) = SqliteJournal::open(dir.path()).unwrap();
    let mut s = full();
    journal.store(&s).unwrap();
    // Closing the only connection checkpoints the write-ahead log into the
    // database file, so the copy holds the finished job.
    drop(journal);
    let older = dir.path().join("older.db");
    std::fs::copy(&db, &older).unwrap();
    let (mut journal, _) = SqliteJournal::open(dir.path()).unwrap();
    s.leases.remove(JOB2);
    s.billing.remove(JOB2);
    journal.store(&s).unwrap();
    drop(journal);
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(dir.path().join(format!("store.db{suffix}")));
    }
    std::fs::rename(&older, &db).unwrap();
    let restored = reopen(dir.path());
    assert!(!restored.leases.contains_key(JOB2));
    assert!(!restored.billing.contains_key(JOB2));
    assert!(restored.leases.contains_key(JOB));
}

#[test]
fn export_writes_the_file_journal_and_the_next_open_imports_it_again() {
    let dir = scratch();
    let (mut journal, _) = SqliteJournal::open(dir.path()).unwrap();
    journal.store(&full()).unwrap();
    drop(journal);
    let written = SqliteJournal::export(dir.path()).unwrap();
    let (_, exported) = FileJournal::open(dir.path()).unwrap();
    assert_eq!(written, dir.path().join("journal.json"));
    assert_eq!(exported, full());
    // What an older binary changes in that file is what the next open serves.
    let mut older = full();
    older.counter = 77;
    older.leases.remove(JOB);
    let (mut file, _) = FileJournal::open(dir.path()).unwrap();
    file.store(&older).unwrap();
    assert_eq!(reopen(dir.path()), older);
}

#[test]
fn a_second_writer_is_refused_while_the_first_holds_the_store() {
    let dir = scratch();
    let (_journal, _) = SqliteJournal::open(dir.path()).unwrap();
    assert!(SqliteJournal::open(dir.path()).is_err());
}

/// Measures one output-sequence update against a copy of a live host's
/// journal, through the whole-file journal and through SQLite. Run by hand:
/// `MOTOR_HOST_STORE_BENCH=<dir holding journal.json> cargo test --release
/// -p motor-host store_cost_on_a_live_journal -- --ignored --nocapture`.
#[test]
#[ignore = "needs a copy of a live journal"]
fn store_cost_on_a_live_journal() {
    let source = std::env::var("MOTOR_HOST_STORE_BENCH").expect("MOTOR_HOST_STORE_BENCH");
    let bytes = std::fs::read(Path::new(&source).join("journal.json")).unwrap();
    let live: Snapshot = serde_json::from_slice(&bytes).unwrap();
    let job = live
        .leases
        .iter()
        .find(|(_, l)| l.state == LeaseState::Started)
        .or_else(|| live.leases.iter().next())
        .map(|(job, _)| job.clone())
        .unwrap();
    const ROUNDS: u64 = 100;
    let bump = |s: &mut Snapshot| s.leases.get_mut(&job).unwrap().highest_seq += 1;
    for (name, mut journal) in [
        (
            "file",
            Box::new(FileJournal::open(scratch().keep().as_path()).unwrap().0) as Box<dyn Journal>,
        ),
        (
            "sqlite",
            Box::new(SqliteJournal::open(scratch().keep().as_path()).unwrap().0),
        ),
    ] {
        let mut s = live.clone();
        journal.store(&s).unwrap();
        let started = std::time::Instant::now();
        for _ in 0..ROUNDS {
            bump(&mut s);
            journal.store(&s).unwrap();
        }
        println!(
            "{name}: {} leases, {:?} per output-sequence update",
            s.leases.len(),
            started.elapsed() / ROUNDS as u32
        );
    }
}
