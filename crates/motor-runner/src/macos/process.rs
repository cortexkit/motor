use super::{fs::Dir, Control};
use crate::storage::invalid;
use std::{
    io::{self, Read, Seek},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, ExitStatus, Stdio},
    time::Duration,
};

/// The command could not start or exited unsuccessfully. Cancellation, the setup
/// deadline and trouble with the log file are reported as other errors.
#[derive(Debug)]
struct CommandFailure(String);
impl std::fmt::Display for CommandFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}
impl std::error::Error for CommandFailure {}
fn command_failure(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, CommandFailure(message))
}
pub(super) fn is_command_failure(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<CommandFailure>())
}

/// A process group's lifetime ends even when its leader exits before descendants.
struct Group(std::process::Child);
impl Drop for Group {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-(self.0.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}
fn wait(group: &mut Group, control: &Control) -> io::Result<ExitStatus> {
    loop {
        control.check()?;
        if let Some(status) = group.0.try_wait()? {
            return Ok(status);
        }
        std::thread::park_timeout(Duration::from_millis(10));
    }
}
#[cfg(test)]
pub(super) fn wait_after_ready(
    cmd: &mut Command,
    ready: impl FnOnce() -> io::Result<Control>,
) -> io::Result<()> {
    cmd.process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut group = Group(cmd.spawn()?);
    let control = ready()?;
    wait(&mut group, &control).map(|_| ())
}
pub(super) fn run(cmd: &mut Command, logs: &Path, control: &Control) -> io::Result<()> {
    output(cmd, logs, control).map(|_| ())
}
/// Runs a command whose standard output is data rather than a log, such as a
/// JSON document. Standard output goes to its own file and is returned whole,
/// up to `limit` bytes; standard error is kept only for the failure message.
/// Both files live in `logs` and are removed before returning.
pub(super) fn data_output(
    cmd: &mut Command,
    logs: &Path,
    control: &Control,
    limit: u64,
) -> io::Result<Vec<u8>> {
    control.check()?;
    let dir = Dir::open(logs, false)?;
    let id = uuid::Uuid::now_v7();
    let data_name = format!("process-{id}.out");
    let log_name = format!("process-{id}.log");
    let mut data = dir.file(data_name.as_ref(), true)?;
    let result = (|| {
        let mut log = dir.file(log_name.as_ref(), true)?;
        let result = (|| {
            cmd.process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::from(data.try_clone()?))
                .stderr(Stdio::from(log.try_clone()?));
            let mut group = Group(cmd.spawn()?);
            let status = wait(&mut group, control)?;
            if !status.success() {
                log.rewind()?;
                let mut output = String::new();
                (&mut log).take(65536).read_to_string(&mut output)?;
                return Err(invalid(format!(
                    "dependency preparation failed ({status}): {output}"
                )));
            }
            data.rewind()?;
            let mut output = Vec::new();
            (&mut data).take(limit + 1).read_to_end(&mut output)?;
            if output.len() as u64 > limit {
                return Err(invalid(format!(
                    "dependency preparation output exceeds {limit} bytes"
                )));
            }
            Ok(output)
        })();
        dir.remove(log_name.as_ref())?;
        result
    })();
    dir.remove(data_name.as_ref())?;
    result
}
pub(super) fn output(cmd: &mut Command, logs: &Path, control: &Control) -> io::Result<String> {
    control.check()?;
    let dir = Dir::open(logs, false)?;
    let name = format!("process-{}.log", uuid::Uuid::now_v7());
    let mut log = dir.file(name.as_ref(), true)?;
    cmd.process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log.try_clone()?));
    let result = (|| {
        let mut group = Group(cmd.spawn().map_err(|error| {
            command_failure(format!("dependency preparation could not start: {error}"))
        })?);
        let status = wait(&mut group, control)?;
        log.rewind()?;
        let mut output = Vec::new();
        log.take(65536).read_to_end(&mut output)?;
        // The size limit can split a character, and tools may print any bytes.
        let output = String::from_utf8_lossy(&output).into_owned();
        if status.success() {
            return Ok(output);
        }
        Err(command_failure(format!(
            "dependency preparation failed ({status}): {output}"
        )))
    })();
    dir.remove(name.as_ref())?;
    result
}
