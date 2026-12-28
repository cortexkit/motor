use super::*;
use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

fn copy_store(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name = name.to_str().unwrap();
        if name == "state.json" || name.starts_with("journal-") {
            fs::copy(entry.path(), to.join(name)).unwrap();
        }
    }
}
fn log(root: &Path) -> PathBuf {
    fs::read_dir(root)
        .unwrap()
        .map(Result::unwrap)
        .find(|e| e.file_name().to_str().unwrap().starts_with("journal-"))
        .unwrap()
        .path()
}
fn stop_worker(storage: &Storage) {
    storage.persistence.stop();
    storage
        .worker
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .unwrap();
}
fn terminal(id: Uuid) -> TerminalRecord {
    TerminalRecord::new(
        id,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerFull,
        },
        0,
        0,
        0,
    )
    .with_ran(Ran::None)
}

#[test]
fn a_request_wait_cannot_reach_the_saved_booking() {
    let mut lease = checkout_copies::tests::lease_body(Uuid::now_v7());
    lease.wait_s = Some(80);
    let wire = serde_json::to_value(&lease).unwrap();
    assert_eq!(wire["wait_s"], 80);
    let mut hosted = crate::HostedJobState::new(&crate::Config::default());
    hosted.lease_request = Some(lease);
    let saved = serde_json::to_value(hosted).unwrap();
    assert_eq!(saved["lease_request"]["job_id"], wire["job_id"]);
    assert!(saved["lease_request"].get("wait_s").is_none());
}

#[test]
fn retired_spill_marker_is_compatible_across_store_rewrites() {
    #[derive(Deserialize)]
    struct OldHostedState {
        hosted_code: Option<String>,
        #[serde(default)]
        spill_wait_ms: Option<u64>,
        lease_request: Option<motor_lease::LeaseRequest>,
    }

    let scratch = ScratchDir::new("retired-spill-marker");
    let path = scratch.join("state.json");
    let id = Uuid::now_v7();
    let mut hosted = crate::HostedJobState::new(&crate::Config::default());
    hosted.hosted_code = Some("hosted_provisioning".into());
    let mut lease = checkout_copies::tests::lease_body(id);
    lease.queue_key = None;
    hosted.lease_request = Some(lease.clone());
    let mut old_job = serde_json::to_value(Job {
        hosted: Some(hosted),
        local_terminal: Some(terminal(id)),
        ..Job::default()
    })
    .unwrap();
    old_job["hosted"]["spill_wait_ms"] = json!(45_000);
    let old: OldHostedState = serde_json::from_value(old_job["hosted"].clone()).unwrap();
    assert_eq!(old.spill_wait_ms, Some(45_000));
    assert_eq!(old.lease_request.as_ref(), Some(&lease));
    fs::write(
        &path,
        serde_json::to_vec(&json!({"jobs": {id.to_string(): old_job}, "snapshots": {}})).unwrap(),
    )
    .unwrap();

    let storage = Storage::open(scratch.path()).unwrap();
    let recovered = storage.job(id).unwrap().hosted.unwrap();
    assert_eq!(recovered.workspace_slot, None);
    assert_eq!(
        recovered.hosted_code.as_deref(),
        Some("hosted_provisioning")
    );
    storage
        .hosted_update(id, |state| {
            state.hosted_code = Some("hosted_capacity".into());
            state.workspace_slot = Some(3);
        })
        .unwrap();

    let from_journal = durable_value(scratch.path()).unwrap();
    drop(storage);
    let from_checkpoint: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    for saved in [from_journal, from_checkpoint] {
        let hosted = &saved["jobs"][id.to_string()]["hosted"];
        assert!(hosted.get("spill_wait_ms").is_none());
        assert_eq!(hosted["workspace_slot"], 3);
        let old: OldHostedState = serde_json::from_value(hosted.clone()).unwrap();
        assert_eq!(old.spill_wait_ms, None);
        assert_eq!(old.hosted_code.as_deref(), Some("hosted_capacity"));
        assert_eq!(old.lease_request.as_ref(), Some(&lease));
    }
}

#[test]
fn hosted_terminal_last_seq_preserves_runner_or_uses_persisted_replay_end() {
    for (end, runner_seq, outcome, ran, expected) in [
        (
            Some(19),
            Some(27),
            Outcome::Exit { code: 0 },
            Ran::Remote,
            Some(27),
        ),
        (
            Some(19),
            None,
            Outcome::Exit { code: 0 },
            Ran::Remote,
            Some(18),
        ),
        (
            Some(1),
            None,
            Outcome::Exit { code: 0 },
            Ran::Remote,
            Some(0),
        ),
        (Some(0), None, Outcome::Exit { code: 0 }, Ran::Remote, None),
        (None, None, Outcome::Exit { code: 0 }, Ran::Remote, None),
        (
            Some(19),
            None,
            Outcome::OutcomeUnknown,
            Ran::Remote,
            Some(18),
        ),
        (Some(19), None, Outcome::HistoryExpired, Ran::Remote, None),
        (
            Some(19),
            None,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerFull,
            },
            Ran::None,
            None,
        ),
        (Some(19), None, Outcome::Exit { code: 0 }, Ran::None, None),
    ] {
        let root = ScratchDir::new("hosted-terminal-last-seq");
        let storage = Storage::open(&root).unwrap();
        let id = Uuid::now_v7();
        lifecycle(&storage, id);
        storage
            .hosted_update(id, |state| {
                state.terminal = None;
                state.finish_done = false;
                state.replay_end_seq = end;
            })
            .unwrap();
        let mut terminal = TerminalRecord::new(id, outcome, 1, 0, 0).with_ran(ran);
        if let Some(seq) = runner_seq {
            terminal = terminal.with_last_seq(seq);
        }
        storage.hosted_terminal(id, terminal).unwrap();
        assert_eq!(
            storage
                .job(id)
                .unwrap()
                .hosted
                .unwrap()
                .terminal
                .unwrap()
                .last_seq(),
            expected
        );
        storage.shutdown().unwrap();
        drop(storage);
        let storage = Storage::open(&root).unwrap();
        assert_eq!(
            storage
                .job(id)
                .unwrap()
                .hosted
                .unwrap()
                .terminal
                .unwrap()
                .last_seq(),
            expected
        );
        storage.shutdown().unwrap();
    }
}

