//! What a person or head did to a job of this computer with `ck motor first`
//! and `ck motor cancel --any`. Callers are told; nothing decides on it.
use super::{Job, Storage};
use motor_protocol::Uuid;
use std::{io, sync::Arc};

#[cfg(test)]
mod tests;

impl Job {
    /// The repository and platform of the job's lease request. The broker takes
    /// the waiting jobs that share both for one project. `None` until the job has
    /// asked for a server.
    pub(crate) fn queue_project(&self) -> Option<(&str, &str)> {
        let lease = self.hosted_route_ref()?.lease_request.as_ref()?;
        Some((&lease.repo_hash, &lease.platform))
    }
}

impl Storage {
    /// A project has one first job: the broker drops the mark of an earlier one.
    pub(crate) fn mark_went_first(&self, id: Uuid) -> io::Result<()> {
        self.update(|state| {
            let Some(marked) = state.jobs.get(&id).cloned() else {
                return;
            };
            for (other, job) in &mut state.jobs {
                let replaced = job.went_first
                    && marked.queue_project().is_some()
                    && job.queue_project() == marked.queue_project();
                if *other == id {
                    Arc::make_mut(job).went_first = true;
                } else if replaced {
                    Arc::make_mut(job).went_first = false;
                }
            }
        })
    }

    /// Remembers that the cancel about to be sent comes from someone else than
    /// the job's caller. A cancel already under way keeps its own author.
    pub(crate) fn mark_ended_by_other(&self, id: Uuid) -> io::Result<()> {
        self.update(|state| {
            if let Some(job) = state.jobs.get_mut(&id) {
                if job.is_open() && !job.pending_cancel {
                    Arc::make_mut(job).ended_by_other = true;
                }
            }
        })
    }

    /// The folder name of the job's repository and when its command started,
    /// from the job's history metadata.
    pub(crate) fn project_and_start(&self, id: Uuid) -> (Option<String>, Option<u64>) {
        self.history.lock().unwrap().project_and_start(id)
    }
}
