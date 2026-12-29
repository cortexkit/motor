//! Windows environment blocks and the job's additional executable search paths.

use std::{collections::BTreeMap, io};

use crate::Command;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn valid_key(key: &str) -> bool {
    let name = key.strip_prefix('=').unwrap_or(key);
    !name.is_empty() && !name.contains(['=', '\0'])
}

/// Parse into owned strings while the returned block is alive. Dropping the block
/// releases its Windows storage on both success and parse errors.
pub fn read_user_environment<B: AsRef<[u16]>>(
    create: impl FnOnce() -> io::Result<B>,
) -> io::Result<BTreeMap<String, String>> {
    let block = create()?;
    parse_block(block.as_ref())
}

pub fn parse_block(block: &[u16]) -> io::Result<BTreeMap<String, String>> {
    if block.len() < 2 || !block.ends_with(&[0, 0]) {
        return Err(invalid(
            "Windows environment block is not double-NUL terminated",
        ));
    }
    let mut env = BTreeMap::new();
    let mut offset = 0;
    while offset < block.len() - 1 {
        let length = block[offset..].iter().position(|c| *c == 0).unwrap();
        if length == 0 {
            if offset == 0 && block.len() == 2 {
                break;
            }
            return Err(invalid("empty entry inside Windows environment block"));
        }
        let entry = String::from_utf16(&block[offset..offset + length])
            .map_err(|_| invalid("Windows environment entry is not valid UTF-16"))?;
        // Windows can include hidden drive-directory entries such as =C:=C:\work.
        let separator = if let Some(hidden) = entry.strip_prefix('=') {
            hidden.find('=').map(|index| index + 1)
        } else {
            entry.find('=')
        }
        .filter(|index| *index > 0)
        .ok_or_else(|| invalid("Windows environment entry has no name/value separator"))?;
        let key = entry[..separator].to_uppercase();
        if !valid_key(&key) {
            return Err(invalid("invalid Windows environment key"));
        }
        if env.insert(key, entry[separator + 1..].into()).is_some() {
            return Err(invalid(
                "duplicate case-insensitive Windows environment key",
            ));
        }
        offset += length + 1;
    }
    Ok(env)
}

