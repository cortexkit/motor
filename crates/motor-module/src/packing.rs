//! One budget for the heaviest work that ck-motor does on this computer: Git
//! packs a job's history and files for the upload. A single command uses several
//! cores and hundreds of megabytes for a large checkout, and many jobs can get
//! their servers at the same moment. Commands that only look something up are
//! light, and so is a job whose server has everything already. They never wait.

use std::{cell::RefCell, future::Future, io, pin::Pin, sync::Arc};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

/// How many packing commands run at once, whatever number of jobs wants to upload.
const AT_ONCE: usize = 2;

pub(crate) type Ended = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The budget of all jobs of one ck-motor.
#[derive(Clone)]
pub(crate) struct Packing {
    slots: Arc<Semaphore>,
    /// How many jobs had to wait for a turn so far.
    #[cfg(test)]
    pub(crate) waits: Arc<std::sync::atomic::AtomicUsize>,
}

impl Default for Packing {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(AT_ONCE)),
            #[cfg(test)]
            waits: Arc::default(),
        }
    }
}

/// What the packing commands of the job on this thread need for their turn.
struct Job {
    packing: Packing,
    /// Until then a packing command waits for its turn.
    patience: Instant,
    runtime: Handle,
    ended: Box<dyn Fn() -> Ended>,
}

thread_local! {
    static JOB: RefCell<Option<Job>> = const { RefCell::new(None) };
}

impl Packing {
    /// Runs `work`, which prepares one job's upload on this blocking thread. Its
    /// packing commands take turns with those of all other jobs. A command that
    /// gets no turn before `patience` ends starts without one, because a server
    /// that the job has already doesn't wait longer. `ended` makes a future that
    /// completes when the job is cancelled, which ends the wait with an error.
    pub(crate) fn run<T>(
        &self,
        patience: Instant,
        runtime: Handle,
        ended: impl Fn() -> Ended + 'static,
        work: impl FnOnce() -> T,
    ) -> T {
        struct Leave;
        impl Drop for Leave {
            fn drop(&mut self) {
                JOB.set(None);
            }
        }
        JOB.set(Some(Job {
            packing: self.clone(),
            patience,
            runtime,
            ended: Box::new(ended),
        }));
        let _leave = Leave;
        work()
    }

    /// Takes every slot, as other jobs would.
    #[cfg(test)]
    pub(crate) fn occupy(&self) -> OwnedSemaphorePermit {
        let slots = self.slots.clone();
        slots.try_acquire_many_owned(AT_ONCE as u32).unwrap()
    }
}

/// Waits until this thread's job may run one packing command. The command has to
/// end before the result is dropped. `None` lets it start without a turn, as
/// outside of [`Packing::run`].
pub(crate) fn turn() -> io::Result<Option<OwnedSemaphorePermit>> {
    JOB.with_borrow(|job| {
        let Some(job) = job else {
            return Ok(None);
        };
        let slots = job.packing.slots.clone();
        if let Ok(slot) = slots.clone().try_acquire_owned() {
            return Ok(Some(slot));
        }
        #[cfg(test)]
        job.packing
            .waits
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        job.runtime.block_on(async {
            tokio::select! {
                biased;
                () = (job.ended)() => Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "the job ended while it waited to pack its files",
                )),
                () = tokio::time::sleep_until(job.patience) => Ok(None),
                slot = slots.acquire_owned() => slot.map(Some).map_err(io::Error::other),
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    #[tokio::test]
    async fn two_jobs_pack_at_once_and_the_others_wait_for_their_turn() {
        let packing = Packing::default();
        let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let (packing, running, most) = (packing.clone(), running.clone(), most.clone());
            let runtime = Handle::current();
            let patience = Instant::now() + Duration::from_secs(60);
            jobs.spawn_blocking(move || {
                let never: fn() -> Ended = || Box::pin(std::future::pending());
                packing.run(patience, runtime, never, || {
                    for _ in 0..3 {
                        let slot = turn().unwrap();
                        assert!(slot.is_some());
                        most.fetch_max(
                            running.fetch_add(1, Ordering::SeqCst) + 1,
                            Ordering::SeqCst,
                        );
                        std::thread::sleep(Duration::from_millis(5));
                        running.fetch_sub(1, Ordering::SeqCst);
                    }
                });
                // The thread serves other work afterwards.
                assert!(turn().unwrap().is_none());
            });
        }
        while let Some(job) = jobs.join_next().await {
            job.unwrap();
        }
        assert_eq!(most.load(Ordering::SeqCst), AT_ONCE);
    }

    #[tokio::test]
    async fn a_job_whose_server_would_not_wait_longer_packs_without_a_turn() {
        let packing = Packing::default();
        let _busy = packing.occupy();
        let runtime = Handle::current();
        let slot = tokio::task::spawn_blocking(move || {
            let never: fn() -> Ended = || Box::pin(std::future::pending());
            let patience = Instant::now() + Duration::from_millis(50);
            packing.run(patience, runtime, never, turn)
        });
        assert!(slot.await.unwrap().unwrap().is_none());
    }
}
