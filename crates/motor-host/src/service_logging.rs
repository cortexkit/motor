//! Windows services retain stderr lines in a current log and one rotated backup.
use std::{
    borrow::Cow,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

#[cfg(windows)]
const MAX_BYTES: usize = 10 * 1024 * 1024;

struct ServiceLog<W> {
    stderr: W,
    path: PathBuf,
    file: Option<File>,
    bytes: u64,
    limit: usize,
}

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

#[cfg(any(windows, test))]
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
