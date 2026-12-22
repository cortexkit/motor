use super::*;
use cortexkit_test_support::ScratchDir;

const COPIED: InputsCaptured = InputsCaptured {
    at_ms: 1_797_930_000_000,
    progress: true,
};

fn waiting_job(storage: &Storage) -> Uuid {
    let id = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    storage
        .save_resume(id, Some(serde_json::json!({"request": "kept as it was"})))
        .unwrap();
    id
}

#[test]
fn the_time_is_durable_together_with_the_copy_it_describes() {
    let root = ScratchDir::new("inputs-captured-durable");
    let storage = Storage::open(&root).unwrap();
    let id = waiting_job(&storage);
    storage
        .save_snapshot(id, serde_json::json!({"main": "copy"}), Some(COPIED))
        .unwrap();
    // Read what a crash at this moment would leave behind.
    let disk = crate::storage::durable_value(&root).unwrap();
    let job = &disk["jobs"][id.to_string()];
    assert_eq!(job["resume"]["capture"]["main"], "copy");
    assert_eq!(
        job["inputs_captured"],
        serde_json::json!({"at_ms": 1_797_930_000_000_u64, "progress": true})
    );
    drop(storage);
    let reopened = Storage::open(&root).unwrap();
    assert_eq!(reopened.inputs_captured(id), Some(COPIED));
}

#[test]
fn a_record_without_the_time_stays_unknown_and_unchanged() {
    let root = ScratchDir::new("inputs-captured-unknown");
    let storage = Storage::open(&root).unwrap();
    let id = waiting_job(&storage);
    storage
        .save_snapshot(id, serde_json::json!({"main": "copy"}), None)
        .unwrap();
    drop(storage);
    let disk = crate::storage::durable_value(&root).unwrap();
    let job = &disk["jobs"][id.to_string()];
    assert_eq!(job["resume"]["capture"]["main"], "copy");
    assert!(job.get("inputs_captured").is_none(), "{job}");
    assert_eq!(Storage::open(&root).unwrap().inputs_captured(id), None);
}

#[test]
fn copying_again_forgets_the_earlier_time() {
    let root = ScratchDir::new("inputs-captured-cleared");
    let storage = Storage::open(&root).unwrap();
    let id = waiting_job(&storage);
    storage
        .save_snapshot(id, serde_json::json!({}), Some(COPIED))
        .unwrap();
    storage.clear_inputs_captured(id).unwrap();
    drop(storage);
    assert_eq!(Storage::open(&root).unwrap().inputs_captured(id), None);
}
