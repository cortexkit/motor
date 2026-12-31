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

/// `install-guest.py` asks the runner two questions while it builds the job
/// image and stops unless the answers are these refusals.
#[cfg(target_os = "linux")]
#[test]
fn job_image_probe_gets_the_refusal_the_recipe_expects() {
    let recipe = include_str!("../../../../script/tenant-image/install-guest.py");
    for (args, refusal) in [
        (
            &["tenant-agent", "image-capability-probe"][..],
            "tenant-agent takes no arguments",
        ),
        (
            &[
                "image-capability-probe",
                "--tenant-vm",
                "--backend",
                "macos-vm",
            ][..],
            "--tenant-vm requires the Linux host backend",
        ),
    ] {
        let quoted: Vec<_> = args.iter().map(|arg| format!("{arg:?}")).collect();
        let call = format!("refuse_probe([{}],", quoted.join(", "));
        assert!(recipe.contains(&call), "the recipe no longer asks {call}");
        assert!(recipe.contains(&format!("{refusal:?}")));
        let output = Command::new(env!("CARGO_BIN_EXE_motor-runner"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(refusal), "{stderr}");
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
