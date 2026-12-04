use super::*;

#[test]
fn snapshot_refusal_keeps_first_error_line_and_redacts_before_bounding() {
    let secret = "private-first-line\nprivate-second-line";
    let state = Path::new("/snapshot-test-state/spools");
    let detail = snapshot_refusal_detail(
        format!("snapshot capture failed: fatal: {secret} at /snapshot-test-state/spools/index\nsecond stderr line"),
        state,
        [secret.to_owned()],
    );
    assert_eq!(
        detail,
        "snapshot capture failed: fatal: client environment at snapshot state/index"
    );
    let long = snapshot_refusal_detail(
        format!("snapshot capture failed: {}", "é".repeat(1000)),
        state,
        [],
    );
    assert!(long.len() <= REFUSAL_DETAIL_MAX_BYTES);
    assert!(long.len() >= REFUSAL_DETAIL_MAX_BYTES - 1);
}
