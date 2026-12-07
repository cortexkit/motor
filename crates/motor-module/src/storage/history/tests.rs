use super::*;
use crate::storage::{now_ms, Storage};
use cortexkit_test_support::ScratchDir;
use motor_protocol::RefusalReason;
use serde_json::{json, Value};

fn seed(store: &Storage, platform: Platform, caller: &str, instance: Option<&str>) -> (Uuid, u64) {
    let id = Uuid::now_v7();
    let submit = now_ms() - 3_000;
    let mut request = RunRequest::new(
        "private workspace",
        "/private/sample-project",
        "/private/cwd",
        "private command",
    );
    request.env.insert("PRIVATE".into(), "private value".into());
    request.platform = Some(platform);
    request.weight_hint = Some(6);
    store
        .create(id, 180, None, instance.map(str::to_owned), false)
        .unwrap();
    store.history_pending(id, Pending::new(&request, caller, submit));
    (id, submit)
}

pub(crate) fn records(root: &Path) -> Vec<Value> {
    let mut result = Vec::new();
    for file in read_dir(&root.join("history")).unwrap() {
        let file = file.unwrap();
        if let Some(day) = history_day(&file.file_name()) {
            let text = fs::read_to_string(file.path()).unwrap();
            assert!(text.ends_with('\n'));
            for line in text.lines() {
                let record: Value = serde_json::from_str(line).unwrap();
                let stamp = record["finished_at"].as_str().unwrap();
                assert!(stamp.starts_with(&day));
                assert!(stamp.ends_with('Z'));
                result.push(record);
            }
        }
    }
    result
}

fn sample(root: &Path) -> Value {
    let mut rows = records(root);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = rows.pop().unwrap();
    println!("history sample: {row}");
    row
}

#[test]
fn direct_linux_exit_records_metadata_and_terminal_replays_append_once() {
    let scratch = ScratchDir::new("history-direct-exit");
    let store = Storage::open(&scratch).unwrap();
    let (id, submit) = seed(&store, Platform::Linux, "direct", Some("build-runner"));
    store.started(id, false, submit + 1400).unwrap();
    let exit = TerminalRecord::new(id, Outcome::Exit { code: 7 }, 900, 2, 0);
    store.remote_terminal(exit.clone()).unwrap();
    store.remote_terminal(exit.clone()).unwrap();
    drop(store);
    let store = Storage::open(&scratch).unwrap();
    store.remote_terminal(exit).unwrap();
    let row = sample(&scratch);
    assert_eq!(row["job_id"], json!(id));
    assert_eq!(row["caller"], "direct");
    assert_eq!(row["project"], "sample-project");
    assert!(!row.to_string().contains("private"));
    assert_eq!(row["place"], "build-runner");
    assert_eq!(row["platform"], "linux");
    assert_eq!(row["vcpus"], 6);
    assert_eq!(row["network"], false);
    assert_eq!(row["queued_ms"], 1400);
    assert_eq!(row["run_ms"], 900);
    assert!(row["total_ms"].as_u64().unwrap() >= 3_000);
    assert_eq!(row["outcome"], json!({"type":"exit","code":7}));
    assert!(row.get("memory_mib").is_none());
    assert!(row.get("memory_peak_mib").is_none());
    assert!(!scratch.join(format!("history/pending/{id}.json")).exists());
}

