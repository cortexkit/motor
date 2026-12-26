use super::*;
use motor_host::closure::closed_subjects;
use serde_json::{json, Value};

const MS: u64 = NOW * 1000;
/// A well-formed subject that never had a job on this host.
const STRANGER: &str = "acct:01BX5ZZKBKACTAV9WEVGEMMVRZ";

fn sub() -> String {
    claims(JOB).sub
}

#[test]
fn unknown_subjects_stay_closed_and_malformed_lists_yield_nothing() {
    let mut h = host();
    assert!(h.close_subjects(&[STRANGER.into()], MS).unwrap().is_empty());
    assert!(h.is_closed(STRANGER));
    assert!(!h.is_closed(RUNNER));
    assert_eq!(h.snapshot.closed.len(), 1);
    assert!(h
        .closed_gone(&[STRANGER.to_owned()].into_iter().collect())
        .is_empty());
    for reply in [
        Value::Null,
        json!("closed_subjects"),
        json!([sub()]),
        json!({}),
        json!({"closed_subjects": null}),
        json!({"closed_subjects": sub()}),
        json!({"closed_subjects": {"tenant": sub()}}),
        json!({"closed_subjects": [1, null, {"sub": sub()}, ["x"]]}),
        json!({"closed_subjects": ["tenant", "vm", "acct:", "acct:01arz3ndektsv4rrffq69g5fav",
            "acct:01ARZ3NDEKTSV4RRFFQ69G5FAVX", "acct:01ARZ3NDEKTSV4RRFFQ69G5FAI", "user:01ARZ3NDEKTSV4RRFFQ69G5FAV"]}),
    ] {
        assert!(closed_subjects(&reply).is_empty(), "{reply}");
    }
    assert_eq!(
        closed_subjects(
            &json!({"closed_subjects": [7, sub(), STRANGER, "org:01ARZ3NDEKTSV4RRFFQ69G5FAV"]})
        ),
        vec![
            sub(),
            STRANGER.to_owned(),
            "org:01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned()
        ]
    );
    // Only a well-formed subject can close anything.
    assert!(h
        .close_subjects(
            &closed_subjects(&json!({"closed_subjects": ["tenant"]})),
            MS
        )
        .unwrap()
        .is_empty());
}

/// The host cannot tell whether the data of a removed VM that an account shared
/// is gone, so it must not confirm that the account was erased.
#[test]
fn the_record_of_a_removed_shared_vm_withholds_the_erasure_confirmation() {
    let mut h = host();
    h.settings = host_settings()[1].clone();
    let listed = [STRANGER.to_owned()].into_iter().collect();
    h.close_subjects(&[STRANGER.into()], MS).unwrap();
    assert_eq!(h.closed_gone(&listed), [STRANGER]);
    h.snapshot.closed.insert(
        "tenant-1".into(),
        motor_host::closure::ClosedTenant {
            sub: STRANGER.into(),
            removed_ms: Some(MS),
            quarantine: Some("/var/lib/motor-vm/removed/tenant-1-1".into()),
            ..Default::default()
        },
    );
    assert!(h.closed_gone(&listed).is_empty());
}

/// CLOUD's recorded account-closure vector, shared with motor-lease's mirror.
pub(crate) const ACCOUNT_CLOSURE: &str =
    include_str!("../../../motor-lease/contracts/cloud/account-closure.json");
