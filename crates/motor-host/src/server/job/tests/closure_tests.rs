use super::*;
use crate::closure::{closed_subjects, REMOVAL_OVERDUE_MS, REMOVAL_RETRY_MS, RUNNER_RETENTION_MS};
use crate::state::{Admission, Refusal};
use crate::store::SqliteJournal;
use std::collections::BTreeSet;

const SUBJECT: &str = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV";
const OTHER: &str = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAW";
const JOB3: &str = "00000000-0000-7000-8000-000000000003";

fn report(host: &mut Host, at: u64) {
    let reply = json!({"closed_subjects":[SUBJECT]});
    host.close_subjects(&closed_subjects(&reply), at).unwrap();
}

fn sample_at(host: &mut Host, at_ms: u64) {
    host.record_host_resources(HostResources {
        at_ms,
        job_vm_headroom_mib: u64::MAX,
        available_mem_mib: 1000,
        vcpu_ceiling: 2,
        permit_budget: 4,
    });
}

fn park(host: &mut Host, c: Claims, at: u64, quarantined: bool) -> String {
    let job = c.jti.clone();
    sample_at(host, at);
    host.claim(c, at).unwrap();
    if quarantined {
        host.begin_job_boot_at(&job, at).unwrap().unwrap();
    }
    host.job_refused(&job, refusal(&job, "cancelled", "cancelled"), at)
        .unwrap();
    host.job_stopped_at(&job, quarantined, at).unwrap();
    host.snapshot.per_job.executions[&job].disk_id.clone()
}

fn deletions(fake: &Fake) -> Vec<String> {
    fake.calls
        .lock()
        .unwrap()
        .iter()
        .filter_map(|call| call.strip_prefix("delete:").map(str::to_owned))
        .collect()
}

fn wait_for_worker(runtime: &Runtime) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while runtime.removal_workers.lock().unwrap().contains(SUBJECT) {
        assert!(
            std::time::Instant::now() < deadline,
            "account removal worker did not finish"
        );
        std::thread::yield_now();
    }
}

#[test]
fn reported_closure_refuses_run_but_accepts_attach() {
    let (runtime, _, _) = fixture();
    let now = unix_ms();
    let mut host = runtime.host.lock().unwrap();
    sample_at(&mut host, now);
    let mut c = claims(JOB);
    host.claim(c.clone(), now).unwrap();
    let reply = json!({"closed_subjects":[SUBJECT, OTHER]});
    host.close_subjects(&closed_subjects(&reply), now).unwrap();
    let logs = crate::test_logs::capture(|| {
        let refusal = host.claim(claims(JOB2), now).unwrap_err();
        assert_eq!(refusal.refusal(), Refusal::Auth);
    });
    assert!(
        logs.iter().any(|line| line.contains("account_closed")),
        "{logs:?}"
    );
    assert!(host.is_closed(OTHER));
    c.purpose = Purpose::Attach;
    assert_eq!(host.claim(c, now).unwrap().1, Admission::Ready);
}

#[test]
fn never_held_closed_subject_refuses_first_run_after_restart() {
    let (runtime, _, storage) = fixture();
    let now = unix_ms();
    let settings = {
        let mut host = runtime.host.lock().unwrap();
        assert!(host.snapshot.per_job.executions.is_empty());
        assert!(host.snapshot.per_job.disks.is_empty());
        report(&mut host, now);
        host.settings.clone()
    };
    drop(runtime);
    let (journal, snapshot) = crate::journal::FileJournal::open(storage.root.path()).unwrap();
    let mut host = Host::new(BTreeMap::new(), snapshot, Box::new(journal));
    host.settings = settings;
    sample_at(&mut host, now);
    let logs = crate::test_logs::capture(|| {
        assert_eq!(
            host.claim(claims(JOB), now).unwrap_err().refusal(),
            Refusal::Auth
        );
    });
    assert!(
        logs.iter().any(|line| line.contains("account_closed")),
        "{logs:?}"
    );
    let mut open = claims(JOB2);
    open.sub = OTHER.into();
    assert!(host.claim(open, now).is_ok());
}

