use std::{
    io,
    path::Path,
    process::{Command, Output},
    time::Duration,
};

pub(crate) use crate::job_memory_budget::{JobMemoryBudget, NO_JOB_MEMORY_BUDGET};

/// systemd-run properties for every job unit. PID 1 starts these system
/// services, independently of the user manager's protected runner processes.
/// OOMPolicy also stops surviving job descendants.
pub(crate) const JOB_MEMORY_PROPERTIES: [&str; 3] = [
    "--property=Slice=motor-jobs.slice",
    "--property=OOMScoreAdjust=900",
    "--property=OOMPolicy=kill",
];

/// `path` as one entry of a list that `systemd-run` splits at spaces and colons,
/// such as `BindPaths=`. A backslash there stands for the character after it;
/// codes such as `\\x20` are not understood, and `%` has no special meaning.
pub(crate) fn path_word(path: &Path) -> io::Result<String> {
    let path = plain_path(path)?;
    // systemd reads the first three differently in `BindPaths=` and
    // `TemporaryFileSystem=`, so no spelling works in both. A bind with an
    // apostrophe can't start under systemd 257, which the job image has: systemd
    // hands it to its own helper program unescaped ("Failed to deserialize").
    if let Some(refused) = path.chars().find(|c| matches!(c, ':' | '"' | '\\' | '\'')) {
        return Err(io::Error::other(format!(
            "a job can't run in {path}: rename the folder so that its path has no {refused}"
        )));
    }
    let mut word = String::with_capacity(path.len());
    for character in path.chars() {
        if character.is_ascii() && !character.is_ascii_alphanumeric() && !"/._-".contains(character)
        {
            word.push('\\');
        }
        word.push(character);
    }
    Ok(word)
}

/// A bind of `source` at `destination`, as one entry of such a list.
pub(crate) fn path_bind(source: &Path, destination: &Path) -> io::Result<String> {
    Ok(format!(
        "{}:{}",
        path_word(source)?,
        path_word(destination)?
    ))
}

/// `path` for a setting that takes a single path, such as `WorkingDirectory=`.
/// `systemd-run` passes it on as it stands.
pub(crate) fn plain_path(path: &Path) -> io::Result<&str> {
    let path = path
        .to_str()
        .ok_or_else(|| io::Error::other("a job's folder has a name that isn't UTF-8"))?;
    if !Path::new(path).is_absolute() || path.contains(char::is_control) {
        return Err(io::Error::other(format!(
            "a job can't run in {path:?}: not an absolute path without control characters"
        )));
    }
    Ok(path)
}

/// Read the shared jobs slice's limits. Refuses rather than letting systemd
/// synthesize an uncapped implicit slice when an operator has not yet
/// installed the shared memory policy.
pub(crate) fn read_job_memory_budget() -> io::Result<JobMemoryBudget> {
    let output = systemctl(
        &[
            "show",
            "--property=MemoryHigh,MemoryMax",
            "motor-jobs.slice",
        ],
        false,
    )?;
    job_memory_budget(&output).ok_or_else(|| io::Error::other("motor-jobs.slice has no finite shared memory budget; install the runner system units before admitting jobs"))
}

/// The jobs slice's limits from a `systemctl show` reply, or `None` when the
/// slice has no finite `MemoryMax` greater than its `MemoryHigh`. `None` means
/// jobs must not run: systemd would otherwise give them an uncapped slice.
pub(crate) fn job_memory_budget(output: &Output) -> Option<JobMemoryBudget> {
    let text = String::from_utf8_lossy(&output.stdout);
    let number = |key| {
        text.lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|n| n.parse::<u64>().ok())
    };
    output
        .status
        .success()
        .then(|| number("MemoryHigh=").zip(number("MemoryMax=")))
        .flatten()
        .filter(|(high, max)| *high > 0 && high < max && *max < u64::MAX)
        .map(|(_, max)| JobMemoryBudget { max })
}

#[cfg(test)]
pub(crate) type CommandHook = std::sync::Arc<dyn Fn(&[&str]) -> io::Result<Output> + Send + Sync>;

#[cfg(test)]
type ProcessHook = Box<dyn Fn(&mut Command) -> io::Result<Output>>;

#[cfg(test)]
thread_local! {
    static PROCESS_HOOK: std::cell::RefCell<Option<ProcessHook>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn output(command: &mut Command) -> io::Result<Output> {
    #[cfg(test)]
    if let Some(result) = PROCESS_HOOK.with(|hook| hook.borrow().as_ref().map(|run| run(command))) {
        return result;
    }
    crate::setup_control::output(command)
}

#[cfg(test)]
pub(crate) fn with_process_hook<T>(run: ProcessHook, test: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PROCESS_HOOK.with(|hook| *hook.borrow_mut() = None);
        }
    }
    PROCESS_HOOK.with(|hook| {
        assert!(hook.borrow().is_none());
        *hook.borrow_mut() = Some(run);
    });
    let _reset = Reset;
    test()
}

