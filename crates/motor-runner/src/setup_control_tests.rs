use super::*;
use cortexkit_test_support::ScratchDir;
use std::{fs, path::Path};

fn shell(script: &str, argument: &Path) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", script, "sh"]).arg(argument);
    command
}

/// Runs `script` as a preparation and stops it once the script has created the
/// file it was given. Returns the script's error and the file's content.
fn stopped_once_ready(script: &str) -> (io::Error, String) {
    let scratch = ScratchDir::new("setup-stop");
    let ready = scratch.join("ready");
    let control = Arc::new(SetupControl::new());
    let error = std::thread::scope(|threads| {
        let preparation = threads.spawn(|| {
            scope(control.clone(), || {
                let _step = enter("fetch cargo dependencies");
                output(&mut shell(script, &ready)).unwrap_err()
            })
        });
        while !ready.exists() {
            assert!(!preparation.is_finished(), "the script ended by itself");
            std::thread::yield_now();
        }
        control.stop(StopReason::JobEnded);
        preparation.join().unwrap()
    });
    (error, fs::read_to_string(&ready).unwrap())
}

#[test]
fn a_stop_kills_a_command_that_ignores_sigterm_and_its_child() {
    let (error, pids) = stopped_once_ready(
        "trap '' TERM; sleep 1000 & echo $$ $! > \"$1.new\"; mv \"$1.new\" \"$1\"; wait; wait",
    );
    assert_eq!(
        error.to_string(),
        "preparing the checkout was stopped in the step \"fetching crates\""
    );
    let pids: Vec<libc::pid_t> = pids
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    for pid in pids {
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "{pid} is still running");
    }
}

/// Git removes its lock files on SIGTERM, so it must get that signal first.
#[test]
fn a_stop_lets_the_command_clean_up_first() {
    let scratch = ScratchDir::new("setup-stop-cleanup");
    let lock = scratch.join("ref.lock");
    let ready = scratch.join("ready");
    let control = Arc::new(SetupControl::new());
    std::thread::scope(|threads| {
        let preparation = threads.spawn(|| {
            scope(control.clone(), || {
                output(
                    shell(
                        "trap 'rm \"$2\"; exit 1' TERM; : > \"$2\"; : > \"$1\"; while :; do sleep 0.01; done",
                        &ready,
                    )
                    .arg(&lock),
                )
                .unwrap_err()
            })
        });
        while !ready.exists() {
            std::thread::yield_now();
        }
        assert!(lock.exists());
        control.stop(StopReason::Limit);
        preparation.join().unwrap();
    });
    assert!(!lock.exists());
}

#[test]
fn large_input_and_output_pass_at_the_same_time() {
    // Each stream is far larger than a pipe, and the command writes both
    // outputs before it has read all of its input.
    let input = vec![b'x'; 4 << 20];
    let mut command = Command::new("sh");
    command.args(["-c", "tee /dev/stderr"]);
    let control = Arc::new(SetupControl::new());
    for prepared in [false, true] {
        let mut run = || output_with_input(&mut command, &input).unwrap();
        let output = if prepared {
            scope(control.clone(), run)
        } else {
            run()
        };
        assert!(output.status.success());
        assert!(output.stdout == input);
        assert!(output.stderr == input);
    }
}

#[test]
fn a_failed_command_that_did_not_read_its_input_keeps_its_own_message() {
    let mut command = Command::new("sh");
    command.args(["-c", "exec <&-; echo broken >&2; exit 3"]);
    let output = output_with_input(&mut command, &vec![b'x'; 4 << 20]).unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stderr, b"broken\n");
}

#[test]
fn after_a_stop_only_cleanup_starts_commands() {
    let control = Arc::new(SetupControl::new());
    control.stop(StopReason::JobEnded);
    control.stop(StopReason::Limit);
    assert_eq!(control.stopped().unwrap().reason, StopReason::JobEnded);
    scope(control, || {
        assert!(check().is_err());
        assert!(pause(Duration::from_secs(1000)).is_err());
        assert!(output(&mut Command::new("true")).is_err());
        assert!(cleanup(|| output(&mut Command::new("true")))
            .unwrap()
            .status
            .success());
        assert!(output(&mut Command::new("true")).is_err());
    });
    assert!(output(&mut Command::new("true")).unwrap().status.success());
}

#[test]
fn a_stop_ends_the_wait_for_a_lock_another_preparation_holds() {
    let mutex = Mutex::new(());
    let scratch = ScratchDir::new("setup-stop-lock");
    let open = || fs::File::create(scratch.join("lock")).unwrap();
    let file = open();
    lock_file(&file).unwrap();
    let _held = mutex.lock().unwrap();
    let control = Arc::new(SetupControl::new());
    let (waiting, started) = mpsc::channel();
    std::thread::scope(|threads| {
        let preparation = threads.spawn(|| {
            scope(control.clone(), || {
                waiting.send(()).unwrap();
                let mutex_error = lock(&mutex).unwrap_err();
                let file_error = lock_file(&open()).unwrap_err();
                (mutex_error, file_error)
            })
        });
        started.recv().unwrap();
        assert!(!preparation.is_finished());
        control.stop(StopReason::JobEnded);
        let (mutex_error, file_error) = preparation.join().unwrap();
        assert_eq!(mutex_error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(file_error.kind(), io::ErrorKind::Interrupted);
    });
}

#[test]
fn a_limit_of_its_own_ends_a_command_outside_a_preparation_too() {
    let error =
        output_within(Command::new("sleep").arg("1000"), Duration::from_millis(20)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn steps_name_what_the_caller_waits_for_and_return_to_the_step_around_them() {
    let control = Arc::new(SetupControl::new());
    let label = || control.step().label();
    scope(control.clone(), || {
        assert_eq!(label(), "copying files");
        for (operation, expected) in [
            ("restore workspace access", "restoring access"),
            (
                "prepare sibling snapshots",
                "snapshotting sibling checkouts",
            ),
            ("prepare javascript dependencies", "installing packages"),
            ("fetch cargo dependencies", "fetching crates"),
        ] {
            crate::setup_log::phase(operation, || {
                assert_eq!(label(), expected);
                crate::setup_log::phase("an operation without a name for callers", || {
                    assert_eq!(label(), expected);
                });
            });
            assert_eq!(label(), "copying files");
        }
    });
}