#[test]
fn closed_gone_sorts_deduplicates_and_caps_valid_account_and_org_subjects() {
    let (runtime, _, _) = fixture();
    let mut host = runtime.host.lock().unwrap();
    let ordered: Vec<_> = (0..513)
        .map(|i| format!("acct:{i:026}"))
        .chain((0..513).map(|i| format!("org:{i:026}")))
        .collect();
    let mut reply: Vec<_> = ordered.iter().rev().map(|sub| json!(sub)).collect();
    reply.extend([
        json!(ordered[0]),
        json!(8),
        json!("acct:80000000000000000000000000"),
        json!("acct:0000000000000000000000000I"),
    ]);
    let subjects = closed_subjects(&json!({"closed_subjects": reply}));
    host.close_subjects(&subjects, unix_ms()).unwrap();
    let gone = host.closed_gone(&subjects.into_iter().collect());
    assert_eq!(gone, ordered[..1024]);
    assert!(motor_lease::valid_closed_gone(&gone));
}

#[test]
fn closed_account_replay_is_erased_without_broker_usage_acceptance() {
    let (runtime, _, storage) = fixture();
    let now = unix_ms();
    let listed = BTreeSet::from([SUBJECT.into()]);
    {
        let mut host = runtime.host.lock().unwrap();
        park(&mut host, claims(JOB), now, false);
        let mut other = claims(JOB2);
        other.sub = OTHER.into();
        park(&mut host, other, now, false);
        report(&mut host, now);
        host.billing_tick(now + crate::billing::DELIVERY_GRACE_MS)
            .unwrap();
        assert!(host
            .snapshot
            .outbox
            .iter()
            .any(|r| r.job.as_deref() == Some(JOB)));
    }
    let stream = runtime.job_stream(JOB).unwrap();
    assert!(stream.with_store(|store| Ok(store.ended())).unwrap());
    assert!(runtime
        .job_stream(JOB2)
        .unwrap()
        .with_store(|store| Ok(store.ended()))
        .unwrap());
    let due = now + RUNNER_RETENTION_MS;
    runtime.remove_closed_account(SUBJECT, due - 1);
    assert!(crate::replay::present(storage.root.path(), JOB).unwrap());
    assert!(runtime.host.lock().unwrap().closed_gone(&listed).is_empty());

    // An unexpected entry prevents the directory from being removed. The
    // failed cleanup must not confirm erasure even after the checkout is gone.
    let unexpected = storage
        .root
        .path()
        .join("replay")
        .join(JOB)
        .join("unexpected");
    std::fs::write(&unexpected, b"retained").unwrap();
    runtime.remove_closed_account(SUBJECT, due);
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(host.snapshot.closed[SUBJECT].attempts, 1);
        assert!(!host
            .heartbeat_unlogged(due, 0, true)
            .warm
            .iter()
            .any(|w| w.tenant == SUBJECT));
        assert!(host.closed_gone(&listed).is_empty());
    }
    std::fs::remove_file(unexpected).unwrap();
    runtime.remove_closed_account(SUBJECT, due + REMOVAL_RETRY_MS);
    assert!(!crate::replay::present(storage.root.path(), JOB).unwrap());
    assert!(crate::replay::present(storage.root.path(), JOB2).unwrap());
    assert!(stream.with_store(|_| Ok(())).is_err());
    let host = runtime.host.lock().unwrap();
    assert!(host.snapshot.per_job.executions[JOB]
        .usage_accepted_at_ms
        .is_none());
    assert!(host
        .snapshot
        .outbox
        .iter()
        .any(|r| r.job.as_deref() == Some(JOB)));
    assert_eq!(host.closed_gone(&listed), [SUBJECT]);
}