pub fn encode_block(env: &BTreeMap<String, String>) -> io::Result<Vec<u16>> {
    let mut entries: Vec<_> = env.iter().collect();
    // CreateProcess expects Unicode ordering, independent of the process locale.
    entries.sort_by(|(a, _), (b, _)| {
        a.to_uppercase()
            .encode_utf16()
            .cmp(b.to_uppercase().encode_utf16())
    });
    let mut block = Vec::new();
    for (key, value) in entries {
        if !valid_key(key) || value.contains('\0') {
            return Err(invalid("invalid Windows environment key or value"));
        }
        block.extend(format!("{key}={value}").encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// Runs the job text with `eval`, which needs no second shell.
const LAUNCH: &str = r#"bash.exe -c 'eval -- "$MOTOR_JOB_COMMAND"'"#;
/// Runs the job text in a shell of its own that records its pipeline. After
/// `eval`, `PIPESTATUS` holds only the status of `eval` itself, so the recorder
/// would see one code. The first shell replaces itself (`exec`), passes on its
/// name for error messages (`$0`), names bash by its full path (`$BASH`) and is
/// itself started without `BASH_ENV`. The one visible difference: `set -x` lines
/// start with `+` instead of the `++` bash prints inside `eval`.
const RECORDED_LAUNCH: &str = r#"bash.exe -c 'BASH_ENV="C:/ProgramData/MotorPipestatus/pipestatus.sh" exec -a "$0" "$BASH" -c "$MOTOR_JOB_COMMAND"'"#;

pub fn bash_launch(
    command: &Command,
    profile: &str,
    base: BTreeMap<String, String>,
    git_bin: &str,
    processors: u32,
    parallelism: u32,
    record_pipestatus: bool,
) -> io::Result<(&'static str, Vec<u16>)> {
    let mut env = command.environment(profile, base, git_bin, processors, parallelism)?;
    env.insert("MOTOR_JOB_COMMAND".into(), command.command.clone());
    Ok((
        if record_pipestatus {
            RECORDED_LAUNCH
        } else {
            LAUNCH
        },
        encode_block(&env)?,
    ))
}

pub fn git_native_bin(mut is_directory: impl FnMut(&str) -> bool) -> io::Result<&'static str> {
    for path in [
        "C:\\Program Files\\Git\\ucrt64\\bin",
        "C:\\Program Files\\Git\\mingw64\\bin",
    ] {
        if is_directory(path) {
            return Ok(path);
        }
    }
    Err(invalid(
        "Git's ucrt64/bin or mingw64/bin directory is missing",
    ))
}

pub fn job_path(base: &str, git_bin: &str) -> String {
    let mut seen = std::collections::BTreeSet::new();
    [
        "C:\\rust\\cargo\\bin",
        "C:\\Program Files\\Git\\cmd",
        git_bin,
        "C:\\Program Files\\Git\\usr\\bin",
        "C:\\Program Files\\PowerShell\\7",
        "C:\\Go\\bin",
    ]
    .into_iter()
    .chain(base.split(';'))
    .filter(|entry| {
        let path = entry.trim().trim_matches('"').replace('/', "\\");
        if path.is_empty() {
            return false;
        }
        // A drive root is not equivalent to a drive-relative path such as C:.
        let key = if path.len() == 3 && path.ends_with(":\\") {
            path.to_uppercase()
        } else {
            path.trim_end_matches('\\').to_uppercase()
        };
        seen.insert(key)
    })
    .collect::<Vec<_>>()
    .join(";")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    fn block(entries: &[&str]) -> Vec<u16> {
        let mut raw = Vec::new();
        for entry in entries {
            raw.extend(entry.encode_utf16());
            raw.push(0);
        }
        if raw.is_empty() {
            raw.push(0);
        }
        raw.push(0);
        raw
    }

    fn launch(command: &str) -> (&'static str, BTreeMap<String, String>) {
        launch_with(command, false)
    }

    fn launch_with(command: &str, record: bool) -> (&'static str, BTreeMap<String, String>) {
        let job = Command {
            command: command.into(),
            cwd: "/m/work".into(),
            workspace: "/m/work".into(),
            source_commit: String::new(),
            env: BTreeMap::from([
                ("motor_job_command".into(), "caller override".into()),
                (crate::pipestatus::REQUEST_ENV.into(), "1".into()),
                ("Cargo_Target_Dir".into(), r"C:\custom-target".into()),
                ("CARGO_BUILD_JOBS".into(), "2".into()),
                ("goToolchain".into(), "auto".into()),
                ("gopath".into(), r"C:\custom-go".into()),
                ("GoModCache".into(), r"C:\custom-go\pkg\mod".into()),
                ("GoMaxProcs".into(), "1".into()),
                ("goProxy".into(), "direct".into()),
            ]),
        };
        let (line, block) = bash_launch(
            &job,
            r"C:\Users\motor-job",
            BTreeMap::from([
                ("Motor_Job_Command".into(), "profile override".into()),
                ("GoCache".into(), r"C:\Users\motor-job\go-build".into()),
                ("GoProxy".into(), "https://proxy.invalid".into()),
                ("Path".into(), r"C:\Users\motor-job\bin".into()),
            ]),
            r"C:\Program Files\Git\mingw64\bin",
            8,
            4,
            record,
        )
        .unwrap();
        (line, parse_block(&block).unwrap())
    }

    #[test]
    fn bash_launch_keeps_job_text_out_of_argv_and_preserves_it_in_the_environment() {
        let command = "cat <<'PY'\nprint(\"$HOME — é🦀\", 'T:\\\\')\nPY\nprintf '%s' \\";
        let (line, env) = launch(command);
        assert_eq!(env["MOTOR_JOB_COMMAND"], command);
        assert_eq!(line, r#"bash.exe -c 'eval -- "$MOTOR_JOB_COMMAND"'"#);
    }

    #[test]
    fn bash_launch_gives_go_the_vm_cache_and_guest_processors() {
        let (_, env) = launch("go version");
        for (key, value) in [
            ("GOTOOLCHAIN", "local"),
            ("GOPROXY", "off"),
            ("GOPATH", r"C:\t\.go"),
            ("GOCACHE", r"C:\t\.go\build"),
            ("GOMODCACHE", r"C:\t\.go\pkg\mod"),
            ("GOMAXPROCS", "8"),
            ("CARGO_TARGET_DIR", r"C:\custom-target"),
            ("CARGO_BUILD_JOBS", "2"),
            ("NEXTEST_TEST_THREADS", "4"),
        ] {
            assert_eq!(env.get(key).map(String::as_str), Some(value), "{key}");
        }
        let mut path = env["PATH"].split(';');
        assert!(path.any(|entry| entry == r"C:\Go\bin"));
        assert!(path.any(|entry| entry == r"C:\Users\motor-job\bin"));
        assert!(!env.contains_key("GOSUMDB"));
        assert!(!env.contains_key("GONOSUMDB"));
    }

    #[cfg(unix)]
    #[test]
    fn bash_launch_preserves_a_quoted_heredoc_and_exit_status() {
        let (line, env) = launch("cat <<'EOF'\nT:\\\\\nEOF\nexit 23");
        let wrapper = line
            .strip_prefix("bash.exe -c '")
            .and_then(|line| line.strip_suffix('\''))
            .unwrap();
        let output = std::process::Command::new("bash")
            .args(["-c", wrapper])
            .env_clear()
            .env("MOTOR_JOB_COMMAND", &env["MOTOR_JOB_COMMAND"])
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"T:\\\\\n");
        assert_eq!(output.status.code(), Some(23));
    }

    #[test]
    fn a_recorded_launch_names_the_recorder_only_on_the_command_line() {
        for record in [false, true] {
            let (line, env) = launch_with("false | cat", record);
            assert_eq!(line.contains("BASH_ENV"), record);
            assert_eq!(env["MOTOR_JOB_COMMAND"], "false | cat");
            for name in ["BASH_ENV", crate::pipestatus::REQUEST_ENV] {
                assert!(!env.contains_key(name), "{name}");
            }
        }
        let recorder = format!(
            r"{}\{}",
            crate::pipestatus::WINDOWS_DIRECTORY,
            crate::pipestatus::RECORDER_FILE
        );
        assert!(RECORDED_LAUNCH.contains(&recorder.replace('\\', "/")));
        // MSYS can collapse backslashes when it parses the command line.
        assert!(!RECORDED_LAUNCH.contains('\\'));
    }

    /// The script checks both launch forms in Git Bash on Windows, so it must
    /// use the text the agent uses.
    #[test]
    fn the_git_bash_check_uses_the_agents_own_text() {
        let script =
            include_str!("../../../script/windows-vm/test_pipestatus.ps1").replace("\r\n", "\n");
        for line in [LAUNCH, RECORDED_LAUNCH] {
            let arguments = line.strip_prefix("bash.exe ").unwrap();
            assert!(script.contains(&format!("\n{arguments}\n")), "{arguments}");
        }
        let recorder = crate::pipestatus::recorder("RECORD_FILE").unwrap();
        assert!(script.contains(&format!("\n{recorder}")), "{recorder}");
    }

    /// The same text through both launch forms, in the shell of this machine.
    #[cfg(unix)]
    #[test]
    fn a_recorded_launch_behaves_like_an_ordinary_one_and_records_the_pipeline() {
        let scratch = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/scratch")
            .join(format!("pipestatus-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let record = scratch.join("record");
        let recorder = scratch.join("recorder");
        for (command, expected) in [
            ("false | cat", Some(vec![1, 0])),
            ("(exit 4) | (exit 5) | cat", Some(vec![4, 5, 0])),
            ("set -x; false | cat", Some(vec![1, 0])),
            ("no-such-tool | cat", Some(vec![127, 0])),
            (
                "cat <<'EOF' | cat\nT:\\\\ \"$HOME\" é\nEOF\nexit 23",
                Some(vec![0, 0]),
            ),
            ("false | cat; echo hi", None),
            ("exec cat /dev/null | cat; exec true", None),
            ("trap 'echo own' EXIT; false | cat", None),
            ("echo \"[${BASH_ENV-unset}]\" | cat; true", None),
        ] {
            std::fs::write(&record, crate::pipestatus::blank()).unwrap();
            std::fs::write(
                &recorder,
                crate::pipestatus::recorder(record.to_str().unwrap()).unwrap(),
            )
            .unwrap();
            let run = |record| {
                let (line, env) = launch_with(command, record);
                let line = line.replace(
                    "C:/ProgramData/MotorPipestatus/pipestatus.sh",
                    recorder.to_str().unwrap(),
                );
                let wrapper = line
                    .strip_prefix("bash.exe -c '")
                    .and_then(|line| line.strip_suffix('\''))
                    .unwrap();
                std::process::Command::new("bash")
                    .args(["-c", wrapper])
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("MOTOR_JOB_COMMAND", &env["MOTOR_JOB_COMMAND"])
                    .output()
                    .unwrap()
            };
            let ordinary = run(false);
            assert_eq!(
                std::fs::read(&record).unwrap(),
                crate::pipestatus::blank(),
                "{command}"
            );
            let recorded = run(true);
            // The parts of a pipeline run at once, so `set -x` may print their
            // lines in either order. Bash starts them with one more `+` inside
            // `eval`.
            let lines = |output: &std::process::Output| {
                let mut lines: Vec<_> = std::str::from_utf8(&output.stderr)
                    .unwrap()
                    .lines()
                    .map(|line| line.trim_start_matches('+').to_owned())
                    .collect();
                lines.sort();
                lines
            };
            assert_eq!(recorded.status, ordinary.status, "{command}");
            assert_eq!(recorded.stdout, ordinary.stdout, "{command}");
            assert_eq!(lines(&recorded), lines(&ordinary), "{command}");
            let codes = crate::pipestatus::read(std::fs::File::open(&record).unwrap()).unwrap();
            assert_eq!(codes, expected, "{command}");
        }
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn block_round_trip_preserves_hidden_entries_unicode_and_equals_in_values() {
        let raw = block(&[
            "=C:=C:\\work",
            "Path=C:\\Windows;C:\\Users\\motor-job\\bin",
            "PATHEXT=.COM;.EXE;.BAT;.CMD",
            "APPDATA=C:\\Users\\motor-job\\AppData\\Roaming",
            "UNICODE=é🦀=value",
        ]);
        let env = parse_block(&raw).unwrap();
        assert_eq!(env["=C:"], "C:\\work");
        assert_eq!(env["UNICODE"], "é🦀=value");
        assert_eq!(env["PATH"], "C:\\Windows;C:\\Users\\motor-job\\bin");
        let encoded = encode_block(&env).unwrap();
        assert!(encoded.ends_with(&[0, 0]));
        assert_eq!(parse_block(&encoded).unwrap(), env);
        assert_eq!(encode_block(&BTreeMap::new()).unwrap(), [0, 0]);
        assert!(parse_block(&[0, 0]).unwrap().is_empty());
    }

    #[test]
    fn malformed_blocks_and_invalid_output_values_are_rejected() {
        for raw in [
            vec![],
            vec![0],
            vec![0, 0, 0],
            block(&["no-separator"]),
            block(&["=no-name"]),
            block(&["==no-name"]),
            block(&["PATH=a", "Path=b"]),
            block(&["A=a", "", "B=b"]),
            vec![b'A' as u16, b'=' as u16, 0xd800, 0, 0],
        ] {
            assert!(parse_block(&raw).is_err(), "accepted {raw:?}");
        }
        for (key, value) in [("", "v"), ("=", "v"), ("BAD=KEY", "v"), ("A", "bad\0value")] {
            assert!(encode_block(&BTreeMap::from([(key.into(), value.into())])).is_err());
        }
    }

    struct FakeBlock {
        raw: Vec<u16>,
        destroyed: Rc<Cell<usize>>,
    }
    impl AsRef<[u16]> for FakeBlock {
        fn as_ref(&self) -> &[u16] {
            &self.raw
        }
    }
    impl Drop for FakeBlock {
        fn drop(&mut self) {
            self.destroyed.set(self.destroyed.get() + 1);
        }
    }

    #[test]
    fn environment_source_failure_propagates_and_owned_blocks_are_always_released() {
        let destroyed = Rc::new(Cell::new(0));
        for (raw, valid) in [(block(&["PATHEXT=.EXE;.CMD"]), true), (vec![1], false)] {
            let result = read_user_environment(|| {
                Ok(FakeBlock {
                    raw,
                    destroyed: destroyed.clone(),
                })
            });
            assert_eq!(result.is_ok(), valid);
        }
        assert_eq!(destroyed.get(), 2);
        let result = read_user_environment::<FakeBlock>(|| Err(io::Error::from_raw_os_error(5)));
        assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
        assert_eq!(destroyed.get(), 2);
    }

    #[test]
    fn managed_paths_win_and_windows_machine_then_user_paths_survive() {
        let path = job_path(
            "c:/RUST/cargo/bin/;C:\\Windows\\System32;C:\\Windows;C:\\Users\\motor-job\\bin;c:/go/bin/;c:\\windows\\system32\\;C:;C:\\;;",
            "C:\\Program Files\\Git\\mingw64\\bin",
        );
        assert_eq!(
            path,
            "C:\\rust\\cargo\\bin;C:\\Program Files\\Git\\cmd;C:\\Program Files\\Git\\mingw64\\bin;C:\\Program Files\\Git\\usr\\bin;C:\\Program Files\\PowerShell\\7;C:\\Go\\bin;C:\\Windows\\System32;C:\\Windows;C:\\Users\\motor-job\\bin;C:;C:\\"
        );
    }

    #[test]
    fn git_native_paths_follow_the_installed_layout_and_missing_tools_fail() {
        let ucrt = "C:\\Program Files\\Git\\ucrt64\\bin";
        let mingw = "C:\\Program Files\\Git\\mingw64\\bin";
        assert_eq!(git_native_bin(|path| path == ucrt).unwrap(), ucrt);
        assert_eq!(git_native_bin(|path| path == mingw).unwrap(), mingw);
        assert_eq!(git_native_bin(|_| true).unwrap(), ucrt);
        assert!(git_native_bin(|_| false).is_err());
    }
}
