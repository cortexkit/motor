//! Carries the exit code of each part of a command's pipeline from the job to its
//! terminal record.
//!
//! The job could have forged the codes, like its own output. They are copied into
//! the record and read by nothing else.
use super::*;

impl Runner {
    /// Keep `codes` until the job's terminal record is saved.
    pub(super) fn report_pipestatus(&self, id: Uuid, codes: Option<Vec<i32>>) {
        let mut inner = self.core.inner.lock().unwrap();
        // A late observer must not leave an entry that nothing removes.
        let unfinished = inner
            .jobs
            .get(&id)
            .is_some_and(|job| job.terminal.is_none());
        if let Some(codes) = codes.filter(|_| unfinished) {
            inner.pipestatuses.insert(id, codes);
        }
    }

    /// Read the record an ended Linux unit left in its output directory.
    pub(super) fn report_unit_pipestatus(&self, id: Uuid, directory: &Path) {
        let record = directory.join(motor_winagent::pipestatus::RECORD_FILE);
        match crate::filesystem::read_nofollow(&record).and_then(motor_winagent::pipestatus::read) {
            Ok(codes) => self.report_pipestatus(id, codes),
            // Cache fills and jobs started by an older runner have no record.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(job_id = %id, %error, "pipeline exit codes unavailable");
            }
        }
    }
}

/// Add the codes to a command that ended by itself. A shell the runner stops
/// still runs its EXIT trap, and then records an earlier pipeline.
pub(super) fn attach(finished: &mut Job, codes: Option<&Vec<i32>>) {
    if finished.kill.is_some() {
        return;
    }
    if let (Some(terminal), Some(codes)) = (&mut finished.terminal, codes) {
        if matches!(
            terminal.outcome,
            Outcome::Exit { .. } | Outcome::WindowsExit { .. }
        ) {
            terminal.pipestatus = Some(codes.clone());
        }
    }
}
