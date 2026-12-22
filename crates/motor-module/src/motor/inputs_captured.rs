//! Telling a caller that joins a running submission that its files are copied.
use super::*;

#[cfg(test)]
mod tests;

/// Who reads a hosted job's records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Audience {
    /// The stream of the submission itself, which receives all its progress.
    Submitter,
    /// A later attach. It receives no wait progress, but if it joined while
    /// the files were still being copied it is owed the record that ends that.
    Attached { awaits_copy: bool },
}

impl Motor {
    /// Tells an attaching caller at once that the job's files are copied, and
    /// returns whether it still has to be told. `opted_in` is the caller's own
    /// choice when its request has one; an attach request does not, so the
    /// choice made at submission stands in for it.
    pub(super) fn announce_inputs_captured(
        &self,
        id: Uuid,
        opted_in: Option<bool>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> bool {
        if opted_in == Some(false) {
            return false;
        }
        let Some(job) = self.storage.job(id) else {
            return false;
        };
        // Its outcome tells the caller of a finished job more than this would.
        if job.has_outcome() {
            return false;
        }
        let Some(captured) = job.inputs_captured else {
            return true;
        };
        if opted_in.unwrap_or(captured.progress) {
            let waiting = !job.hosted_route_ref().is_some_and(|route| route.run_sent());
            let record = self.captured_record(id, waiting, captured.at_ms);
            // The stream was created just now, so its queue has room.
            let _ = tx.try_send(Ok(StreamRecord::Progress(record)));
        }
        false
    }

    fn captured_record(&self, id: Uuid, waiting: bool, at_ms: u64) -> Progress {
        let live = self
            .health_progress
            .lock()
            .unwrap()
            .get(&id)
            .filter(|_| waiting)
            .map(|(_, reporter)| reporter.current());
        let record = match live {
            Some(StreamRecord::Progress(record)) => record,
            // No wait of this job is known here, so name no elapsed time or
            // detail that a reader could mistake for one.
            _ => Progress::new(ProgressPhase::PlacementWait, 0, None)
                .expect("progress without detail is valid"),
        };
        record.with_job_id(id).with_inputs_captured_at_ms(at_ms)
    }
}
