use cortexkit_test_support::ScratchDir;
use std::process::Command;

#[test]
fn unknown_backends_are_refused_before_any_state_is_created() {
    for backend in ["vm", "typo"] {
        let scratch = ScratchDir::new("motor-backend-cli");
        let state = scratch.join("state");
        let output = Command::new(env!("CARGO_BIN_EXE_motor-runner"))
            .args(["serve", "--backend", backend, "--state-root"])
            .arg(&state)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("unknown backend; expected host, windows-vm or macos-vm"),
            "{stderr}"
        );
        assert!(!state.exists());
    }
}

#[cfg(unix)]
#[test]
fn windows_vm_backend_is_refused_away_from_windows() {
    let scratch = ScratchDir::new("motor-windows-vm-cli");
    let state = scratch.join("state");
    let output = Command::new(env!("CARGO_BIN_EXE_motor-runner"))
        .args(["serve", "--backend", "windows-vm", "--vm-config"])
        .arg(scratch.join("vm.toml"))
        .arg("--state-root")
        .arg(&state)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("--backend windows-vm runs only on Windows"),
        "{stderr}"
    );
    assert!(!state.exists());
}
