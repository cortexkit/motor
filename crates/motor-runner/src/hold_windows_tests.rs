use super::*;
use cortexkit_test_support::ScratchDir;

const NOW: u64 = 1_767_238_200_000; // 2026-01-01 03:30 UTC.
const CONTENT: &[u8] = br#"{"owner":"nightly-check","expires_at":"2026-01-01T04:00:00Z"}"#;

fn fixture() -> (ScratchDir, State) {
    let root = ScratchDir::new("windows-hold");
    let paths = (root.join("hold"), root.join("grant"));
    std::fs::create_dir(&paths.0).unwrap();
    std::fs::create_dir(&paths.1).unwrap();
    (root, State::new(Some(Window::Always), Some(paths)))
}

#[test]
fn hold_refuses_file_reparse_point_instead_of_reading_its_target() {
    let (root, mut state) = fixture();
    let path = state.hold_dir.join("hold.json");
    let target = root.join("real.json");
    std::fs::write(&target, CONTENT).unwrap();
    std::os::windows::fs::symlink_file(&target, &path).unwrap();
    assert!(state.observe(NOW).hold.is_none());
    assert_eq!(state.bad.len(), 1);
    assert!(state.observe(NOW).hold.is_none());
    assert_eq!(state.bad.len(), 1);

    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&target, &path).unwrap();
    let snapshot = state.observe(NOW);
    assert!(state.apply(NOW, true, snapshot));
    assert_eq!(
        std::fs::read(state.grant_dir.join("granted.json")).unwrap(),
        CONTENT
    );
}

#[test]
fn hold_refuses_an_open_directory_as_nonregular() {
    let (_root, mut state) = fixture();
    let path = state.hold_dir.join("hold.json");
    std::fs::create_dir(&path).unwrap();
    assert!(open_hold(&path).unwrap().metadata().unwrap().is_dir());
    assert!(state.observe(NOW).hold.is_none());
    assert_eq!(state.bad.len(), 1);
}