#[test]
fn tick_deletes_only_idle_checkout_disks_of_the_closed_account_after_retention() {
    let (runtime, fake, _) = fixture();
    let now = unix_ms();
    let (quarantined, latest, open) = {
        let mut host = runtime.host.lock().unwrap();
        let quarantined = park(&mut host, claims(JOB), now - RUNNER_RETENTION_MS, true);
        assert!(host.snapshot.per_job.disks[&quarantined].quarantined);
        let mut other = claims(JOB2);
        other.sub = OTHER.into();
        let open = park(&mut host, other, now, false);
        let mut running = claims(JOB3);
        running.workspace_key_hash = Some(motor_lease::base64url(&[6; 32]));
        let id = host.claim(running, now).unwrap().0;
        host.begin_job_boot_at(JOB3, now).unwrap().unwrap();
        host.job_runner_hello(JOB3).unwrap();
        host.delivered(id).unwrap();
        host.job_started(JOB3, now).unwrap();
        let latest = host.snapshot.per_job.executions[JOB3].disk_id.clone();
        report(&mut host, now);
        assert!(host
            .closed_gone(&BTreeSet::from([SUBJECT.into()]))
            .is_empty());
        (quarantined, latest, open)
    };
    runtime.start_removals(now).unwrap();
    assert!(runtime.removal_workers.lock().unwrap().is_empty());
    assert!(deletions(&fake).is_empty());
    let ended = now + 5_000;
    {
        let mut host = runtime.host.lock().unwrap();
        let terminal = json!({"type":"terminal","job_id":JOB3,"outcome":{"type":"exit","code":0},"wall_ms":5000,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null});
        host.receive_terminal(JOB3, terminal, ended).unwrap();
        host.job_stopped_at(JOB3, false, ended).unwrap();
        assert_eq!(host.snapshot.leases[JOB3].ended_at_ms, Some(ended));
    }
    runtime.tick(ended + RUNNER_RETENTION_MS - 1).unwrap();
    assert!(runtime.removal_workers.lock().unwrap().is_empty());
    assert!(deletions(&fake).is_empty());
    let due = ended + RUNNER_RETENTION_MS;
    assert_eq!(
        runtime
            .host
            .lock()
            .unwrap()
            .heartbeat_unlogged(due, 0, true)
            .warm
            .len(),
        3
    );
    runtime.tick(due).unwrap();
    wait_for_worker(&runtime);
    let mut expected = [quarantined.clone(), latest.clone()];
    expected.sort();
    assert_eq!(deletions(&fake), expected);
    let mut host = runtime.host.lock().unwrap();
    assert_eq!(host.snapshot.closed[SUBJECT].removed_ms, Some(due));
    assert!(host.snapshot.closed[SUBJECT].quarantine.is_none());
    for disk in [&quarantined, &latest] {
        assert!(host.snapshot.per_job.disks[disk].deleted);
        assert!(!host.snapshot.per_job.disks[disk].quarantined);
    }
    assert!(!host.snapshot.per_job.disks[&open].deleted);
    let warm = host.heartbeat_unlogged(due, 0, true).warm;
    assert_eq!(warm.len(), 1);
    assert_eq!(warm[0].vm, open);
    host.prune_retention(due + 365 * RUNNER_RETENTION_MS)
        .unwrap();
    assert!(host.is_closed(SUBJECT));
}

#[test]
fn a_prior_checkout_removal_is_not_proof_that_replay_was_erased() {
    let (runtime, fake, storage) = fixture();
    let now = unix_ms();
    let due = now + RUNNER_RETENTION_MS;
    let listed = BTreeSet::from([SUBJECT.into()]);
    let disk = {
        let mut host = runtime.host.lock().unwrap();
        let disk = park(&mut host, claims(JOB), now, false);
        report(&mut host, now);
        disk
    };
    assert!(runtime
        .job_stream(JOB)
        .unwrap()
        .with_store(|store| Ok(store.ended()))
        .unwrap());
    {
        let mut host = runtime.host.lock().unwrap();
        // A previous host version completed the closure without touching replay.
        let deletion = host
            .begin_closed_workspace_deletion(SUBJECT, &disk)
            .unwrap()
            .unwrap();
        deletion.delete(&*fake).unwrap();
        host.finish_workspace_deletion(&deletion).unwrap();
        host.finish_account_removal(SUBJECT, due).unwrap();
        assert!(host.is_removed(SUBJECT));
        assert!(host.closed_gone(&listed).is_empty());
        report(&mut host, due);
        assert!(!host.is_removed(SUBJECT));
    }
    runtime.remove_closed_account(SUBJECT, due);
    assert!(!crate::replay::present(storage.root.path(), JOB).unwrap());
    assert_eq!(deletions(&fake), [disk]);
    assert_eq!(runtime.host.lock().unwrap().closed_gone(&listed), [SUBJECT]);
}