#[test]
fn hosted_terminal_last_seq_uses_cursor_committed_with_terminal() {
    let root = ScratchDir::new("hosted-terminal-cursor");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    lifecycle(&storage, id);
    storage
        .hosted_update(id, |state| {
            state.terminal = None;
            state.finish_done = false;
        })
        .unwrap();
    storage
        .hosted_terminal_with_sequence(
            id,
            TerminalRecord::new(id, Outcome::Exit { code: 0 }, 1, 0, 0).with_ran(Ran::Remote),
            Some(6),
        )
        .unwrap();
    let hosted = storage.job(id).unwrap().hosted.unwrap();
    assert_eq!(hosted.replay_end_seq, Some(6));
    assert_eq!(hosted.terminal.unwrap().last_seq(), Some(5));
    storage.shutdown().unwrap();
}

#[test]
fn journal_replays_atomic_upserts_and_deletions_without_shutdown() {
    let root = ScratchDir::new("motor-journal-maps");
    let crash = ScratchDir::new("motor-journal-maps-crash");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    let deleted = Uuid::now_v7();
    storage
        .update(|s| {
            s.jobs.insert(
                id,
                Arc::new(Job {
                    direct_secret_hash: Some([7; 32]),
                    ..Job::default()
                }),
            );
            s.jobs.insert(deleted, Arc::new(Job::default()));
            s.snapshots.insert(
                "kept".into(),
                BTreeMap::from([("repo".into(), "commit".into())]),
            );
            s.snapshots.insert("removed".into(), BTreeMap::new());
        })
        .unwrap();
    storage
        .update(|s| {
            Arc::make_mut(s.jobs.get_mut(&id).unwrap()).pending_cancel = true;
            s.jobs.remove(&deleted);
            s.snapshots.remove("removed");
            s.snapshot_used_at_ms.remove("removed");
        })
        .unwrap();
    copy_store(&root, &crash);
    assert!(
        !fs::read_to_string(crash.join("state.json"))
            .unwrap()
            .contains(&id.to_string()),
        "exercise journal recovery, not a shutdown checkpoint"
    );
    let recovered = Storage::open(&crash).unwrap();
    assert!(recovered.job(id).unwrap().pending_cancel);
    assert_eq!(recovered.job(id).unwrap().direct_secret_hash, Some([7; 32]));
    assert!(recovered.job(deleted).is_none());
    assert_eq!(recovered.previous("kept")["repo"], "commit");
    assert!(recovered.previous("removed").is_empty());
}

/// The files a version that still checked default branches left behind.
#[test]
fn store_with_verified_default_branches_still_loads() {
    const CHECKPOINT: &str = r#"{"jobs":{},"snapshots":{},"snapshot_used_at_ms":{},"verified_tips":{"/work/repo/.git":{"remote_url":"https://example.invalid/repo.git","branch":"refs/heads/main","commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","verified_at_ms":1798243200000}},"_journal":{"version":1,"epoch":"019b5a1c-0000-7000-8000-000000000001","seq":0,"checkpoint_at_ms":1798243200000}}"#;
    const CHECKSUM: &str = "eae9642c3f5979fdced225d03524ba0b16c60f4a86bc6da1ab3f1857c0109648";
    const FRAME: &str = r#"{"epoch":"019b5a1c-0000-7000-8000-000000000001","seq":1,"delta":{"jobs":{"019b5a1c-0000-7000-8000-000000000002":{"resume":{"capture":{"main":{"tip":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}},"queue_wait_limit_s":60,"pending_cancel":true,"local_terminal":null,"retain_until_ms":1798329600000,"workspace_key":"/work/repo"}},"verified_tips":{"/work/other/.git":{"remote_url":"https://example.invalid/repo.git","branch":"refs/heads/main","commit":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","verified_at_ms":1798243200000},"/work/repo/.git":null}}}"#;
    let root = ScratchDir::new("motor-journal-verified-tips");
    fs::write(root.join("state.json"), CHECKPOINT).unwrap();
    let segment = "journal-019b5a1c-0000-7000-8000-000000000001-00000000000000000001.jsonl";
    fs::write(root.join(segment), format!("{CHECKSUM}\t{FRAME}\n")).unwrap();
    assert_eq!(verify_store(&root).unwrap(), None);

    let storage = Storage::open(&root).unwrap();
    let id = Uuid::parse_str("019b5a1c-0000-7000-8000-000000000002").unwrap();
    let job = storage.job(id).unwrap();
    assert!(job.pending_cancel);
    assert_eq!(
        job.resume.unwrap()["capture"]["main"]["tip"],
        "a".repeat(40)
    );
    storage.shutdown().unwrap();
    drop(storage);

    let saved: Value = serde_json::from_slice(&fs::read(root.join("state.json")).unwrap()).unwrap();
    assert_eq!(saved["jobs"][id.to_string()]["pending_cancel"], true);
    assert!(saved.get("verified_tips").is_none(), "{saved}");
}

