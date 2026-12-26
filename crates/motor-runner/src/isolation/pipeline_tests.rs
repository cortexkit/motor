//! Runs the real unit shells on this host with `/motor-output` and `/motor-tools`
//! pointed at directories, once with the pipeline recorder and once without.
use super::super::pipeline::RUN_COMMAND;
use super::*;
use motor_winagent::pipestatus::{blank, RECORDER_FILE, RECORD_FILE};

struct Unit {
    f: Fixture,
    sandbox: Sandbox,
}

struct Ended {
    code: Option<i32>,
    stdout: String,
    /// In sorted order: the parts of a pipeline run at once, so `set -x` may
    /// print their lines in either order.
    stderr: Vec<String>,
    /// What the unit shell's own environment held.
    wrapper: String,
    record: Vec<u8>,
}

impl Unit {
    fn new() -> Self {
        let f = Fixture::new();
        let sandbox = f.command_sandbox();
        for directory in ["output", "tools"] {
            fs::create_dir_all(sandbox.runtime.0.join(directory)).unwrap();
        }
        // The unit shell itself runs `sccache` after the command.
        crate::test_helpers::write_test_executable(
            &sandbox.runtime.0.join("tools/sccache"),
            b"#!/bin/bash\necho \"${BASH_ENV-unset}\"\n",
        )
        .unwrap();
        let mut unit = Self { f, sandbox };
        unit.with_sccache(true);
        unit
    }

    /// A unit with an sccache socket runs `sccache` once more for its statistics.
    /// This host has no forwarder to start, which the unit shell ignores.
    fn with_sccache(&mut self, sccache: bool) {
        self.sandbox.cache_forwarders = sccache
            .then(|| transport::Forwarder::new(crate::remote_cache::gateway::Tool::Sccache, 4301))
            .into_iter()
            .collect();
    }

    fn recording(mut self) -> Self {
        self.sandbox = self.sandbox.recording_pipestatus();
        assert!(self.sandbox.pipestatus);
        // The record's path is the one inside the job; this host has none.
        let recorder = self.path("tools").join(RECORDER_FILE);
        let text = fs::read_to_string(&recorder).unwrap();
        assert!(text.contains("1<>\"/motor-output/pipestatus\""), "{text}");
        fs::write(recorder, self.on_this_host(&text)).unwrap();
        self
    }

    fn path(&self, name: &str) -> PathBuf {
        self.sandbox.runtime.0.join(name)
    }

    fn on_this_host(&self, text: &str) -> String {
        text.replace("/motor-output", self.path("output").to_str().unwrap())
            .replace("/motor-tools", self.path("tools").to_str().unwrap())
    }

    fn arguments(&self, command: &str) -> Vec<String> {
        self.sandbox
            .command(command, &self.f.workspace, &[], true, &[], 2)
            .unwrap()
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect()
    }

    fn run(&self, command: &str) -> Ended {
        let arguments = self.arguments(command);
        let shell = self.on_this_host(&arguments[arguments.len() - 3]);
        let output = self.path("output");
        for name in ["stdout", "stderr", "exit", "cache-stats"] {
            fs::write(output.join(name), "").unwrap();
        }
        fs::write(output.join(RECORD_FILE), blank()).unwrap();
        let mut child = Command::new("/bin/bash")
            .args(["-c", &shell, USER, command])
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("tools").display()),
            )
            .env_remove("BASH_ENV")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"x").unwrap();
        let code = child.wait().unwrap().code();
        let read = |name: &str| fs::read_to_string(output.join(name)).unwrap();
        assert_eq!(read("exit").trim(), code.unwrap().to_string(), "{command}");
        let mut stderr: Vec<_> = read("stderr").lines().map(str::to_owned).collect();
        stderr.sort();
        Ended {
            code,
            stdout: read("stdout"),
            stderr,
            wrapper: read("cache-stats").trim().into(),
            record: fs::read(output.join(RECORD_FILE)).unwrap(),
        }
    }
}

