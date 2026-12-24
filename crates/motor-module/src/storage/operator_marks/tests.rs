use super::*;
use cortexkit_test_support::ScratchDir;

fn job(storage: &Storage) -> Uuid {
    let id = Uuid::now_v7();
    storage.create(id, 60, None, None, false).unwrap();
    id
}

#[test]
fn both_marks_survive_a_restart_and_are_absent_until_set() {
    let root = ScratchDir::new("operator-marks");
    let storage = Storage::open(&root).unwrap();
    let (marked, plain) = (job(&storage), job(&storage));
    storage.mark_went_first(marked).unwrap();
    storage.mark_ended_by_other(marked).unwrap();
    let disk = crate::storage::durable_value(&root).unwrap();
    let stored = |id: Uuid| disk["jobs"][id.to_string()].clone();
    assert_eq!(stored(marked)["went_first"], true);
    assert_eq!(stored(marked)["ended_by_other"], true);
    assert!(stored(plain).get("went_first").is_none());
    assert!(stored(plain).get("ended_by_other").is_none());
    drop(storage);
    let job = Storage::open(&root).unwrap().job(marked).unwrap();
    assert!(job.went_first && job.ended_by_other);
}

/// To the ck-motor before these marks, they are members of the job record that
/// it doesn't know. The rest of the record type is the same, so opening a store
/// whose marks carry unknown names shows what that version does.
#[test]
fn a_ck_motor_that_does_not_know_the_marks_still_opens_the_store() {
    let root = ScratchDir::new("operator-marks-rollback");
    let storage = Storage::open(&root).unwrap();
    let id = job(&storage);
    storage.mark_went_first(id).unwrap();
    storage.mark_ended_by_other(id).unwrap();
    storage.shutdown().unwrap();
    drop(storage);
    let path = root.join("state.json");
    let text = std::fs::read_to_string(&path).unwrap();
    for name in ["\"went_first\"", "\"ended_by_other\""] {
        assert_eq!(text.matches(name).count(), 1, "{name}");
    }
    let unknown = text
        .replace("\"went_first\"", "\"unknown_first\"")
        .replace("\"ended_by_other\"", "\"unknown_other\"");
    std::fs::write(&path, unknown).unwrap();
    let job = Storage::open(&root).unwrap().job(id).unwrap();
    assert_eq!(job.queue_wait_limit_s, 60);
    assert!(!job.went_first && !job.ended_by_other);
}

#[test]
fn a_cancel_already_under_way_keeps_its_author() {
    let root = ScratchDir::new("operator-marks-author");
    let storage = Storage::open(&root).unwrap();
    let id = job(&storage);
    storage.cancel(id, true).unwrap();
    storage.mark_ended_by_other(id).unwrap();
    assert!(!storage.job(id).unwrap().ended_by_other);
}
