use super::*;
use crate::state::jobs::WorkspaceDisk;
use crate::state::settlement::Winner;
use motor_lease::UsageOutcome;
use motor_vm_helper::job::ExitReport;

fn terminal(job: &str) -> Value {
    json!({
        "type": "terminal", "job_id": job, "outcome": {"type": "exit", "code": 0},
        "wall_ms": 500, "queue_wait_ms": 0, "bundle_bytes": 0, "ran": "remote",
        "tree_hash": null, "workspace_changes": ["private-result.txt"]
    })
}

fn start(host: &mut Host, claims: Claims, now: u64) -> (u64, String) {
    let job = claims.jti.clone();
    sample_at(host, now);
    let id = host.claim(claims, now).unwrap().0;
    host.begin_job_boot_at(&job, now).unwrap().unwrap();
    host.job_runner_hello(&job).unwrap();
    host.delivered(id).unwrap();
    host.job_started(&job, now).unwrap();
    (id, host.snapshot.per_job.executions[&job].disk_id.clone())
}

fn add_disk_identity(disk: &mut WorkspaceDisk) {
    disk.repository_key = Some("private-repository".into());
    disk.forked_from = Some("private-donor-disk".into());
    disk.have = vec![motor_protocol::MirrorRef {
        repository: disk.repository_key.clone(),
        dependency: None,
        reference: "refs/heads/private-branch".into(),
        commit: "a".repeat(40),
    }];
}

fn assert_purged(snapshot: &Snapshot, job: &str, disk: &str) {
    let b = &snapshot.billing[job];
    assert_eq!(b.terminal, None, "accounting still contains the job result");
    assert_eq!(b.synthesized_output, None);
    assert_eq!(snapshot.leases[job].claims.workspace_key_hash, None);
    assert_eq!(
        snapshot.per_job.executions[job].claims.workspace_key_hash,
        None
    );
    let disk = &snapshot.per_job.disks[disk];
    assert!(disk.deleted);
    assert_eq!(disk.repository_key, None);
    assert!(disk.workspace_key_hash.is_empty());
    assert!(disk.have.is_empty());
    assert_eq!(disk.forked_from, None);
}

