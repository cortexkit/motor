//! A forced power-off can leave the log at its earlier length, even when
//! the last messages were flushed. Reserve one line at startup so reporting
//! a failed cleanup does not depend on extending the file during shutdown.
use std::io::{self, Seek, SeekFrom, Write};

#[derive(Clone, Copy, Debug)]
pub enum Step {
    ReturnFiles,
    CollectChanges,
    OpenVolume,
    LockVolume,
    DismountVolume,
}

pub struct Slot(u64);

const WIDTH: usize = 96;

impl Slot {
    pub fn reserve(file: &mut (impl Write + Seek)) -> io::Result<Self> {
        let offset = file.stream_position()?;
        writeln!(file, "{:<WIDTH$}", "cleanup_failure=not_recorded")?;
        Ok(Self(offset))
    }

    pub fn record(
        &self,
        file: &mut (impl Write + Seek),
        step: Step,
        error: &io::Error,
    ) -> io::Result<()> {
        // A message can quote a job path. Keep only the operation and codes.
        let line = format!(
            "cleanup_failure={step:?} kind={:?} os={:?}",
            error.kind(),
            error.raw_os_error(),
        );
        if line.len() > WIDTH {
            return Err(io::Error::other("cleanup record exceeds its reserved line"));
        }
        file.seek(SeekFrom::Start(self.0))?;
        let written = write!(file, "{line:<WIDTH$}");
        file.seek(SeekFrom::End(0))?;
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn failure_is_in_the_original_log_extent_without_changing_later_messages() {
        for step in [
            Step::ReturnFiles,
            Step::CollectChanges,
            Step::OpenVolume,
            Step::LockVolume,
            Step::DismountVolume,
        ] {
            let mut file = Cursor::new(Vec::new());
            writeln!(file, "agent identity").unwrap();
            let slot = Slot::reserve(&mut file).unwrap();
            let durable = file.get_ref().len();
            writeln!(file, "command started").unwrap();
            slot.record(&mut file, step, &io::Error::from_raw_os_error(5))
                .unwrap();
            writeln!(file, "session ended").unwrap();
            let log = String::from_utf8(file.into_inner()).unwrap();
            assert!(log.starts_with(&format!("agent identity\ncleanup_failure={step:?} ")));
            assert!(log[..durable].trim_end().ends_with("os=Some(5)"));
            assert_eq!(&log[durable..], "command started\nsession ended\n");
        }
    }

    #[test]
    fn error_messages_and_filenames_are_not_copied_into_the_record() {
        let mut file = Cursor::new(Vec::new());
        let slot = Slot::reserve(&mut file).unwrap();
        let error = io::Error::other("private-file.txt");
        slot.record(&mut file, Step::CollectChanges, &error)
            .unwrap();
        assert_eq!(
            String::from_utf8(file.into_inner()).unwrap().trim_end(),
            "cleanup_failure=CollectChanges kind=Other os=None"
        );
    }
}