#[test]
fn failed_removal_backs_off_and_logs_overdue_once() {
    let (runtime, fake, _) = fixture();
    let now = unix_ms();
    let disk = {
        let mut host = runtime.host.lock().unwrap();
        let disk = park(&mut host, claims(JOB), now, false);
        report(&mut host, now);
        disk
    };
    fake.disk_holders
        .lock()
        .unwrap()
        .insert(disk.clone(), "held".into());
    let due = now + RUNNER_RETENTION_MS;
    runtime.remove_closed_account(SUBJECT, due);
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(host.snapshot.closed[SUBJECT].attempts, 1);
        assert_eq!(
            host.snapshot.closed[SUBJECT].retry_at_ms,
            due + REMOVAL_RETRY_MS
        );
        assert!(
            host.snapshot.per_job.disks[&disk]
                .storage
                .as_ref()
                .unwrap()
                .closure_deletion
        );
    }
    runtime.start_removals(due + REMOVAL_RETRY_MS - 1).unwrap();
    assert!(runtime.removal_workers.lock().unwrap().is_empty());
    assert_eq!(deletions(&fake), std::slice::from_ref(&disk));
    runtime.remove_closed_account(SUBJECT, due + REMOVAL_RETRY_MS);
    let overdue = now + REMOVAL_OVERDUE_MS;
    {
        let mut host = runtime.host.lock().unwrap();
        assert_eq!(host.snapshot.closed[SUBJECT].attempts, 2);
        assert_eq!(
            host.snapshot.closed[SUBJECT].retry_at_ms,
            due + 3 * REMOVAL_RETRY_MS
        );
        let logs = crate::test_logs::capture(|| {
            host.removals_due(overdue - 1).unwrap();
            assert!(!host.snapshot.closed[SUBJECT].overdue_logged);
            assert_eq!(host.removals_due(overdue).unwrap(), [SUBJECT]);
            assert!(host.snapshot.closed[SUBJECT].overdue_logged);
            host.removals_due(overdue + 1).unwrap();
        });
        let overdue_logs: Vec<_> = logs
            .iter()
            .filter(|l| l.contains("tenant_removal_overdue:"))
            .collect();
        assert_eq!(overdue_logs.len(), 1, "{logs:?}");
        assert!(overdue_logs[0].starts_with("ERROR ") && overdue_logs[0].contains(SUBJECT));
    }
    fake.disk_holders.lock().unwrap().clear();
    runtime.start_removals(overdue).unwrap();
    wait_for_worker(&runtime);
    assert_eq!(deletions(&fake), [disk.clone(), disk.clone(), disk]);
    assert!(runtime.host.lock().unwrap().is_removed(SUBJECT));
}

#[test]
fn pressure_eviction_skips_a_closure_intent_in_backoff() {
    let (runtime, fake, _) = fixture();
    let now = unix_ms();
    let (closed, open) = {
        let mut host = runtime.host.lock().unwrap();
        let closed = park(&mut host, claims(JOB), now, false);
        let mut other = claims(JOB2);
        other.sub = OTHER.into();
        let open = park(&mut host, other, now + 1, false);
        report(&mut host, now + 1);
        (closed, open)
    };
    let due = now + RUNNER_RETENTION_MS;
    fake.disk_holders
        .lock()
        .unwrap()
        .insert(closed.clone(), "held".into());
    runtime.remove_closed_account(SUBJECT, due);
    fake.disk_holders.lock().unwrap().clear();
    fake.capacity_available.store(true, Ordering::SeqCst);
    *fake.workspace_free.lock().unwrap() = Some(0);
    let mut host = runtime.host.lock().unwrap();
    host.enforce_storage();
    let result = host
        .reserve_operator_storage("test", 1, 60, || due + 1)
        .unwrap();
    assert!(matches!(
        result,
        crate::state::jobs::storage::StorageCheck::Short(_)
    ));
    assert_eq!(deletions(&fake), [closed.clone(), open]);
    assert!(
        host.snapshot.per_job.disks[&closed]
            .storage
            .as_ref()
            .unwrap()
            .evicting
    );
    assert_eq!(host.snapshot.closed[SUBJECT].attempts, 1);
}

fn failed_intent_in_sqlite(
    runtime: &Runtime,
    fake: &Fake,
    path: &std::path::Path,
    now: u64,
) -> String {
    let disk = {
        let (journal, _) = SqliteJournal::open(path).unwrap();
        let mut host = runtime.host.lock().unwrap();
        host.replace_journal(Box::new(journal));
        let disk = park(&mut host, claims(JOB), now, false);
        report(&mut host, now);
        disk
    };
    fake.disk_holders
        .lock()
        .unwrap()
        .insert(disk.clone(), "held".into());
    runtime.remove_closed_account(SUBJECT, now + RUNNER_RETENTION_MS);
    disk
}

