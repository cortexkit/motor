use super::*;
use motor_winagent::pipestatus::{blank, RECORD_BYTES, RECORD_FILE};

fn ended_unit(f: &Fixture, runner: &Runner, exit: &str) -> (Uuid, PathBuf) {
    let id = monitoring::running_record(f, runner);
    let output = runner
        .config()
        .state_dir()
        .join("sandboxes")
        .join(id.to_string())
        .join("output");
    fs::create_dir_all(&output).unwrap();
    for (name, contents) in [("stdout", ""), ("stderr", ""), ("exit", exit)] {
        fs::write(output.join(name), contents).unwrap();
    }
    (id, output)
}

fn finished(runner: &Runner, id: Uuid) -> TerminalRecord {
    // Also the path of a job that a restarted runner recovers.
    runner.monitor_unit(id);
    let job: Job = read_json(&runner.record_path(id)).unwrap();
    assert!(runner.core.inner.lock().unwrap().pipestatuses.is_empty());
    job.terminal.unwrap()
}

#[test]
fn a_recorded_pipeline_is_reported_and_changes_nothing_else() {
    for (exit, code) in [("0\n", 0), ("3\n", 3)] {
        let f = Fixture::new();
        let runner = Runner::open(f.config()).unwrap();
        let (id, output) = ended_unit(&f, &runner, exit);
        let mut record = blank();
        record[..6].copy_from_slice(b"101 0\n");
        fs::write(output.join(RECORD_FILE), record).unwrap();
        let terminal = finished(&runner, id);
        assert_eq!(terminal.pipestatus, Some(vec![101, 0]));
        assert_eq!(terminal.outcome, Outcome::Exit { code });
        assert_eq!(terminal.refusal_detail(), None);
    }
}

#[test]
fn a_missing_or_hostile_record_reports_nothing() {
    let too_many = vec!["0"; 65].join(" ") + "\n";
    let too_long = format!("1 0\n{}", " ".repeat(RECORD_BYTES));
    let blank = String::from_utf8(blank().to_vec()).unwrap();
    for (case, record) in [
        ("missing", None),
        ("empty", Some("")),
        ("never written", Some(blank.as_str())),
        ("one part", Some("0\n")),
        ("letters", Some("1 zero\n")),
        ("too many parts", Some(too_many.as_str())),
        ("too long", Some(too_long.as_str())),
        ("symlink", Some("1 0\n")),
        ("directory", None),
    ] {
        let f = Fixture::new();
        let runner = Runner::open(f.config()).unwrap();
        let (id, output) = ended_unit(&f, &runner, "0\n");
        let path = output.join(RECORD_FILE);
        if let Some(record) = record {
            fs::write(&path, record).unwrap();
        }
        if case == "symlink" {
            // The link's target alone would be a valid record.
            fs::rename(&path, output.join("elsewhere")).unwrap();
            std::os::unix::fs::symlink("elsewhere", &path).unwrap();
        } else if case == "directory" {
            fs::create_dir(&path).unwrap();
        }
        let terminal = finished(&runner, id);
        assert_eq!(terminal.pipestatus, None, "{case}");
        assert_eq!(terminal.outcome, Outcome::Exit { code: 0 }, "{case}");
    }
}

#[test]
fn a_command_the_runner_stopped_or_that_died_by_signal_has_no_report() {
    let attached = |outcome, killed| {
        let f = Fixture::new();
        let runner = Runner::open(f.config()).unwrap();
        let id = monitoring::running_record(&f, &runner);
        let mut job = runner.core.inner.lock().unwrap().jobs[&id].clone();
        job.kill = killed;
        job.terminal(outcome, runner.now());
        super::super::pipestatus::attach(&mut job, Some(&vec![1, 0]));
        job.terminal.unwrap().pipestatus
    };
    assert_eq!(attached(Outcome::Exit { code: 0 }, None), Some(vec![1, 0]));
    assert_eq!(
        attached(Outcome::WindowsExit { code: 0 }, None),
        Some(vec![1, 0])
    );
    assert_eq!(attached(Outcome::Signal { signal: 9 }, None), None);
    assert_eq!(attached(Outcome::OutcomeUnknown, None), None);
    assert_eq!(
        attached(Outcome::Exit { code: 143 }, Some((Killed::Cancel, 1))),
        None
    );
}

/// The unit shell, the read-only recorder, the fixed record mount and the
/// reader together, in a real sandbox.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires the trusted build-server isolation gate; see motor-runner README"]
async fn isolated_pipeline_exit_codes_reach_the_terminal_record() {
    let f = Fixture::new();
    let mut config = f.config();
    config.isolate_jobs = true;
    config.base_commands.clear();
    let runner = Runner::open(config).unwrap();
    for (command, code, pipestatus) in [
        ("false | cat", 0, Some(vec![1, 0])),
        ("(exit 4) | (exit 5) | cat", 0, Some(vec![4, 5, 0])),
        (
            // The job may write the record, but not replace it or the recorder.
            "set -e; no() { if \"$@\" 2>/dev/null; then exit 90; fi; }; \
             no rm -f /motor-output/pipestatus; no mv /motor-output/pipestatus /tmp/x; \
             no bash -c 'echo x >>/motor-tools/pipestatus.sh'; no rm -f /motor-tools/pipestatus.sh; \
             test -z \"${BASH_ENV-}\"; bash -c 'test -z \"${BASH_ENV-}\"'; false | cat",
            0,
            Some(vec![1, 0]),
        ),
        // Forged like any output of the job; it changes no outcome.
        (
            "true | true; echo '7 7' 1<>/motor-output/pipestatus; exec false",
            1,
            Some(vec![7, 7]),
        ),
        (
            "true | true; echo x >/motor-output/pipestatus; exec true",
            0,
            None,
        ),
        ("false | cat; echo hi", 0, None),
        ("test ! -e /motor-tools/pipestatus.sh", 0, None),
    ] {
        let (request, bytes) = f.run(command);
        f.submit(&runner, &request, &bytes);
        let terminal = terminal(&runner, request.job_id).await;
        let output = job_output(&runner, request.job_id);
        assert_eq!(
            terminal.outcome,
            Outcome::Exit { code },
            "{command}: {output}"
        );
        assert_eq!(terminal.pipestatus, pipestatus, "{command}: {output}");
    }
    base_done(&runner).await;
}