pub(crate) fn systemctl(args: &[&str], privileged: bool) -> io::Result<Output> {
    // Only known read-only verbs bypass sudo; new state-changing verbs remain
    // privileged until they are explicitly classified.
    let query = args.first().is_some_and(|verb| {
        matches!(
            *verb,
            "show"
                | "is-active"
                | "is-failed"
                | "list-units"
                | "list-unit-files"
                | "status"
                | "cat"
                | "help"
                | "list-jobs"
                | "show-environment"
                | "list-dependencies"
                | "is-enabled"
                | "get-default"
                | "is-system-running"
        )
    });
    let mut command = if privileged && !query {
        crate::privilege::command("/usr/bin/systemctl")
    } else {
        Command::new("/usr/bin/systemctl")
    };
    output(command.args(args))
}

pub(crate) fn private_pids_capability(version: &str, boat_profile: bool) -> io::Result<bool> {
    let major = version
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|n| n.parse::<u32>().ok())
        .ok_or_else(|| io::Error::other("cannot determine systemd manager version"))?;
    if major < 257 && !boat_profile {
        return Err(io::Error::other("systemd >=257 is required for PrivatePIDs; only an explicitly configured single-tenant --boat-profile may run without it"));
    }
    // Boat always uses the runner init, including on newer managers, so its
    // namespace and project-quota ioctl filter runs before any job code.
    Ok(major >= 257 && !boat_profile)
}

/// Whether the manager behind a `systemctl show --property=Version` reply can
/// give job units `PrivatePIDs`.
#[cfg(target_os = "linux")]
pub(crate) fn manager_private_pids(output: &Output, boat_profile: bool) -> io::Result<bool> {
    if !output.status.success() {
        return Err(io::Error::other(
            "cannot query systemd manager capabilities",
        ));
    }
    let enabled = private_pids_capability(&String::from_utf8_lossy(&output.stdout), boat_profile)?;
    if !enabled {
        tracing::info!("Boat profile: jobs use the runner's PID namespace bootstrap and quota-attribute filter");
    }
    Ok(enabled)
}

pub(crate) fn provider_names(
    manager: &str,
    inherited: impl Iterator<Item = String>,
) -> io::Result<Vec<String>> {
    let mut names = std::collections::BTreeSet::from([
        "ASCII_TOKEN".to_owned(),
        "BOAT_ID".to_owned(),
        "BOAT_CURRENT_ID_FILE".to_owned(),
    ]);
    for name in manager
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_owned()))
        .chain(inherited)
    {
        if name == "ASCII_TOKEN" || name.starts_with("BOAT_") {
            if !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(io::Error::other(
                    "invalid provider environment variable name",
                ));
            }
            names.insert(name);
        }
    }
    Ok(names.into_iter().collect())
}

#[cfg(target_os = "linux")]
pub(crate) fn provider_environment_names() -> io::Result<Vec<String>> {
    let result = systemctl(&["show-environment"], false)?;
    if !result.status.success() {
        return Err(io::Error::other(
            "cannot inspect system manager environment names",
        ));
    }
    provider_names(
        &String::from_utf8_lossy(&result.stdout),
        std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()),
    )
}

#[test]
fn boat_provider_environment_names_include_unknown_prefixes_without_values() {
    let names = provider_names(
        "BOAT_FUTURE=never-echo\nOTHER=ignored\nASCII_TOKEN=never-echo",
        ["BOAT_SHELL".to_owned()].into_iter(),
    )
    .unwrap();
    assert_eq!(
        names,
        [
            "ASCII_TOKEN",
            "BOAT_CURRENT_ID_FILE",
            "BOAT_FUTURE",
            "BOAT_ID",
            "BOAT_SHELL"
        ]
    );
}

#[test]
fn boat_pid_compatibility_is_explicit_and_version_checked() {
    assert!(private_pids_capability("255.4-1ubuntu8.16", false).is_err());
    assert!(!private_pids_capability("255.4-1ubuntu8.16", true).unwrap());
    assert!(!private_pids_capability("257.9", true).unwrap());
    assert!(private_pids_capability("259.5", false).unwrap());
    assert!(private_pids_capability("unknown", true).is_err());
}

pub(crate) struct PollBackoff {
    delay: Duration,
    maximum: Duration,
    fast_polls: u32,
}

impl PollBackoff {
    pub(crate) fn activation() -> Self {
        Self {
            delay: Duration::from_millis(10),
            maximum: Duration::from_millis(200),
            // Preserve the first 50 ms of launch polling for normal starts.
            fast_polls: 5,
        }
    }

    pub(crate) fn monitoring() -> Self {
        Self {
            delay: Duration::from_millis(50),
            maximum: Duration::from_secs(1),
            fast_polls: 0,
        }
    }