#[test]
fn journal_replays_legacy_hosted_refusal_without_reclassifying_it() {
    let root = ScratchDir::new("motor-journal-legacy-refusal");
    let crash = ScratchDir::new("motor-journal-legacy-refusal-crash");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    let mut refusal = TerminalRecord::new(
        id,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::WorkspaceSetupFailed,
        },
        0,
        0,
        0,
    )
    .with_ran(Ran::None)
    .with_refusal_detail("lease_mismatch: cargo prefetch failed: registry unavailable");
    refusal.retry_after_ms = None;
    // Older writers labelled every hosted runner refusal as a lease mismatch.
    // Recovery must retain the recorded result, not reinterpret its detail.
    storage
        .update(|state| {
            let mut hosted = crate::HostedJobState::new(&crate::Config::default());
            hosted.hosted_code = Some("lease_mismatch".into());
            hosted.hosted_no_fallback = true;
            hosted.terminal = Some(refusal.clone());
            state.jobs.insert(
                id,
                Arc::new(Job {
                    hosted: Some(hosted),
                    local_terminal: Some(refusal.clone()),
                    ..Job::default()
                }),
            );
        })
        .unwrap();
    copy_store(&root, &crash);
    assert!(fs::read(log(&crash))
        .unwrap()
        .windows(b"lease_mismatch: ".len())
        .any(|bytes| bytes == b"lease_mismatch: "));
    assert!(
        !fs::read_to_string(crash.join("state.json"))
            .unwrap()
            .contains(&id.to_string()),
        "exercise journal recovery, not a shutdown checkpoint"
    );
    let recovered = Storage::open(&crash).unwrap();
    let job = recovered.job(id).unwrap();
    assert_eq!(job.local_terminal, Some(refusal.clone()));
    let hosted = job.hosted.unwrap();
    assert_eq!(hosted.terminal, Some(refusal));
    assert_eq!(hosted.hosted_code.as_deref(), Some("lease_mismatch"));
    assert!(hosted.hosted_no_fallback);
}

#[test]
fn torn_final_frames_are_truncated_before_later_appends() {
    let root = ScratchDir::new("motor-journal-torn");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    storage.cancel(id, true).unwrap();
    let bytes = fs::read(log(&root)).unwrap();
    let start = bytes.iter().position(|b| *b == b'\n').unwrap() + 1;
    let frame_len = bytes.len() - start;
    for cut in [1, 32, 65, frame_len / 2, frame_len - 1, frame_len] {
        let crash = ScratchDir::new("motor-journal-tail-crash");
        copy_store(&root, &crash);
        let mut torn = bytes[..start + cut].to_vec();
        if cut == frame_len {
            torn[start] ^= 1;
        }
        fs::write(log(&crash), torn).unwrap();
        let recovered = Storage::open(&crash).unwrap();
        assert!(!recovered.job(id).unwrap().pending_cancel, "cut={cut}");
        recovered
            .retain_job(id, Some("after-repair".into()))
            .unwrap();
        let second_crash = ScratchDir::new("motor-journal-tail-reappend");
        copy_store(&crash, &second_crash);
        let recovered = Storage::open(&second_crash).unwrap();
        assert_eq!(
            recovered.job(id).unwrap().workspace_key.as_deref(),
            Some("after-repair")
        );
    }
}

#[test]
fn corrupt_interior_frames_and_sequence_gaps_are_errors() {
    let root = ScratchDir::new("motor-journal-interior");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    storage.cancel(id, true).unwrap();
    for gap in [false, true] {
        let crash = ScratchDir::new("motor-journal-interior-crash");
        copy_store(&root, &crash);
        let mut bytes = fs::read(log(&crash)).unwrap();
        if gap {
            let start = bytes.iter().position(|b| *b == b'\n').unwrap() + 1;
            bytes.drain(..start);
        } else {
            bytes[0] ^= 1;
        }
        fs::write(log(&crash), bytes).unwrap();
        assert!(Storage::open(&crash).is_err());
    }
}

#[test]
fn checkpoint_rotation_publication_and_cleanup_keep_the_suffix() {
    let root = ScratchDir::new("motor-checkpoint-windows");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    storage.cancel(id, true).unwrap();
    let (snapshot, position) = {
        let state = storage.state.lock().unwrap();
        let mut backend = storage.persistence.backend.lock().unwrap();
        let journal::Backend::Journal(j) = &mut *backend else {
            panic!()
        };
        (state.clone(), j.begin_checkpoint(&root).unwrap().unwrap())
    };
    let rotated = ScratchDir::new("motor-checkpoint-rotated");
    copy_store(&root, &rotated);
    assert!(
        Storage::open(&rotated)
            .unwrap()
            .job(id)
            .unwrap()
            .pending_cancel
    );
    storage.cancel(id, false).unwrap();
    journal::snapshot(
        &root,
        &snapshot,
        Some(&position),
        &storage.persistence.metrics,
    )
    .unwrap();
    let published = ScratchDir::new("motor-checkpoint-published");
    copy_store(&root, &published);
    assert!(
        !Storage::open(&published)
            .unwrap()
            .job(id)
            .unwrap()
            .pending_cancel
    );
    if let journal::Backend::Journal(j) = &mut *storage.persistence.backend.lock().unwrap() {
        j.finish_checkpoint(&root, &position).unwrap();
    }
    let cleaned = ScratchDir::new("motor-checkpoint-cleaned");
    copy_store(&root, &cleaned);
    assert!(
        !Storage::open(&cleaned)
            .unwrap()
            .job(id)
            .unwrap()
            .pending_cancel
    );
}

