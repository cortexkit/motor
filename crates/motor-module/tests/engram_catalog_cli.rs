use std::{fs, path::Path, process::Command};

#[path = "it/command_line.rs"]
mod command_line;
#[path = "it/doctor.rs"]
mod doctor;

#[test]
fn cli_commands_do_not_write_the_module_backup_catalog() {
    let scratch = cortexkit_test_support::ScratchDir::new("ck-motor-engram-cli");
    let data_home = scratch.path().to_path_buf();
    let catalog = data_home.join("cortexkit/ck-motor/engram-catalog.json");
    let ck_motor = cortexkit_test_support::ckdev_binary(Path::new(env!("CARGO_BIN_EXE_ck-motor")));
    for args in [
        vec!["--manifest"],
        vec!["--causes"],
        vec!["run", "--help"],
        vec!["attach", "--help"],
    ] {
        let output = Command::new(&ck_motor)
            .args(&args)
            .env("XDG_DATA_HOME", &data_home)
            .env("HOME", &data_home)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!catalog.exists(), "{args:?} wrote {}", catalog.display());
    }
}

fn motor() -> Command {
    Command::new(cortexkit_test_support::ckdev_binary(Path::new(env!(
        "CARGO_BIN_EXE_ck-motor"
    ))))
}

#[test]
fn module_launch_refuses_a_different_config_path() {
    let scratch = cortexkit_test_support::ScratchDir::new("motor-launch-path");
    let wrong = scratch.join("another.jsonc");
    let expected = scratch.join("cortexkit/motor.jsonc");
    let output = motor()
        .args(["--subc", "unused", "--config"])
        .arg(&wrong)
        .env("XDG_CONFIG_HOME", scratch.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains(wrong.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains(expected.to_str().unwrap()), "{stderr}");
}

#[test]
fn module_launch_refuses_test_controls_in_main_dev_config() {
    let scratch = cortexkit_test_support::ScratchDir::new("motor-launch-dev");
    let dev = scratch.join("dev.jsonc");
    fs::write(
        &dev,
        r#"{"runner_instance":"main","inject_tree_hash_mismatch":false}"#,
    )
    .unwrap();
    let output = motor()
        .args(["--subc", "unused", "--dev-config"])
        .arg(&dev)
        .env("XDG_CONFIG_HOME", scratch.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("test control fields are forbidden for runner_instance main"),
        "{stderr}"
    );
}