    pub(crate) fn next_delay(&mut self) -> Duration {
        let delay = self.delay;
        if self.fast_polls > 0 {
            self.fast_polls -= 1;
        } else {
            self.delay = (self.delay * 2).min(self.maximum);
        }
        delay
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn wait_until_active(
    unit: &str,
    mut expired: impl FnMut() -> io::Result<bool>,
    mut wait: impl FnMut(Duration),
) -> io::Result<bool> {
    let mut polling = PollBackoff::activation();
    loop {
        if expired()? {
            return Ok(false);
        }
        if systemctl(&["is-active", "--quiet", unit], true)?
            .status
            .success()
        {
            // The launcher may have died while systemctl was running. The
            // service is still behind its stdin gate and must be discarded.
            return Ok(!expired()?);
        }
        wait(polling.next_delay());
    }
}

pub(crate) fn failed_job_units(
    pattern: &str,
    run: impl Fn(&[&str]) -> io::Result<Output>,
) -> io::Result<u64> {
    let output = run(&[
        "list-units",
        "--type=service",
        "--state=failed",
        "--no-legend",
        "--plain",
        "--no-pager",
        pattern,
    ])?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "list failed {pattern} units: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    let prefix = pattern
        .strip_suffix('*')
        .ok_or_else(|| io::Error::other("invalid unit pattern"))?;
    Ok(text
        .lines()
        .filter(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|unit| unit.starts_with(prefix) && unit.ends_with(".service"))
        })
        .count() as u64)
}

pub(crate) fn alive(unit: &str, run: impl Fn(&[&str]) -> io::Result<Output>) -> io::Result<bool> {
    let output = run(&[
        "show",
        "--property=LoadState",
        "--property=ActiveState",
        unit,
    ])?;
    let text = String::from_utf8_lossy(&output.stdout);
    if text.lines().any(|line| {
        matches!(
            line,
            "LoadState=not-found" | "ActiveState=inactive" | "ActiveState=failed"
        )
    }) {
        return Ok(false);
    }
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "inspect {unit}: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    if text.lines().any(|line| {
        matches!(
            line,
            "ActiveState=active" | "ActiveState=activating" | "ActiveState=deactivating"
        )
    }) {
        Ok(true)
    } else {
        Err(io::Error::other(format!(
            "inspect {unit}: missing unit state"
        )))
    }
}

pub(crate) fn oom_killed(
    unit: &str,
    run: impl Fn(&[&str]) -> io::Result<Output>,
) -> io::Result<bool> {
    let output = run(&["show", "--property=Result", unit])?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "inspect {unit} result: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let result = std::str::from_utf8(&output.stdout)
        .map_err(io::Error::other)?
        .lines()
        .find_map(|line| line.strip_prefix("Result="))
        .ok_or_else(|| io::Error::other(format!("inspect {unit}: missing result")))?;
    Ok(result == "oom-kill")
}

pub(crate) fn exit_status(
    unit: &str,
    run: impl Fn(&[&str]) -> io::Result<Output>,
) -> io::Result<std::process::ExitStatus> {
    use std::os::unix::process::ExitStatusExt;
    let output = run(&[
        "show",
        "--property=ExecMainCode",
        "--property=ExecMainStatus",
        unit,
    ])?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "inspect {unit} exit status: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    let property = |name: &str| -> io::Result<i32> {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .ok_or_else(|| io::Error::other(format!("inspect {unit}: missing {name}")))?
            .parse()
            .map_err(io::Error::other)
    };
    let code = property("ExecMainCode=")?;
    let status = property("ExecMainStatus=")?;
    // ExecMainCode uses waitid's CLD_* values, not a shell's 128+signal code.
    // Zero is systemd's default for a unit with no retained main-process status.
    let raw = match code {
        libc::CLD_EXITED if (0..=255).contains(&status) => status << 8,
        libc::CLD_KILLED if (1..=127).contains(&status) => status,
        libc::CLD_DUMPED if (1..=127).contains(&status) => status | 0x80,
        _ => {
            return Err(io::Error::other(format!(
                "inspect {unit}: no valid retained exit status (ExecMainCode={code}, ExecMainStatus={status})"
            )));
        }
    };
    Ok(std::process::ExitStatus::from_raw(raw))
}

pub(crate) fn signal(
    unit: &str,
    hard: bool,
    run: impl Fn(&[&str]) -> io::Result<Output>,
) -> io::Result<()> {
    for args in [
        Some(vec!["stop", "--no-block", unit]),
        hard.then(|| vec!["kill", "--kill-whom=all", "--signal=KILL", unit]),
    ]
    .into_iter()
    .flatten()
    {
        let output = run(&args)?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "signal {unit}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "systemd_tests.rs"]
mod tests;