#[test]
fn recorded_pipelines_keep_output_and_exit_code_and_only_the_command_sees_the_recorder() {
    let plain = Unit::new();
    let recorded = Unit::new().recording();
    for (command, code, expected) in [
        ("false | cat", 0, Some(vec![1, 0])),
        ("(exit 4) | (exit 5) | cat", 0, Some(vec![4, 5, 0])),
        ("set -x; false | cat", 0, Some(vec![1, 0])),
        ("set -o pipefail; false | cat", 1, Some(vec![1, 0])),
        ("set -e; set -o noclobber; false | cat", 0, Some(vec![1, 0])),
        ("no-such-tool | cat", 0, Some(vec![127, 0])),
        (
            "printf out; printf err >&2; false | (exit 9)",
            9,
            Some(vec![1, 9]),
        ),
        ("echo \"[${BASH_ENV-unset}]\" | cat", 0, Some(vec![0, 0])),
        ("false | cat; echo hi", 0, None),
        ("false | cat; exec true", 0, None),
        ("trap 'echo own' EXIT; false | cat", 0, None),
        ("exit 7", 7, None),
    ] {
        let before = plain.run(command);
        let after = recorded.run(command);
        assert_eq!(before.code, Some(code), "{command}");
        assert_eq!(after.code, before.code, "{command}");
        assert_eq!(after.stdout, before.stdout, "{command}");
        assert_eq!(after.stderr, before.stderr, "{command}");
        assert_eq!(before.wrapper, "unset", "{command}");
        assert_eq!(after.wrapper, "unset", "{command}");
        assert_eq!(before.record, blank(), "{command}");
        assert_eq!(pipestatus::parse(&after.record), expected, "{command}");
    }
}

#[test]
fn the_recorder_reaches_a_unit_through_its_shell_and_read_only_tools_alone() {
    use std::os::unix::fs::PermissionsExt;
    // With and without compile-cache statistics, and with and without a setup
    // warning already in stderr, the shell runs the command exactly once.
    let mut unit = Unit::new();
    for cached in [true, false] {
        for warnings in ["", "a setup warning\n"] {
            unit.with_sccache(cached);
            fs::write(unit.path("output").join("stderr"), warnings).unwrap();
            unit.sandbox.pipestatus = false;
            let plain = unit.arguments("false | cat");
            unit.sandbox.pipestatus = true;
            let recorded = unit.arguments("false | cat");
            let shell = plain.len() - 3;
            let mut expected = plain.clone();
            assert_eq!(expected[shell].matches(RUN_COMMAND).count(), 1);
            expected[shell] = expected[shell].replace(
                RUN_COMMAND,
                &format!("BASH_ENV=/motor-tools/{RECORDER_FILE} {RUN_COMMAND}"),
            );
            assert_eq!(recorded, expected);
            assert!(!plain.iter().any(|arg| arg.contains("BASH_ENV")));
        }
    }

    let unit = Unit::new().recording();
    let tools = bind(&unit.path("tools"), Path::new("/motor-tools")).unwrap();
    assert_eq!(unit.sandbox.read_only, [tools]);
    assert!(unit.sandbox.read_write.is_empty());
    let recorder = unit.path("tools").join(RECORDER_FILE);
    assert_eq!(
        fs::metadata(recorder).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let record = unit.path("output").join(RECORD_FILE);
    assert_eq!(fs::read(record).unwrap(), blank());
    // A tool mount that is already there is not repeated.
    let sandbox = unit.sandbox.recording_pipestatus();
    assert_eq!(sandbox.read_only.len(), 1);
}

#[test]
fn a_job_runs_unrecorded_when_the_recorder_cannot_be_prepared() {
    let mut sandbox = Fixture::new().command_sandbox();
    // No output directory was prepared, so the record cannot be written.
    sandbox = sandbox.recording_pipestatus();
    assert!(!sandbox.pipestatus);
    assert!(sandbox.read_only.is_empty());
}
