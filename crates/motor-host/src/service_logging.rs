//! Bounded log files for systems without systemd's journal, which limits its own
//! size. A Windows service writes its stderr lines to a current log and one
//! rotated backup. On macOS launchd points stderr at a file, which is kept
//! within a limit here.
#[cfg(any(windows, test))]
use std::{borrow::Cow, fs::OpenOptions};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

#[cfg(any(windows, target_os = "macos"))]
const MAX_BYTES: usize = 10 * 1024 * 1024;

#[cfg(any(windows, test))]
struct ServiceLog<W> {
    stderr: W,
    path: PathBuf,
    file: Option<File>,
    bytes: u64,
    limit: usize,
}

#[cfg(any(windows, test))]
impl<W> ServiceLog<W> {
    fn open(path: PathBuf, stderr: W, limit: usize) -> io::Result<Self> {
        let mut log = Self {
            stderr,
            path,
            file: None,
            bytes: 0,
            limit,
        };
        log.open_current()?;
        Ok(log)
    }

    fn open_current(&mut self) -> io::Result<()> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.bytes = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        // Close before renaming: the current log may otherwise be locked on Windows.
        self.file.take();
        let previous = previous_log(&self.path);
        match fs::remove_file(&previous) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::rename(&self.path, previous)?;
        self.open_current()
    }

    fn append(&mut self, line: &[u8]) -> io::Result<()> {
        if self.file.is_none() {
            self.open_current()?;
        }
        if self.bytes.saturating_add(line.len() as u64) > self.limit as u64 {
            self.rotate()?;
        }
        let file = self.file.as_mut().expect("open log file");
        if let Err(error) = file.write_all(line) {
            // Re-read the length next time in case the failed write was partial.
            self.file.take();
            return Err(error);
        }
        self.bytes += line.len() as u64;
        Ok(())
    }
}

fn previous_log(path: &Path) -> PathBuf {
    path.with_extension("log.1")
}

#[cfg(any(windows, test))]
impl<W: Write> Write for ServiceLog<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // The subscriber supplies one UTF-8 line per write. Keep both copies
        // identical even if a single event exceeds the entire file budget.
        let line = if bytes.len() > self.limit {
            let prefix = &bytes[..self.limit - 1];
            let end = std::str::from_utf8(prefix).map_or_else(|e| e.valid_up_to(), str::len);
            let mut line = prefix[..end].to_vec();
            line.push(b'\n');
            Cow::Owned(line)
        } else {
            Cow::Borrowed(bytes)
        };
        let stderr = self.stderr.write_all(&line);
        self.append(&line)?;
        stderr?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let stderr = self.stderr.flush();
        if let Some(file) = &self.file {
            file.sync_data()?;
        }
        stderr
    }
}

#[cfg(windows)]
pub(super) fn init(
    config: &Path,
    protected: &motor_host::windows_state::Tree,
) -> anyhow::Result<()> {
    use anyhow::Context;

    let path = config.with_file_name("motor-host.log");
    protected.validate_file(&path, false)?;
    protected.validate_file(&previous_log(&path), false)?;
    let writer =
        ServiceLog::open(path, io::stderr(), MAX_BYTES).context("open MotorHost service log")?;
    init_writer(writer)?;
    Ok(())
}

/// A log file that launchd opened as this process's stderr. Renaming it would
/// leave the process writing to the renamed file, which is why newsyslog can't
/// rotate it. At the limit its contents are copied aside and the file is
/// emptied; it is open for appending, so writing goes on at the start.
#[cfg(any(target_os = "macos", all(test, unix)))]
struct CappedLog {
    file: File,
    path: PathBuf,
    limit: u64,
    /// The size at which to copy next; later than `limit` after a failed copy.
    copy_at: u64,
}

#[cfg(any(target_os = "macos", all(test, unix)))]
impl CappedLog {
    fn new(file: File, path: PathBuf, limit: u64) -> Self {
        Self {
            file,
            path,
            limit,
            copy_at: limit,
        }
    }

    /// The log behind stderr, unless stderr is something else, such as the
    /// terminal or a file of the person who runs a single command.
    #[cfg(target_os = "macos")]
    fn stderr() -> Option<Self> {
        use std::os::{
            fd::{AsFd, AsRawFd},
            unix::ffi::OsStrExt,
        };

        let file = File::from(io::stderr().as_fd().try_clone_to_owned().ok()?);
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        // Without this mode, writes after emptying the file would leave a hole
        // of its old size in front of them.
        // SAFETY: both calls only read and set the descriptor's status flags.
        let appending = unsafe {
            let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
            flags >= 0 && libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_APPEND) == 0
        };
        if !appending {
            return None;
        }
        let mut path = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes a C string of at most PATH_MAX bytes.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } != 0 {
            return None;
        }
        let path = std::ffi::CStr::from_bytes_until_nul(&path).ok()?;
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes()));
        (path.file_name()? == "motor-host.log").then(|| Self::new(file, path, MAX_BYTES as u64))
    }

    /// Nothing here may fail a write: the line is already in the log.
    fn keep_within_limit(&mut self) {
        let Ok(length) = self.file.metadata().map(|metadata| metadata.len()) else {
            return;
        };
        if length < self.copy_at {
            return;
        }
        let copied = self.copy_aside();
        if copied.is_err() && length < self.limit.saturating_mul(2) {
            self.copy_at = length.saturating_add(self.limit / 10);
            return;
        }
        if self.file.set_len(0).is_ok() {
            self.copy_at = self.limit;
            if let Err(error) = copied {
                let _ = writeln!(
                    self.file,
                    "[motor-host] WARN log: older lines were dropped because they could not be copied: {error}"
                );
            }
        } else {
            self.copy_at = length.saturating_add(self.limit / 10);
        }
    }

    fn copy_aside(&self) -> io::Result<()> {
        let previous = previous_log(&self.path);
        let partial = previous.with_extension("1.partial");
        let copied = fs::copy(&self.path, &partial).and_then(|_| fs::rename(&partial, &previous));
        if copied.is_err() {
            let _ = fs::remove_file(&partial);
        }
        copied
    }
}

