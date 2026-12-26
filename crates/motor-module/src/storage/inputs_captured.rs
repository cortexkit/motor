//! When ck-motor finished copying a job's inputs from the caller's folder.
use super::{Job, Storage};
use motor_protocol::Uuid;
use serde::{Deserialize, Serialize};
use std::{io, sync::Arc};

#[cfg(test)]
mod tests;

/// Stored only once the copy is complete, so its presence means the caller may
/// edit the checkout and its siblings, or remove a linked worktree. A job
/// without it may still be copying, may have failed to copy, or may come from
/// a version that did not record it. It is shown to callers, and a job that has it
/// never reads the folder again after a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InputsCaptured {
    pub at_ms: u64,
    /// Whether the submission asked for progress. An attach request cannot say
    /// so itself, and the saved request is dropped once the job starts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub progress: bool,
}

impl Job {
    /// Whether an outcome is already stored, so nobody waits for this job.
    pub(crate) fn has_outcome(&self) -> bool {
        self.local_terminal.is_some()
            || self.remote_terminal.is_some()
            || self
                .hosted
                .as_ref()
                .is_some_and(|route| route.terminal.is_some())
    }
}

impl Storage {
    /// Saves the finished copy. The copy and its time share one write: a time
    /// that outlived the copy after a crash would tell the caller that a folder
    /// is free while ck-motor has nothing to run from. `captured` is absent
    /// when the caller must still keep the folder.
    pub(crate) fn save_snapshot(
        &self,
        id: Uuid,
        capture: serde_json::Value,
        captured: Option<InputsCaptured>,
    ) -> io::Result<()> {
        self.update_when(
            |state| {
                state
                    .jobs
                    .get(&id)
                    .is_some_and(|job| job.resume.is_some() || captured.is_some())
            },
            |state| {
                let job = Arc::make_mut(state.jobs.get_mut(&id).unwrap());
                if let Some(resume) = job.resume.as_mut() {
                    resume["capture"] = capture;
                }
                job.inputs_captured = captured;
            },
        )
    }

    /// Forgets an earlier copy before the folder is read again.
    pub(crate) fn clear_inputs_captured(&self, id: Uuid) -> io::Result<()> {
        self.update_when(
            |state| {
                state
                    .jobs
                    .get(&id)
                    .is_some_and(|job| job.inputs_captured.is_some())
            },
            |state| {
                Arc::make_mut(state.jobs.get_mut(&id).unwrap()).inputs_captured = None;
            },
        )
    }

    pub(crate) fn inputs_captured(&self, id: Uuid) -> Option<InputsCaptured> {
        self.state.lock().unwrap().jobs.get(&id)?.inputs_captured
    }
}