#[test]
fn migration_failure_is_nonfatal_and_old_writer_state_is_authoritative() {
    let root = ScratchDir::new("motor-journal-migration");
    let id = Uuid::now_v7();
    fs::write(root.join("state.json"), serde_json::to_vec(&json!({"jobs": {id.to_string(): {"queue_wait_limit_s": 60, "pending_cancel": false, "local_terminal": null}}, "snapshots": {}})).unwrap()).unwrap();
    fs::create_dir(root.join("state.tmp")).unwrap();
    let storage = Storage::open(&root).unwrap();
    assert!(matches!(
        *storage.persistence.backend.lock().unwrap(),
        journal::Backend::Legacy
    ));
    fs::remove_dir(root.join("state.tmp")).unwrap();
    storage.cancel(id, true).unwrap();
    drop(storage);
    let storage = Storage::open(&root).unwrap();
    assert!(matches!(
        *storage.persistence.backend.lock().unwrap(),
        journal::Backend::Journal(_)
    ));
    storage.cancel(id, false).unwrap();
    let crash = ScratchDir::new("motor-journal-old-writer");
    copy_store(&root, &crash);
    let mut old: Value =
        serde_json::from_slice(&fs::read(crash.join("state.json")).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("_journal");
    old["jobs"][id.to_string()]["pending_cancel"] = json!(true);
    fs::write(crash.join("state.json"), serde_json::to_vec(&old).unwrap()).unwrap();
    assert!(
        Storage::open(&crash)
            .unwrap()
            .job(id)
            .unwrap()
            .pending_cancel,
        "do not resurrect the stale journal's false cancellation state"
    );
}

#[test]
fn only_changes_write_the_store_while_it_has_no_journal() {
    let root = ScratchDir::new("motor-legacy-one-writer");
    // A folder in the place of the temporary file makes the move to a journal fail.
    fs::create_dir(root.join("state.tmp")).unwrap();
    let storage = Storage::open(&root).unwrap();
    assert!(matches!(
        *storage.persistence.backend.lock().unwrap(),
        journal::Backend::Legacy
    ));
    fs::remove_dir(root.join("state.tmp")).unwrap();
    let id = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    let state = root.join("state.json");
    fs::remove_file(&state).unwrap();
    // Returns when the background worker has finished one round.
    storage.persistence.wait_for_compaction().unwrap();
    assert!(!state.exists(), "the background worker wrote the store");
    storage.cancel(id, true).unwrap();
    let saved: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    assert_eq!(saved["jobs"][id.to_string()]["pending_cancel"], true);
    // A stop still writes it once more, when no change can come any more.
    fs::remove_file(&state).unwrap();
    storage.shutdown().unwrap();
    assert!(state.exists());
}

#[test]
fn checkpoint_age_triggers_at_five_minutes_even_below_byte_threshold() {
    let root = ScratchDir::new("motor-journal-age");
    let storage = Storage::open(&root).unwrap();
    storage
        .create(Uuid::now_v7(), 60, None, None, false)
        .unwrap();
    {
        let mut backend = storage.persistence.backend.lock().unwrap();
        let journal::Backend::Journal(j) = &mut *backend else {
            panic!()
        };
        j.last_checkpoint = Instant::now() - journal::MAX_AGE + Duration::from_secs(1);
        assert!(!backend.due());
        let journal::Backend::Journal(j) = &mut *backend else {
            panic!()
        };
        j.last_checkpoint = Instant::now() - journal::MAX_AGE;
        assert!(backend.bytes() < journal::SOFT_BYTES);
        assert!(backend.due());
    }
    storage.persistence.request_if_due();
    assert!(storage.persistence.wait_until_checkpointed());
    assert!(!storage.persistence.backend.lock().unwrap().pending());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(root.join("state.json")).unwrap()).unwrap()
            ["jobs"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn hard_budget_rejects_effects_when_background_compaction_fails() {
    let root = ScratchDir::new("motor-journal-budget");
    let storage = Storage::open(&root).unwrap();
    let retained = Uuid::now_v7();
    storage.create(retained, 60, None, None, false).unwrap();
    // Fix the first two access times so they round to the same saved deadline
    // and the second needs no journal write. One millisecond past that bucket
    // requires a new deadline, which the full journal must reject while
    // checkpointing is blocked.
    let start = now_ms().div_ceil(RETENTION_RENEWAL_MS) * RETENTION_RENEWAL_MS;
    storage.retain_job_at(retained, None, start + 1).unwrap();
    let until = storage.job(retained).unwrap().retain_until_ms;
    fs::create_dir(root.join("state.tmp")).unwrap();
    storage
        .accepted(
            "large".into(),
            BTreeMap::from([("repo".into(), "a".repeat(journal::HARD_BYTES as usize))]),
        )
        .unwrap();
    assert!(storage.persistence.backend.lock().unwrap().bytes() >= journal::HARD_BYTES);
    assert!(storage.persistence.wait_for_compaction().is_err());
    let writes = storage.write_count.load(Ordering::SeqCst);
    storage
        .retain_job_at(retained, None, start + RETENTION_RENEWAL_MS)
        .unwrap();
    storage.retain_job(Uuid::now_v7(), None).unwrap();
    assert!(storage
        .retain_job_at(retained, None, start + RETENTION_RENEWAL_MS + 1)
        .is_err());
    assert_eq!(storage.job(retained).unwrap().retain_until_ms, until);
    let id = Uuid::now_v7();
    assert!(storage.cancel(id, true).is_err());
    assert!(storage.job(id).is_none());
    assert_eq!(storage.write_count.load(Ordering::SeqCst), writes);
    fs::remove_dir(root.join("state.tmp")).unwrap();
}

#[test]
fn direct_hash_creation_is_atomic_and_append_failure_is_not_published() {
    let root = ScratchDir::new("motor-journal-create-hash");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    if let journal::Backend::Journal(j) = &mut *storage.persistence.backend.lock().unwrap() {
        j.set_append_readonly(true);
    }
    assert!(storage
        .create_authorized(id, 60, None, None, true, Some([9; 32]))
        .is_err());
    assert!(storage.job(id).is_none());
    if let journal::Backend::Journal(j) = &mut *storage.persistence.backend.lock().unwrap() {
        j.set_append_readonly(false);
    }
    storage
        .create_authorized(id, 60, None, None, true, Some([9; 32]))
        .unwrap();
    let crash = ScratchDir::new("motor-journal-create-hash-crash");
    copy_store(&root, &crash);
    assert_eq!(
        Storage::open(&crash)
            .unwrap()
            .job(id)
            .unwrap()
            .direct_secret_hash,
        Some([9; 32])
    );
}

#[test]
fn append_failure_preserves_shared_jobs_and_all_in_memory_state() {
    let root = ScratchDir::new("motor-shared-job-rollback");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    let untouched = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    storage.create(untouched, 30, None, None, false).unwrap();
    storage.hosted_route(id, Default::default()).unwrap();
    let before = storage.state.lock().unwrap().clone();
    let durable_before = durable_value(&root).unwrap();
    let writes = storage.write_count.load(Ordering::SeqCst);
    match &mut *storage.persistence.backend.lock().unwrap() {
        journal::Backend::Journal(j) => j.set_append_readonly(true),
        journal::Backend::Legacy => panic!("rollback test requires the journal backend"),
    }
    assert!(storage
        .update(|s| {
            let job = Arc::make_mut(s.jobs.get_mut(&id).unwrap());
            job.pending_cancel = true;
            job.hosted.as_mut().unwrap().mark_run_sent();
            job.legacy_shape = true;
            s.jobs.remove(&untouched);
            s.snapshots.insert("new".into(), BTreeMap::new());
            s.active_jobs.insert(id, 1);
        })
        .is_err());
    let after = storage.state.lock().unwrap();
    assert_eq!(
        serde_json::to_vec(&*after).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );
    assert_eq!(after.active_jobs, before.active_jobs);
    for id in [id, untouched] {
        assert!(Arc::ptr_eq(&after.jobs[&id], &before.jobs[&id]));
        assert_eq!(after.jobs[&id].legacy_shape, before.jobs[&id].legacy_shape);
    }
    assert_eq!(storage.write_count.load(Ordering::SeqCst), writes);
    assert_eq!(durable_value(&root).unwrap(), durable_before);
}

#[test]
fn offline_checkpoint_refuses_wrong_roots_without_initializing_a_store() {
    let root = ScratchDir::new("motor-offline-checkpoint-wrong-root");
    let missing = root.join("missing");
    let empty = root.join("empty");
    fs::create_dir(&empty).unwrap();
    for path in [&missing, &empty] {
        let args = vec!["--root".into(), path.to_str().unwrap().into()];
        assert_eq!(
            crate::cli::store_checkpoint_main(&args),
            1,
            "must refuse a root without an existing checkpoint: {}",
            path.display()
        );
    }
    assert!(!missing.exists());
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
}

#[test]
fn offline_checkpoint_preserves_the_journal_when_the_checkpoint_is_missing() {
    let root = ScratchDir::new("motor-offline-checkpoint-journal-source");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    storage.cancel(id, true).unwrap();

    let damaged = ScratchDir::new("motor-offline-checkpoint-missing-state");
    copy_store(&root, &damaged);
    assert_eq!(
        durable_value(&damaged).unwrap()["jobs"][id.to_string()]["pending_cancel"],
        true
    );
    fs::remove_file(damaged.join("state.json")).unwrap();
    let segment = log(&damaged);
    let bytes = fs::read(&segment).unwrap();

    let args = vec!["--root".into(), damaged.to_str().unwrap().into()];
    let status = crate::cli::store_checkpoint_main(&args);
    assert_eq!(
        fs::read(&segment).expect("journal segment must survive export refusal"),
        bytes
    );
    assert_eq!(status, 1);
    assert_eq!(fs::read_dir(&damaged).unwrap().count(), 1);
}

#[test]
fn a_start_without_the_checkpoint_keeps_the_journal_and_begins_a_new_store() {
    let scratch = ScratchDir::new("motor-start-missing-checkpoint");
    let source = scratch.join("source");
    let storage = Storage::open(&source).unwrap();
    let lost = Uuid::now_v7();
    storage.cancel(lost, true).unwrap();
    let damaged = scratch.join("store");
    copy_store(&source, &damaged);
    let segment = log(&damaged);
    let bytes = fs::read(&segment).unwrap();
    assert!(!bytes.is_empty());
    assert_eq!(kept_records(&damaged).unwrap(), None);
    fs::remove_file(damaged.join("state.json")).unwrap();

    let started = Storage::open(&damaged).unwrap();
    assert!(started.job(lost).is_none());
    let kept = kept_records(&damaged).unwrap().unwrap();
    assert_eq!(kept.parent(), damaged.parent());
    let kept_segment = kept.join(segment.file_name().unwrap());
    assert_eq!(fs::read(&kept_segment).unwrap(), bytes);

    // The new store works, and later starts leave the kept folder alone.
    let id = Uuid::now_v7();
    started.create(id, 60, None, None, false).unwrap();
    drop(started);
    assert!(Storage::open(&damaged).unwrap().job(id).is_some());
    assert_eq!(kept_records(&damaged).unwrap(), Some(kept));
    assert_eq!(fs::read(&kept_segment).unwrap(), bytes);

    // A first start that failed before it wrote the checkpoint leaves an empty
    // segment, which is nothing to keep.
    let fresh = scratch.join("fresh");
    fs::create_dir(&fresh).unwrap();
    fs::write(fresh.join(segment.file_name().unwrap()), b"").unwrap();
    drop(Storage::open(&fresh).unwrap());
    assert_eq!(kept_records(&fresh).unwrap(), None);
}

#[test]
fn offline_checkpoint_accepts_an_old_writers_checkpoint_over_a_stale_journal() {
    let root = ScratchDir::new("motor-offline-checkpoint-old-writer-source");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    storage.cancel(id, true).unwrap();

    let old_root = ScratchDir::new("motor-offline-checkpoint-old-writer");
    copy_store(&root, &old_root);
    let checkpoint = old_root.join("state.json");
    let mut old = durable_value(&old_root).unwrap();
    assert_eq!(old["jobs"][id.to_string()]["pending_cancel"], true);
    old["jobs"][id.to_string()]["pending_cancel"] = json!(false);
    old.as_object_mut().unwrap().remove("_journal");
    fs::write(&checkpoint, serde_json::to_vec(&old).unwrap()).unwrap();

    let args = vec!["--root".into(), old_root.to_str().unwrap().into()];
    assert_eq!(crate::cli::store_checkpoint_main(&args), 0);
    let value: Value = serde_json::from_slice(&fs::read(checkpoint).unwrap()).unwrap();
    assert_eq!(value["jobs"][id.to_string()]["pending_cancel"], false);
}

#[test]
fn offline_checkpoint_takes_the_lease_and_fails_closed_on_export_error() {
    let root = ScratchDir::new("motor-offline-checkpoint");
    let storage = Storage::open(&root).unwrap();
    let args = vec!["--root".into(), root.to_str().unwrap().into()];
    assert_eq!(
        crate::cli::store_checkpoint_main(&args),
        1,
        "live lease must refuse export"
    );
    let id = Uuid::now_v7();
    storage.cancel(id, true).unwrap();
    let crash = ScratchDir::new("motor-offline-checkpoint-crash");
    copy_store(&root, &crash);
    let args = vec!["--root".into(), crash.to_str().unwrap().into()];
    fs::create_dir(crash.join("state.tmp")).unwrap();
    assert_eq!(crate::cli::store_checkpoint_main(&args), 1);
    fs::remove_dir(crash.join("state.tmp")).unwrap();
    assert_eq!(crate::cli::store_checkpoint_main(&args), 0);
    let value: Value =
        serde_json::from_slice(&fs::read(crash.join("state.json")).unwrap()).unwrap();
    assert_eq!(value["jobs"][id.to_string()]["pending_cancel"], true);
    assert_eq!(
        crate::cli::store_checkpoint_main(&[]),
        crate::cli::EXIT_USAGE
    );
}

fn seed_state() -> State {
    let mut state = State::default();
    for n in 0..8000 {
        state.jobs.insert(
            Uuid::now_v7(),
            Arc::new(Job {
                queue_wait_limit_s: 900,
                runner_instance: Some("build-server".into()),
                direct_secret_hash: Some([7; 32]),
                workspace_key: Some(format!("workspace-{}", n % 547)),
                retain_until_ms: Some(now_ms() + RETENTION_MS),
                attribution: Some(JobAttribution {
                    session: format!("session-{n}"),
                    preset: Some("worker".into()),
                    scope_ref: "scope".into(),
                    scope_epoch: 1,
                }),
                ..Job::default()
            }),
        );
    }
    for n in 0..547 {
        let key = format!("workspace-{n}");
        state.snapshots.insert(
            key.clone(),
            BTreeMap::from([("repo".into(), "a".repeat(40))]),
        );
        state.snapshot_used_at_ms.insert(key, now_ms());
    }
    state
}
fn lifecycle(storage: &Storage, id: Uuid) {
    storage
        .create_authorized(
            id,
            900,
            None,
            Some("build-server".into()),
            true,
            Some([3; 32]),
        )
        .unwrap();
    storage.retain_job(id, Some("workspace-0".into())).unwrap();
    storage
        .hosted_route(id, crate::HostedJobState::new(&crate::Config::default()))
        .unwrap();
    storage.hosted_update(id, |s| s.mark_run_sent()).unwrap();
    storage
        .hosted_update(id, |s| {
            s.terminal = Some(terminal(id));
            s.pending_finish = Some(crate::hosted::placement::Finish {
                outcome: "lost".into(),
                run_ms: 0,
                cpu_probe: None,
            });
        })
        .unwrap();
    storage
        .hosted_update(id, |s| {
            s.pending_finish = None;
            s.finish_done = true;
        })
        .unwrap();
    storage.terminal_observed(id).unwrap();
    storage.terminal_delivered(id).unwrap();
}

#[test]
fn lifecycle_writes_record_sized_bytes_with_8000_retained_jobs() {
    let seed = seed_state();
    let mut results = Vec::new();
    for legacy in [true, false] {
        let root = ScratchDir::new("motor-journal-write-volume");
        fs::write(root.join("state.json"), serde_json::to_vec(&seed).unwrap()).unwrap();
        let storage = Storage::open(&root).unwrap();
        if legacy {
            *storage.persistence.backend.lock().unwrap() = journal::Backend::Legacy;
        }
        let metrics = &storage.persistence.metrics;
        metrics.append_bytes.store(0, Ordering::Relaxed);
        metrics.checkpoint_bytes.store(0, Ordering::Relaxed);
        metrics.syncs.store(0, Ordering::Relaxed);
        lifecycle(&storage, Uuid::now_v7());
        let hot = metrics.append_bytes.load(Ordering::Relaxed)
            + metrics.checkpoint_bytes.load(Ordering::Relaxed);
        let syncs = metrics.syncs.load(Ordering::Relaxed);
        metrics.checkpoint_bytes.store(0, Ordering::Relaxed);
        if !legacy {
            storage.persistence.checkpoint(&storage.state).unwrap();
        }
        let background = metrics.checkpoint_bytes.load(Ordering::Relaxed);
        eprintln!("8000 retained jobs + 547 snapshots; legacy={legacy}: lifecycle_bytes={hot}, lifecycle_syncs={syncs}, explicit_checkpoint_bytes={background}");
        results.push(hot);
    }
    assert!(
        results[0] > 8_000_000,
        "legacy comparison must actually rewrite the seeded store"
    );
    assert!(
        results[1] < 32_768,
        "eight real lifecycle transitions must write only their changed records"
    );
    assert!(results[0] > results[1] * 100);
}

fn rollback_fixture(root: &Path) -> (Storage, Uuid, Value) {
    let storage = Storage::open(root).unwrap();
    let id = Uuid::now_v7();
    lifecycle(&storage, id);
    storage.local_terminal(terminal(id)).unwrap();
    storage
        .accepted(
            "rollback".into(),
            BTreeMap::from([("repo".into(), "commit".into())]),
        )
        .unwrap();
    storage
        .update(|s| {
            let job = Arc::make_mut(s.jobs.get_mut(&id).unwrap());
            // Completed jobs refuse new cancels; seed legacy intent to check older readers preserve it.
            job.pending_cancel = true;
            job.terminal_delivered_at_ms = None;
            job.retain_until_ms = Some(1);
            let hosted = job.hosted.as_mut().unwrap();
            hosted.pending_finish = Some(crate::hosted::placement::Finish {
                outcome: "lost".into(),
                run_ms: 0,
                cpu_probe: None,
            });
            hosted.workspace_slot = Some(3);
            // The rollback reader rejects wire members introduced after its
            // lease schema. Test the job metadata extension with a body it
            // already supports.
            let mut lease = checkout_copies::tests::lease_body(id);
            lease.allow_spill = None;
            lease.queue_key = None;
            hosted.lease_request = Some(lease);
        })
        .unwrap();
    let expected = durable_value(root).unwrap();
    (storage, id, expected)
}

fn archived_hosted_replacement(root: &Path) -> (Storage, Uuid) {
    let storage = Storage::open(root).unwrap();
    let id = Uuid::now_v7();
    lifecycle(&storage, id);
    storage
        .update(|state| {
            let job = Arc::make_mut(state.jobs.get_mut(&id).unwrap());
            job.build_server_job_id = Some(Uuid::now_v7());
            job.local_terminal = None;
            job.remote_terminal = None;
            job.terminal_observed_at_ms = None;
            job.terminal_delivered_at_ms = None;
            let hosted = job.hosted.as_mut().unwrap();
            hosted.run_delivery = Default::default();
            hosted.billing = crate::BillingStatus::Unavailable;
        })
        .unwrap();
    (storage, id)
}

#[test]
fn audit_12_archived_hosted_completion_preserves_replacement_cancel() {
    let root = ScratchDir::new("archived-hosted-cancel");
    let (storage, id) = archived_hosted_replacement(&root);
    storage.cancel(id, true).unwrap();
    assert!(
        storage.job(id).unwrap().pending_cancel,
        "the completed archived booking discarded a live replacement's cancel intent"
    );
    storage.cancel(id, false).unwrap();
    assert!(
        !storage.job(id).unwrap().hosted_complete(),
        "an archived hosted terminal cannot complete its replacement job"
    );
    assert!(
        !storage.unsettled_hosted().contains(&id),
        "a settled archived booking cannot be re-elected because its replacement is live"
    );
    storage.cancel(id, true).unwrap();
    storage
        .hosted_update(id, |state| {
            state.finish_done = false;
            state.lease_attempted = true;
        })
        .unwrap();
    assert!(
        storage.unsettled_hosted().contains(&id),
        "an unsettled archived booking still needs its own cleanup"
    );
    assert!(storage.job(id).unwrap().pending_cancel);
    storage.shutdown().unwrap();
}

#[test]
fn audit_12_stale_hosted_terminal_preserves_replacement_cancel() {
    let root = ScratchDir::new("archived-hosted-terminal");
    let (storage, id) = archived_hosted_replacement(&root);
    storage
        .update(|state| Arc::make_mut(state.jobs.get_mut(&id).unwrap()).pending_cancel = true)
        .unwrap();
    storage.hosted_terminal(id, terminal(id)).unwrap();
    let job = storage.job(id).unwrap();
    assert!(
        job.pending_cancel,
        "a stale hosted terminal consumed the replacement's cancel intent"
    );
    assert!(job.terminal_observed_at_ms.is_none());
    storage.shutdown().unwrap();
}

#[test]
fn audit_12_settlement_metadata_preserves_unconfirmed_cancel_without_real_terminal() {
    for terminal_kind in 0..3 {
        for finish_done in [false, true] {
            let root = ScratchDir::new("metadata-only-cancel");
            let storage = Storage::open(&root).unwrap();
            let id = Uuid::now_v7();
            lifecycle(&storage, id);
            storage
                .update(|state| {
                    let job = Arc::make_mut(state.jobs.get_mut(&id).unwrap());
                    job.pending_cancel = true;
                    let hosted = job.hosted.as_mut().unwrap();
                    hosted.terminal = match terminal_kind {
                        0 => None,
                        1 => Some(
                            TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                                .with_refusal_detail(
                                    "hosted_cancel_unconfirmed: no real terminal received",
                                ),
                        ),
                        _ => Some(
                            TerminalRecord::new(id, Outcome::OutcomeUnknown, 0, 0, 0)
                                .with_refusal_detail(crate::hosted::CANCEL_ACKNOWLEDGED),
                        ),
                    };
                    hosted.finish_done = finish_done;
                    hosted.billing = if finish_done {
                        crate::BillingStatus::Pending
                    } else {
                        crate::BillingStatus::Available
                    };
                })
                .unwrap();
            storage.cancel(id, true).unwrap();
            assert!(storage.job(id).unwrap().pending_cancel, "settlement metadata consumed unconfirmed intent: terminal_kind={terminal_kind}, finish_done={finish_done}");
            storage.shutdown().unwrap();
            drop(storage);
            let reopened = Storage::open(&root).unwrap();
            assert!(reopened.job(id).unwrap().pending_cancel);
            reopened.shutdown().unwrap();
        }
    }
}

fn assert_old_client(root: &Path, id: Uuid, expected: &Value) {
    let helper = std::env::var_os("MOTOR_ROLLBACK_CLIENT")
        .expect("run python3 scripts/mixed-version.py for the real 222d833 client");
    let config = root.join("rollback-config.json");
    fs::write(
        &config,
        serde_json::to_vec(&crate::Config::default()).unwrap(),
    )
    .unwrap();
    let output = std::process::Command::new(helper)
        .args([
            "127.0.0.1:1",
            config.to_str().unwrap(),
            root.to_str().unwrap(),
            "store",
            &id.to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut actual_job = actual["jobs"][id.to_string()].clone();
    let mut expected_job = expected["jobs"][id.to_string()].clone();
    assert_eq!(actual_job["pending_cancel"], true);
    assert_eq!(actual_job["hosted"]["run_sent"], true);
    assert_eq!(expected_job["hosted"]["workspace_slot"], 3);
    assert!(actual_job["hosted"].get("workspace_slot").is_none());
    expected_job["hosted"]
        .as_object_mut()
        .unwrap()
        .remove("workspace_slot");
    assert!(
        actual.get("_journal").is_none(),
        "old attach must actually rewrite the compatible JSON"
    );
    assert!(actual_job["retain_until_ms"].as_u64().unwrap() > 1);
    actual_job
        .as_object_mut()
        .unwrap()
        .remove("retain_until_ms");
    expected_job
        .as_object_mut()
        .unwrap()
        .remove("retain_until_ms");
    // The old binary still has the retired `spill_wait_ms` field and writes
    // it back as null; the current binary ignores it on read.
    assert_eq!(
        actual_job["hosted"]
            .as_object_mut()
            .unwrap()
            .remove("spill_wait_ms"),
        Some(Value::Null)
    );
    assert_eq!(
        actual_job, expected_job,
        "old reader/writer must retain every job transition"
    );
    for map in ["snapshots", "snapshot_used_at_ms"] {
        assert_eq!(actual[map], expected[map]);
    }
    let reopened = Storage::open(root).unwrap();
    assert!(reopened.job(id).unwrap().pending_cancel);
    let hosted = reopened.job(id).unwrap().hosted.unwrap();
    assert!(hosted.run_sent());
    assert_eq!(hosted.workspace_slot, None);
    assert_eq!(
        hosted.lease_request.unwrap().workspace_key_hash,
        checkout_copies::tests::lease_body(id).workspace_key_hash
    );
    assert!(reopened.job(id).unwrap().retain_until_ms.unwrap() > 1);
}

#[test]
#[ignore = "mixed-version gate builds the real rollback client"]
fn rollback_clean_shutdown_exports_every_transition_for_222d833() {
    let root = ScratchDir::new("motor-clean-rollback");
    let (storage, id, expected) = rollback_fixture(&root);
    storage.shutdown().unwrap();
    drop(storage);
    assert_old_client(&root, id, &expected);
}

#[test]
#[ignore = "mixed-version gate builds the real rollback client"]
fn rollback_offline_checkpoint_exports_crash_suffix_for_222d833() {
    let root = ScratchDir::new("motor-crash-rollback");
    let (storage, id, expected) = rollback_fixture(&root);
    stop_worker(&storage);
    let crash = ScratchDir::new("motor-crash-rollback-copy");
    copy_store(&root, &crash);
    let stale: Value =
        serde_json::from_slice(&fs::read(crash.join("state.json")).unwrap()).unwrap();
    assert!(stale["jobs"].as_object().unwrap().is_empty());
    assert_eq!(
        crate::cli::store_checkpoint_main(&["--root".into(), crash.to_str().unwrap().into()]),
        0
    );
    assert_old_client(&crash, id, &expected);
}

#[tokio::test]
#[ignore = "mixed-version gate builds the real rollback client"]
async fn rollback_ignores_restart_request_and_upload_interruption_marker() {
    use crate::hosted::{
        boat_tests::committed_repo,
        tests::harness::{Behavior, Harness},
        Client,
    };
    use motor_protocol::{Outcome, Ran, StreamRecord};
    use std::sync::atomic::Ordering;

    let helper = std::env::var_os("MOTOR_ROLLBACK_CLIENT")
        .expect("run python3 scripts/mixed-version.py for the real 222d833 client");
    let h = Harness::new(Behavior::InterruptedAttach).await;
    let (scratch, repo) = committed_repo();
    let root = scratch.0.join("state");
    let storage = Arc::new(crate::hosted_salt::tests::storage(&root).unwrap());
    let id = Uuid::now_v7();
    storage.create(id, 120, None, None, false).unwrap();
    storage.hosted_route(id, h.route.clone()).unwrap();
    let request = Harness::request(&repo);
    let (channel, _) = Client::new(h.route.clone())
        .run(id, &request, &storage)
        .await
        .unwrap();
    drop(channel);
    storage.run_sent(id, true).unwrap();
    // This booking uses the caller's ID. Omit the lease body so the archived
    // reader is tested on resume data, not on newer lease request fields.
    storage
        .hosted_update(id, |route| route.lease_request = None)
        .unwrap();
    storage
        .save_resume(
            id,
            Some(serde_json::json!({
                "request": request,
                "returns": crate::ReturnOptions::default(),
                "caller": "direct",
                "submitted_at_ms": now_ms(),
            })),
        )
        .unwrap();
    storage.save_interrupted_upload(id, 0).unwrap();
    storage.shutdown().unwrap();
    drop(storage);
    let disk: Value = serde_json::from_slice(&fs::read(root.join("state.json")).unwrap()).unwrap();
    assert_eq!(
        disk["jobs"][id.to_string()]["resume"]["interrupted_upload"],
        true
    );

    let config = scratch.0.join("rollback-config.json");
    fs::write(&config, serde_json::to_vec(&h.config()).unwrap()).unwrap();
    let mut command = tokio::process::Command::new(helper);
    command
        .env("MOTOR_FAKE_BROKER_TOKEN", "hosted-test-bearer")
        .args([
            "127.0.0.1:1",
            config.to_str().unwrap(),
            root.to_str().unwrap(),
            "attach",
            &id.to_string(),
            "0",
        ])
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(30), command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let terminal = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(
            |line| match serde_json::from_str::<StreamRecord>(line).unwrap() {
                StreamRecord::Terminal(terminal) => Some(terminal),
                _ => None,
            },
        )
        .expect("archived client did not report a terminal");
    assert_eq!(terminal.job_id, id);
    match terminal.outcome {
        Outcome::RefusedBeforeStart { .. } => assert_eq!(terminal.ran, Some(Ran::None)),
        // The archive predates hosted upload recovery. It may decline to
        // interpret the result, but must never book or send another Run.
        Outcome::OutcomeUnknown => {}
        _ => panic!("archived reader reported an unexpected outcome: {terminal:?}"),
    }
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
}

#[test]
fn failed_rotation_cannot_append_behind_an_unpublished_segment() {
    let root = ScratchDir::new("motor-rotation-failure");
    let storage = Storage::open(&root).unwrap();
    let id = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    storage.cancel(id, true).unwrap();
    let checkpoint: Value =
        serde_json::from_slice(&fs::read(root.join("state.json")).unwrap()).unwrap();
    let epoch = checkpoint["_journal"]["epoch"].as_str().unwrap();
    // Model creation succeeding before its directory sync reports an error.
    fs::write(root.join(format!("journal-{epoch}-{:020}.jsonl", 3)), b"").unwrap();
    assert!(storage.persistence.checkpoint(&storage.state).is_err());
    assert!(storage.cancel(id, false).is_err());
    let crash = ScratchDir::new("motor-rotation-failure-crash");
    copy_store(&root, &crash);
    let recovered = Storage::open(&crash).unwrap();
    assert!(recovered.job(id).unwrap().pending_cancel);
    recovered.cancel(id, false).unwrap();
    let again = ScratchDir::new("motor-rotation-failure-reappend");
    copy_store(&crash, &again);
    assert!(
        !Storage::open(&again)
            .unwrap()
            .job(id)
            .unwrap()
            .pending_cancel
    );
}
