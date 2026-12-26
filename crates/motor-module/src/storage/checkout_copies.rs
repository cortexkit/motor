use super::{Job, State, Storage};
use motor_lease::LeaseRequest;
use motor_protocol::Uuid;
use std::{io, sync::Arc};

#[cfg(test)]
pub(crate) mod tests;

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

/// How many builds of a checkout use each of its copies. A build counts for the
/// copy its lease request names, whether it still waits or has a server.
#[derive(Default)]
struct Usage {
    /// Builds that have one of our servers, where they keep the copy to
    /// themselves until they end.
    held: [usize; DOMAINS.len()],
    all: [usize; DOMAINS.len()],
}

impl Usage {
    fn of<'a>(jobs: impl Iterator<Item = (&'a Uuid, &'a Job)>, workspace_key: &str) -> Self {
        let mut usage = Self::default();
        for (_, job) in jobs {
            if let Some(copy) = occupied_copy(job, workspace_key) {
                usage.all[copy] += 1;
                usage.held[copy] += usize::from(holds_server(job));
            }
        }
        usage
    }

    /// The copy with the fewest builds that hold it, then with the fewest
    /// builds at all, then the first.
    fn best(&self) -> usize {
        (0..DOMAINS.len())
            .min_by_key(|&copy| (self.held[copy], self.all[copy]))
            .unwrap()
    }
}

/// An overflow machine (Boat) has a disk of its own, so a build there keeps no
/// other build from the copies on our servers.
fn holds_server(job: &Job) -> bool {
    job.hosted
        .as_ref()
        .and_then(|route| route.placement.as_ref())
        .is_some_and(|placement| !placement.host.starts_with("boat:"))
}

/// The copy a waiting build should ask for instead of its own: one that fewer
/// builds hold. Its own copy stays the choice otherwise, because a change needs
/// a new booking and brings nothing while only room is missing.
///
/// `busy` says that the servers have found the build's own copy in use for a
/// while, which can be true although no build in these records holds it.
fn better_copy(state: &State, id: Uuid, busy: bool) -> Option<usize> {
    let job = state.jobs.get(&id)?;
    let own = occupied_copy(job, job.workspace_key.as_deref()?)?;
    if holds_server(job) {
        return None;
    }
    let others = state
        .jobs
        .iter()
        .filter(|(other, _)| **other != id)
        .map(|(other, job)| (other, &**job));
    let mut usage = Usage::of(others, job.workspace_key.as_deref()?);
    if busy {
        usage.held[own] = usage.held[own].max(1);
    }
    let best = usage.best();
    (usage.held[best] < usage.held[own]).then_some(best)
}

fn log_assigned(id: Uuid, copy: u8, in_flight: usize) {
    tracing::info!(job_id = %id, checkout_copy = copy, in_flight, "hosted checkout copy assigned");
}

fn copy_number(index: usize) -> u8 {
    u8::try_from(index + 1).expect("checkout copy fits in a byte")
}

impl Storage {
    /// Chooses the copy for a build's first lease request.
    pub(crate) fn assign_checkout_copy(
        &self,
        id: Uuid,
        workspace_key: &str,
        hashes: &Hashes,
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
                let jobs = state.jobs.iter().map(|(id, job)| (id, &**job));
                let usage = Usage::of(jobs, workspace_key);
                let index = if has_copies(body) { usage.best() } else { 0 };
                let copy = copy_number(index);
                // Persist the body and its copy together before a lease can be
                // sent. A concurrent submission sees this assignment under
                // the same writer lock, and a restart uses the body.
                let job = Arc::make_mut(state.jobs.get_mut(&id).unwrap());
                let hosted = job.hosted.as_mut().unwrap();
                job.workspace_key = Some(workspace_key.to_owned());
                body.workspace_key_hash.clone_from(&hashes[index]);
                hosted.workspace_slot = (copy > 1).then_some(copy);
                hosted.lease_queue_key.clone_from(&body.queue_key);
                hosted.lease_request = Some(body.clone());
                assigned = Some((copy, usage.all.into_iter().sum::<usize>() + 1));
            },
        )?;
        let (copy, in_flight) = assigned.ok_or_else(|| io::Error::other("not a first lease"))?;
        if copy > 1 {
            log_assigned(id, copy, in_flight);
        }
        Ok(())
    }

    /// Whether a build that has no server should ask for another copy of its
    /// checkout than before.
    pub(crate) fn better_checkout_copy(&self, id: Uuid, busy: bool) -> bool {
        better_copy(&self.state.lock().unwrap(), id, busy).is_some()
    }

    /// Chooses the copy again for a build whose new booking hasn't been asked for
    /// yet. The broker compares every repeated request with the first one of its
    /// booking, so a booking that was asked for keeps its copy.
    pub(crate) fn choose_checkout_copy_again(
        &self,
        id: Uuid,
        hashes: &Hashes,
        busy: bool,
        body: &mut LeaseRequest,
    ) -> io::Result<()> {
        let mut assigned = None;
        self.update_when(
            |state| {
                state
                    .jobs
                    .get(&id)
                    .and_then(|job| job.hosted.as_ref())
                    .is_some_and(|hosted| !hosted.lease_attempted && !hosted.run_sent())
                    && better_copy(state, id, busy).is_some()
            },
            |state| {
                let index = better_copy(state, id, busy).unwrap();
                let copy = copy_number(index);
                let job = Arc::make_mut(state.jobs.get_mut(&id).unwrap());
                let hosted = job.hosted.as_mut().unwrap();
                body.workspace_key_hash.clone_from(&hashes[index]);
                hosted.workspace_slot = (copy > 1).then_some(copy);
                hosted.lease_request = Some(body.clone());
                let key = job.workspace_key.clone().unwrap_or_default();
                let jobs = state.jobs.iter().map(|(id, job)| (id, &**job));
                assigned = Some((copy, Usage::of(jobs, &key).all.into_iter().sum()));
            },
        )?;
        if let Some((copy, in_flight)) = assigned {
            log_assigned(id, copy, in_flight);
        }
        Ok(())
    }
}

/// Whether `hashes` belong to the checkout as `body` names it, so that its other
/// copies can be asked for. An older ck-motor may have named it differently.
pub(crate) fn can_choose_again(body: &LeaseRequest, slot: Option<u8>, hashes: &Hashes) -> bool {
    has_copies(body)
        && body.placement.is_none()
        && hashes[usize::from(slot.unwrap_or(1).clamp(1, 4) - 1)] == body.workspace_key_hash
}