#[test]
fn removal_purges_accounting_only_after_replay_deletion_succeeds() {
    let (runtime, fake, storage) = fixture();
    let now = unix_ms();
    let ended = now + 500;
    let listed = BTreeSet::from([SUBJECT.into()]);
    let (disk, other_disk, before) = {
        let mut host = runtime.host.lock().unwrap();
        let (id, disk) = start(&mut host, claims(JOB), now);
        report(&mut host, now);
        let mut attach = claims(JOB);
        attach.purpose = Purpose::Attach;
        let attached = host.claim(attach, now).unwrap().0;
        host.close(attached).unwrap();

        host.receive_terminal(JOB, terminal(JOB), ended).unwrap();
        host.job_stopped_at(JOB, false, ended).unwrap();
        host.close(id).unwrap();
        let mut store = crate::replay::Store::open(storage.root.path(), JOB).unwrap();
        let body = serde_json::to_vec(&terminal(JOB)).unwrap();
        store
            .append(&[(body.len() as u32).to_be_bytes().as_slice(), &body].concat())
            .unwrap();
        assert!(store.ended());

        let mut other = claims(JOB2);
        other.sub = OTHER.into();
        let (id, other_disk) = start(&mut host, other, ended);
        host.receive_terminal(JOB2, terminal(JOB2), ended + 500)
            .unwrap();
        host.job_stopped_at(JOB2, false, ended + 500).unwrap();
        host.close(id).unwrap();

        let mut next = host.snapshot.clone();
        for id in [&disk, &other_disk] {
            add_disk_identity(next.per_job.disks.get_mut(id).unwrap());
        }
        let b = next.billing.get_mut(JOB).unwrap();
        b.terminal.as_mut().unwrap()["future"] = json!({"deep": [{"value": "private"}]});
        b.synthesized_output = Some(json!([{"future": {"bytes": "private"}}]));
        host.save(next).unwrap();
        host.billing_tick(ended + 500 + crate::billing::DELIVERY_GRACE_MS)
            .unwrap();
        assert!(host
            .snapshot
            .outbox
            .iter()
            .any(|r| r.job.as_deref() == Some(JOB)));
        (disk, other_disk, host.snapshot.clone())
    };

    let unexpected = storage
        .root
        .path()
        .join("replay")
        .join(JOB)
        .join("unexpected");
    std::fs::write(&unexpected, b"private fixture data").unwrap();
    let due = ended + 500;
    runtime.remove_closed_account(SUBJECT, due);
    {
        let host = runtime.host.lock().unwrap();
        assert_eq!(deletions(&fake), std::slice::from_ref(&disk));
        assert!(!host.is_removed(SUBJECT));
        assert!(host.closed_gone(&listed).is_empty());
        assert_eq!(host.snapshot.billing[JOB], before.billing[JOB]);
        assert_eq!(
            host.snapshot.per_job.disks[&disk].repository_key.as_deref(),
            Some("private-repository")
        );
    }

    std::fs::remove_file(unexpected).unwrap();
    let retried = due + REMOVAL_RETRY_MS;
    runtime.remove_closed_account(SUBJECT, retried);
    let mut host = runtime.host.lock().unwrap();
    assert_eq!(host.snapshot.closed[SUBJECT].removed_ms, Some(retried));
    assert!(!crate::replay::present(storage.root.path(), JOB).unwrap());
    assert_purged(&host.snapshot, JOB, &disk);
    let mut expected = before.billing[JOB].clone();
    expected.terminal = None;
    expected.synthesized_output = None;
    assert_eq!(host.snapshot.billing[JOB], expected);
    assert_eq!(host.snapshot.outbox, before.outbox);
    assert_eq!(host.snapshot.billing[JOB2], before.billing[JOB2]);
    assert_eq!(host.snapshot.leases[JOB2], before.leases[JOB2]);
    assert_eq!(
        host.snapshot.per_job.executions[JOB2],
        before.per_job.executions[JOB2]
    );
    assert_eq!(
        host.snapshot.per_job.disks[&other_disk],
        before.per_job.disks[&other_disk]
    );
    assert_eq!(host.closed_gone(&listed), [SUBJECT]);

    let purged = host.snapshot.clone();
    // A legacy snapshot can contain just the old accounting terminal, even
    // with an otherwise clean removal record and no replay left to find.
    host.snapshot.billing.get_mut(JOB).unwrap().terminal = before.billing[JOB].terminal.clone();
    assert!(host.closed_gone(&listed).is_empty());

    let mut next = purged.clone();
    let b = next.billing.get_mut(JOB).unwrap();
    b.terminal = before.billing[JOB].terminal.clone();
    b.synthesized_output = before.billing[JOB].synthesized_output.clone();
    let hash = &before.leases[JOB].claims.workspace_key_hash;
    next.leases.get_mut(JOB).unwrap().claims.workspace_key_hash = hash.clone();
    next.per_job
        .executions
        .get_mut(JOB)
        .unwrap()
        .claims
        .workspace_key_hash = hash.clone();
    let tombstone = next.per_job.disks.get_mut(&disk).unwrap();
    tombstone.workspace_key_hash = hash.clone().unwrap();
    add_disk_identity(tombstone);
    host.save(next).unwrap();
    assert_eq!(host.snapshot, purged, "a late save restored erased values");

    let mut attach = claims(JOB);
    attach.purpose = Purpose::Attach;
    assert!(matches!(
        host.claim(attach.clone(), retried),
        Err(crate::state::Error::Refused(Refusal::Auth))
    ));
    attach.workspace_key_hash = None;
    assert!(matches!(
        host.claim(attach, retried),
        Err(crate::state::Error::Refused(Refusal::Auth))
    ));
}

#[test]
fn removal_freezes_legacy_terminal_for_a_delayed_receipt_and_keeps_zero_usage() {
    let (runtime, _, _) = fixture();
    let now = unix_ms();
    let ended = now + 500;
    let (disk, zero, hosted) = {
        let mut host = runtime.host.lock().unwrap();
        let (id, disk) = start(&mut host, claims(JOB), now);
        host.receive_terminal(JOB, terminal(JOB), ended).unwrap();
        host.job_vmm_gone(JOB, ended).unwrap();
        host.job_stopped_at(JOB, false, ended).unwrap();
        host.close(id).unwrap();
        park(&mut host, claims(JOB3), ended, false);

        let mut next = host.snapshot.clone();
        // Simulate older rows that kept the terminal but had not yet frozen
        // usage inputs. The no-start job also has a distinct zero-usage record.
        for job in [JOB, JOB3] {
            let e = next
                .per_job
                .executions
                .get_mut(job)
                .unwrap()
                .evidence
                .as_mut()
                .unwrap();
            e.usage_inputs = None;
            e.winner = None;
            next.billing.get_mut(job).unwrap().usage = None;
        }
        host.save(next).unwrap();
        report(&mut host, ended);
        (
            disk,
            host.snapshot.zero_usage[JOB3].clone(),
            host.snapshot.billing[JOB].hosted_terminal.clone(),
        )
    };
    runtime.remove_closed_account(SUBJECT, ended);

    let mut host = runtime.host.lock().unwrap();
    assert_purged(&host.snapshot, JOB, &disk);
    assert_eq!(host.snapshot.billing[JOB3].terminal, None);
    assert_eq!(host.snapshot.zero_usage[JOB3], zero);
    assert_eq!(host.snapshot.billing[JOB].usage, None);
    assert_eq!(host.snapshot.billing[JOB].hosted_terminal, hosted);
    let evidence = host.snapshot.per_job.executions[JOB]
        .evidence
        .as_ref()
        .unwrap();
    assert_eq!(evidence.winner, Some(Winner::Guest));
    let inputs = evidence.usage_inputs.clone().unwrap();
    assert_eq!(inputs.outcome, UsageOutcome::Exit);
    assert!(host
        .job_exit_received(
            &ExitReport {
                job_id: JOB.into(),
                oom_kill: 0,
                egress_bytes: Some(1234),
            },
            ended + 10
        )
        .unwrap());
    let b = &host.snapshot.billing[JOB];
    assert_eq!(b.terminal, None);
    assert_eq!(b.hosted_terminal, hosted);
    let usage = b.usage.as_ref().unwrap();
    assert_eq!(usage.outcome, UsageOutcome::Exit);
    assert_eq!((usage.started_at_ms, usage.ended_at_ms), (now, ended));
    assert_eq!(usage.egress_bytes, Some(1234));
    assert_eq!(
        host.snapshot.per_job.executions[JOB]
            .evidence
            .as_ref()
            .unwrap()
            .usage_inputs,
        Some(inputs)
    );

    host.billing_tick(ended + 10 + crate::billing::DELIVERY_GRACE_MS)
        .unwrap();
    for (job, outcome) in [(JOB, UsageOutcome::Exit), (JOB3, UsageOutcome::Cancelled)] {
        let request = host
            .snapshot
            .outbox
            .iter()
            .find(|r| r.job.as_deref() == Some(job))
            .unwrap();
        let usage: motor_lease::Usage = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(usage.outcome, outcome);
        assert_eq!(
            usage.ended_at_ms - usage.started_at_ms,
            if job == JOB { 500 } else { 0 }
        );
    }
}