#[test]
fn boat_placeholder_does_not_preempt_exit_after_reopen() {
    let scratch = ScratchDir::new("history-boat-exit");
    let store = Storage::open(&scratch).unwrap();
    let (id, submit) = seed(&store, Platform::Linux, "example-module", None);
    let placement = motor_lease::Placement {
        host: "boat:machine-test".into(),
        vm: Some("machine-test".into()),
    };
    store
        .hosted_route(
            id,
            crate::HostedJobState {
                placement: Some(placement.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    store.history_lease(id, &placement, 8192);
    store.run_sent(id, true).unwrap();
    store.started(id, true, submit + 720).unwrap();
    store.cancel_acknowledged_with_owner(id, true).unwrap();
    assert!(records(&scratch).is_empty());
    drop(store);
    let store = Storage::open(&scratch).unwrap();
    store
        .hosted_terminal(
            id,
            TerminalRecord::new(id, Outcome::Exit { code: 0 }, 1300, 0, 0),
        )
        .unwrap();
    let row = sample(&scratch);
    assert_eq!(row["caller"], "example-module");
    assert_eq!(row["project"], "sample-project");
    assert_eq!(row["place"], "boat/machine-test");
    assert_eq!(row["memory_mib"], 8192);
    assert_eq!(row["queued_ms"], 720);
    assert_eq!(row["outcome"], json!({"type":"exit","code":0}));
}

#[test]
fn restart_refusal_is_final_without_inventing_a_start() {
    let scratch = ScratchDir::new("history-restart-refusal");
    let store = Storage::open(&scratch).unwrap();
    let (id, _) = seed(
        &store,
        Platform::Macos,
        "example-module",
        Some("macos-runner"),
    );
    assert!(records(&scratch).is_empty());
    drop(store);
    let store = Storage::open(&scratch).unwrap();
    let terminal = store
        .settle_restart(id, "private command: do not retain this error detail")
        .unwrap();
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::LostToRestart
        }
    );
    let row = sample(&scratch);
    assert_eq!(row["project"], "sample-project");
    assert_eq!(
        row["outcome"],
        json!({"type":"refused_before_start","reason":"lost_to_restart"})
    );
    assert!(row.get("queued_ms").is_none());
    assert!(row.get("run_ms").is_none());
    assert!(!row.to_string().contains("private"));
}

#[test]
fn health_retirement_records_the_stored_unknown_outcome() {
    let scratch = ScratchDir::new("history-health-retirement");
    let store = Storage::open(&scratch).unwrap();
    let (id, _) = seed(
        &store,
        Platform::Windows,
        "example-module",
        Some("windows-runner"),
    );
    assert!(store
        .retire_health_job(id, "lost runner", now_ms())
        .unwrap());
    assert!(!store
        .retire_health_job(id, "lost runner", now_ms())
        .unwrap());
    let row = sample(&scratch);
    assert_eq!(row["outcome"], json!({"type":"outcome_unknown"}));
    assert!(row.get("queued_ms").is_none());
    assert!(row.get("run_ms").is_none());
}

#[test]
fn expired_hosted_placeholder_gets_one_unknown_line_even_after_reopen() {
    let scratch = ScratchDir::new("history-host-expired");
    let store = Storage::open(&scratch).unwrap();
    let (id, _) = seed(&store, Platform::Linux, "example-module", None);
    store
        .hosted_route(id, crate::HostedJobState::default())
        .unwrap();
    store.run_sent(id, true).unwrap();
    store.cancel_acknowledged_with_owner(id, true).unwrap();
    store.terminal_observed(id).unwrap();
    store.terminal_delivered(id).unwrap();
    assert!(records(&scratch).is_empty());
    store.record_expired_hosted_history(id).unwrap();
    drop(store);
    let store = Storage::open(&scratch).unwrap();
    store.record_expired_hosted_history(id).unwrap();
    assert_eq!(
        sample(&scratch)["outcome"],
        json!({"type":"outcome_unknown"})
    );
}

#[test]
fn idle_checkpoint_maintenance_observes_host_expiry() {
    let scratch = ScratchDir::new("history-host-idle-expiry");
    let store = Storage::open(&scratch).unwrap();
    let (id, _) = seed(&store, Platform::Linux, "example-module", None);
    store
        .hosted_route(
            id,
            crate::HostedJobState {
                retry_iat: Some(crate::hosted::now_s()),
                max_runtime_s: Some(60),
                ..Default::default()
            },
        )
        .unwrap();
    store.run_sent(id, true).unwrap();
    store.cancel_acknowledged_with_owner(id, true).unwrap();
    let deadline = store
        .job(id)
        .unwrap()
        .hosted
        .unwrap()
        .reattach_deadline_s()
        .unwrap()
        * 1000;
    let state = store.state.lock().unwrap();
    let mut history = store.history.lock().unwrap();
    history.record_expired_hosts(&state, deadline - 1);
    assert!(records(&scratch).is_empty());
    history.record_expired_hosts(&state, deadline);
    assert_eq!(
        sample(&scratch)["outcome"],
        json!({"type":"outcome_unknown"})
    );
}

#[test]
fn pruning_the_last_hosted_placeholder_retains_its_outcome() {
    let scratch = ScratchDir::new("history-placeholder-pruned");
    let store = Storage::open(&scratch).unwrap();
    let (id, _) = seed(&store, Platform::Linux, "example-module", None);
    store
        .hosted_route(id, crate::HostedJobState::default())
        .unwrap();
    store.run_sent(id, true).unwrap();
    store.cancel_acknowledged_with_owner(id, true).unwrap();
    store.terminal_observed(id).unwrap();
    store.terminal_delivered(id).unwrap();
    store
        .hosted_update(id, |route| {
            route.billing = crate::BillingStatus::Unavailable
        })
        .unwrap();
    assert!(records(&scratch).is_empty());
    store
        .update(|state| {
            std::sync::Arc::make_mut(state.jobs.get_mut(&id).unwrap()).retain_until_ms = Some(0);
        })
        .unwrap();
    assert!(store.job(id).is_none());
    assert_eq!(
        sample(&scratch)["outcome"],
        json!({"type":"outcome_unknown"})
    );
}

#[test]
fn startup_and_daily_sweep_use_utc_dates_and_leave_other_files_alone() {
    let scratch = ScratchDir::new("history-retention");
    let state = State::default();
    let root = scratch.join("history");
    fs::create_dir_all(root.join("pending")).unwrap();
    let orphan = root
        .join("pending")
        .join(format!("{}.json", Uuid::now_v7()));
    fs::write(&orphan, b"{}").unwrap();
    let old = root.join("jobs-2024-01-30.jsonl");
    let threshold = root.join("jobs-2024-01-31.jsonl");
    let invalid = root.join("jobs-2024-02-31.jsonl");
    for path in [&old, &threshold, &invalid] {
        fs::write(path, b"").unwrap();
    }
    // March 1, 2024, 00:00:00.123 UTC, 30 days after January 31.
    let now = 1_709_251_200_123;
    assert_eq!(
        utc(now).unwrap(),
        ("2024-03-01".into(), "2024-03-01T00:00:00.123Z".into())
    );
    let mut history = History::open(&scratch, &state, now);
    assert!(!old.exists());
    assert!(!orphan.exists());
    assert!(threshold.exists());
    assert!(invalid.exists());
    history.sweep(&state, now + DAY_MS);
    assert!(!threshold.exists());
    assert!(invalid.exists());
}

#[test]
fn append_failure_does_not_change_the_committed_job() {
    let scratch = ScratchDir::new("history-append-failure");
    let store = Storage::open(&scratch).unwrap();
    let id = Uuid::now_v7();
    fs::write(scratch.join("history"), b"not a directory").unwrap();
    let terminal = TerminalRecord::new(id, Outcome::Exit { code: 0 }, 1, 0, 0);
    store.remote_terminal(terminal.clone()).unwrap();
    assert_eq!(store.job(id).unwrap().remote_terminal, Some(terminal));
}