#[cfg(any(target_os = "macos", all(test, unix)))]
impl Write for CappedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.write_all(bytes)?;
        self.keep_within_limit();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Starts logging to stderr, within a limit if launchd points it at our log.
#[cfg(target_os = "macos")]
pub(super) fn init_stderr() -> Result<(), tracing::dispatcher::SetGlobalDefaultError> {
    match CappedLog::stderr() {
        Some(log) => init_writer(log),
        None => motor_protocol::logging::init_stderr("[motor-host]"),
    }
}

#[cfg(any(windows, target_os = "macos", test))]
fn init_writer(
    writer: impl Write + Send + 'static,
) -> Result<(), tracing::dispatcher::SetGlobalDefaultError> {
    motor_protocol::logging::init_with_writer_and_timestamp(
        "[motor-host]",
        writer,
        motor_protocol::logging::utc_timestamp,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use motor_protocol::logging::LineSubscriber;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn tick_log_keeps_the_error_class_without_guest_text() {
        let stderr = Capture::default();
        let _guard =
            tracing::subscriber::set_default(LineSubscriber::new("[motor-host]", stderr.clone()));
        let error = anyhow::Error::new(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "read /private-project/answer.txt",
        ))
        .context("copying the private-project result");
        crate::log_tick_failure(&error);
        let log = String::from_utf8(stderr.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("host_tick_failed"), "{log}");
        assert!(!log.contains("private-project"), "{log}");
        assert!(!log.contains("answer.txt"), "{log}");
        assert!(log.contains("eof"), "{log}");
    }

    #[test]
    fn service_log_initialization_adds_timestamp() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-host-service-log-timestamp");
        let path = scratch.path().join("motor-host.log");
        let stderr = Capture::default();
        let log = ServiceLog::open(path.clone(), stderr.clone(), 1024).unwrap();
        init_writer(log).unwrap();
        tracing::info!(target: "host", "serving");
        let line = fs::read_to_string(path).unwrap();
        assert!(
            line.starts_with("[motor-host] INFO host: serving timestamp="),
            "{line:?}"
        );
        assert!(line.ends_with("Z\n"), "{line:?}");
        assert_eq!(stderr.0.lock().unwrap().as_slice(), line.as_bytes());
    }

    #[test]
    fn service_log_keeps_the_same_tracing_lines_as_stderr_and_rotates_newest() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-host-service-log");
        let path = scratch.path().join("motor-host.log");
        let stderr = Capture::default();
        {
            let log = ServiceLog::open(path.clone(), stderr.clone(), 34).unwrap();
            let _guard = tracing::subscriber::set_default(LineSubscriber::new("[motor-host]", log));
            tracing::info!(target: "host", "oldest");
            tracing::info!(target: "host", "previous");
            tracing::info!(target: "host", "newest");
        }
        assert_eq!(
            stderr.0.lock().unwrap().as_slice(),
            b"[motor-host] INFO host: oldest\n[motor-host] INFO host: previous\n[motor-host] INFO host: newest\n"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            b"[motor-host] INFO host: newest\n"
        );
        assert_eq!(
            fs::read(previous_log(&path)).unwrap(),
            b"[motor-host] INFO host: previous\n"
        );

        let mut restarted = ServiceLog::open(path.clone(), io::sink(), 34).unwrap();
        restarted.write_all(b"restarted\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"restarted\n");
        assert_eq!(
            fs::read(previous_log(&path)).unwrap(),
            b"[motor-host] INFO host: newest\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_log_opened_by_launchd_is_copied_aside_and_emptied_at_its_limit() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-host-capped-log");
        let path = scratch.path().join("motor-host.log");
        let open = || {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap()
        };
        // Another handle of the process, as a panic message uses.
        let mut other = open();
        let mut log = CappedLog::new(open(), path.clone(), 20);
        log.write_all(b"first line\n").unwrap();
        log.write_all(b"second line\n").unwrap();
        assert_eq!(
            fs::read(previous_log(&path)).unwrap(),
            b"first line\nsecond line\n"
        );
        log.write_all(b"third\n").unwrap();
        other.write_all(b"panic\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"third\npanic\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_log_that_cannot_be_copied_goes_on_and_stays_bounded() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-host-uncopied-log");
        let path = scratch.path().join("motor-host.log");
        // A folder in the way of the copy makes it fail.
        fs::create_dir(previous_log(&path).with_extension("1.partial")).unwrap();
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        let mut log = CappedLog::new(file, path.clone(), 100);
        for line in 0..200 {
            log.write_all(format!("line {line}\n").as_bytes()).unwrap();
            assert!(fs::metadata(&path).unwrap().len() < 400);
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("older lines were dropped"), "{text}");
        assert!(text.ends_with("line 199\n"), "{text}");
        assert!(!previous_log(&path).exists());
    }

    #[test]
    fn service_log_caps_an_oversized_line_without_breaking_utf8() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-host-service-log-large");
        let path = scratch.path().join("motor-host.log");
        let limit = 11;
        let mut log = ServiceLog::open(path.clone(), Capture::default(), limit).unwrap();
        log.write_all("☃☃☃☃☃".as_bytes()).unwrap();
        let current = fs::read_to_string(path).unwrap();
        assert_eq!(current, "☃☃☃\n");
        assert_eq!(log.stderr.0.lock().unwrap().as_slice(), current.as_bytes());
    }
}
