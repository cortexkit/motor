use super::{Job, Storage};
use motor_lease::LeaseRequest;
use motor_protocol::Uuid;
use std::{io, sync::Arc};

#[cfg(test)]
pub(super) mod tests;

const DOMAINS: [&str; 4] = [
    "ck-ws-v1",
    "ck-ws-v1/copy-2",
    "ck-ws-v1/copy-3",
    "ck-ws-v1/copy-4",
];

pub(crate) type Hashes = [String; DOMAINS.len()];

/// `path` must already have its symlinks resolved.
pub(crate) fn workspace_hashes(salt: &[u8; 32], path: &str) -> Hashes {
    DOMAINS.map(|domain| crate::hosted::keyed_hash(salt, domain, path))
}

/// Only the Linux servers keep several copies of a checkout. A macOS or Windows
/// machine keeps one, under the first hash, so its jobs occupy no Linux copy.
fn has_copies(body: &LeaseRequest) -> bool {
    body.platform == "linux-x64"
}

fn occupied_copy(job: &Job, workspace_key: &str) -> Option<usize> {
    let hosted = job.hosted.as_ref()?;
    // The body marks assignment even when the copy is implicit, including
    // jobs written by older clients. A route without a body has no copy yet.
    if job.workspace_key.as_deref() != Some(workspace_key)
        || !hosted.lease_request.as_ref().is_some_and(has_copies)
        || job.local_terminal.is_some()
        || job.remote_terminal.is_some()
        || hosted.terminal.is_some()
    {
        return None;
    }
    Some(usize::from(
        hosted.workspace_slot.unwrap_or(1).clamp(1, 4) - 1,
    ))
}

impl Storage {
    pub(crate) fn assign_checkout_copy(
        &self,
        id: Uuid,
        workspace_key: &str,
        hashes: Hashes,
        body: &mut LeaseRequest,
    ) -> io::Result<()> {
        let mut assigned = None;
        self.update_when(
            |state| {
                state
                    .jobs
                    .get(&id)
                    .and_then(|job| job.hosted.as_ref())
                    .is_some_and(|hosted| hosted.lease_request.is_none())
            },
            |state| {
                let mut counts = [0; DOMAINS.len()];
                for job in state.jobs.values() {
                    if let Some(copy) = occupied_copy(job, workspace_key) {
                        counts[copy] += 1;
                    }
                }
                let index = if has_copies(body) {
                    (0..counts.len()).min_by_key(|&copy| counts[copy]).unwrap()
                } else {
                    0
                };
                let copy = u8::try_from(index + 1).expect("checkout copy fits in a byte");
                // Persist the body and its copy together before a lease can be
                // sent. A concurrent submission sees this assignment under
                // the same writer lock, and restart or rebooking uses the body.
                let job = Arc::make_mut(state.jobs.get_mut(&id).unwrap());
                let hosted = job.hosted.as_mut().unwrap();
                job.workspace_key = Some(workspace_key.to_owned());
                body.workspace_key_hash.clone_from(&hashes[index]);
                hosted.workspace_slot = (copy > 1).then_some(copy);
                hosted.lease_queue_key.clone_from(&body.queue_key);
                hosted.lease_request = Some(body.clone());
                assigned = Some((copy, counts.into_iter().sum::<usize>() + 1));
            },
        )?;
        let (copy, in_flight) = assigned.ok_or_else(|| io::Error::other("not a first lease"))?;
        if copy > 1 {
            tracing::info!(job_id = %id, checkout_copy = copy, in_flight, "hosted checkout copy assigned");
        }
        Ok(())
    }
}