#[test]
fn sqlite_startup_repairs_a_removed_account_without_another_broker_announcement() {
    let (runtime, fake, storage) = fixture();
    let now = unix_ms();
    let ended = now + 500;
    let listed = BTreeSet::from([SUBJECT.into()]);
    let path = storage.root.path().join("sqlite");
    let (journal, _) = SqliteJournal::open(&path).unwrap();
    let disk = {
        let mut host = runtime.host.lock().unwrap();
        host.replace_journal(Box::new(journal));
        let (id, disk) = start(&mut host, claims(JOB), now);
        host.receive_terminal(JOB, terminal(JOB), ended).unwrap();
        host.job_stopped_at(JOB, false, ended).unwrap();
        host.close(id).unwrap();
        host.billing_tick(ended + crate::billing::DELIVERY_GRACE_MS)
            .unwrap();
        report(&mut host, ended);
        let deletion = host
            .begin_closed_workspace_deletion(SUBJECT, &disk)
            .unwrap()
            .unwrap();
        deletion.delete(&*fake).unwrap();
        host.finish_workspace_deletion(&deletion).unwrap();
        disk
    };
    runtime.erase_closed_job_replay(JOB).unwrap();
    let (settings, old) = {
        let host = runtime.host.lock().unwrap();
        let mut old = host.snapshot.clone();
        old.closed.get_mut(SUBJECT).unwrap().removed_ms = Some(ended);
        add_disk_identity(old.per_job.disks.get_mut(&disk).unwrap());
        old.billing.get_mut(JOB).unwrap().synthesized_output =
            Some(json!({"nested": ["old output"]}));
        (host.settings.clone(), old)
    };
    drop(runtime);
    // Write the older host's removed marker and still-retained accounting
    // directly to SQLite, without passing through today's host save path.
    {
        let (mut journal, _) = SqliteJournal::open(&path).unwrap();
        crate::journal::Journal::store(&mut journal, &old).unwrap();
    }
    let (journal, snapshot) = SqliteJournal::open(&path).unwrap();
    assert_eq!(
        snapshot.billing[JOB].terminal.as_ref().unwrap()["workspace_changes"][0],
        "private-result.txt"
    );
    assert!(snapshot
        .outbox
        .iter()
        .any(|r| r.job.as_deref() == Some(JOB)));
    let mut host = Host::new(settings, snapshot, Box::new(journal));
    assert!(host.is_removed(SUBJECT));
    assert!(host.closed_gone(&listed).is_empty());
    host.start_billing(ended + 100_000).unwrap();
    assert_purged(&host.snapshot, JOB, &disk);
    assert_eq!(host.closed_gone(&listed), [SUBJECT]);
    drop(host);

    let (_, stored) = SqliteJournal::open(&path).unwrap();
    assert_purged(&stored, JOB, &disk);
    assert_eq!(stored.closed[SUBJECT], old.closed[SUBJECT]);
    assert_eq!(stored.outbox, old.outbox);
    let mut billing = old.billing[JOB].clone();
    billing.terminal = None;
    billing.synthesized_output = None;
    assert_eq!(stored.billing[JOB], billing);
    assert_eq!(
        stored.per_job.executions[JOB].evidence,
        old.per_job.executions[JOB].evidence
    );
}