#[test]
fn sqlite_restart_resumes_recorded_closure() {
    let (runtime, fake, storage) = fixture();
    let path = storage.root.path().join("sqlite");
    let now = unix_ms();
    let disk = failed_intent_in_sqlite(&runtime, &fake, &path, now);
    let settings = runtime.host.lock().unwrap().settings.clone();
    drop(runtime);
    let (journal, snapshot) = SqliteJournal::open(&path).unwrap();
    assert_eq!(snapshot.closed[SUBJECT].since_ms, now);
    assert_eq!(snapshot.closed[SUBJECT].attempts, 1);
    assert!(
        snapshot.per_job.disks[&disk]
            .storage
            .as_ref()
            .unwrap()
            .closure_deletion
    );
    let mut host = Host::new(BTreeMap::new(), snapshot, Box::new(journal));
    host.settings = settings;
    let runtime = Runtime::with_job_resources("host".into(), host, fake.clone(), storage);
    fake.disk_holders.lock().unwrap().clear();
    let retry = now + RUNNER_RETENTION_MS + REMOVAL_RETRY_MS;
    runtime.start_removals(retry - 1).unwrap();
    assert!(runtime.removal_workers.lock().unwrap().is_empty());
    runtime.tick(retry).unwrap();
    wait_for_worker(&runtime);
    assert_eq!(deletions(&fake), [disk.clone(), disk.clone()]);
    let host = runtime.host.lock().unwrap();
    let stored = &host.snapshot;
    assert_eq!(stored.closed[SUBJECT].removed_ms, Some(retry));
    let status = stored.per_job.disks[&disk].storage.as_ref().unwrap();
    assert!(!status.evicting && !status.closure_deletion);
}

#[test]
fn old_row_shapes_read_per_job_closure_and_deletion_intent() {
    #[derive(Debug, Default, PartialEq, serde::Deserialize)]
    #[serde(default)]
    struct OldClosedTenant {
        sub: String,
        since_ms: u64,
        attempts: u32,
        retry_at_ms: u64,
        removed_ms: Option<u64>,
        quarantine: Option<String>,
        overdue_logged: bool,
    }
    #[derive(serde::Deserialize)]
    struct OldWorkspaceDisk {
        sub: String,
        deleted: bool,
        storage: Option<OldDiskStorage>,
    }
    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct OldDiskStorage {
        cap_bytes: u64,
        last_used_ms: u64,
        growth_reservation_bytes: u64,
        #[serde(default)]
        evicting: bool,
    }

    let (runtime, fake, storage) = fixture();
    let path = storage.root.path().join("sqlite");
    let now = unix_ms();
    let disk = failed_intent_in_sqlite(&runtime, &fake, &path, now);
    let db = rusqlite::Connection::open(path.join("store.db")).unwrap();
    let closure: String = db
        .query_row(
            "SELECT value FROM host_entries WHERE kind = 'closed' AND key = ?1",
            [SUBJECT],
            |r| r.get(0),
        )
        .unwrap();
    let closure: OldClosedTenant = serde_json::from_str(&closure).unwrap();
    assert_eq!(
        closure,
        OldClosedTenant {
            sub: SUBJECT.into(),
            since_ms: now,
            attempts: 1,
            retry_at_ms: now + RUNNER_RETENTION_MS + REMOVAL_RETRY_MS,
            ..Default::default()
        }
    );
    let disk: String = db
        .query_row(
            "SELECT value FROM job_vm_entries WHERE kind = 'disk' AND key = ?1",
            [&disk],
            |r| r.get(0),
        )
        .unwrap();
    let row: Value = serde_json::from_str(&disk).unwrap();
    assert_eq!(row["storage"]["closure_deletion"], true);
    let disk: OldWorkspaceDisk = serde_json::from_str(&disk).unwrap();
    assert_eq!(disk.sub, SUBJECT);
    assert!(disk.deleted);
    assert_eq!(
        disk.storage.unwrap(),
        OldDiskStorage {
            cap_bytes: 1024,
            last_used_ms: now,
            growth_reservation_bytes: 0,
            evicting: true,
        }
    );
}
