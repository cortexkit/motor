//! One lock per job, for work that waits on the root helper or reads a disk.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, TryLockError};

/// Keeps two threads from doing the same slow work for one job, while every
/// other job goes on. The map inside is locked only to find a job's lock, never
/// during the work.
///
/// A thread that needs several locks takes them in this order, and may skip
/// any of them:
///
/// 1. `Runtime::job_stops`, the lock of the job being stopped
/// 2. `Runtime::exit_work`, for a VM's exit report
/// 3. `Runtime::vm_releases`, for the helper's stop of a VM
/// 4. `Runtime::replay_opens`, for opening or deleting a job's stored replay
/// 5. the store of the job's open replay (`Stream::store`)
/// 6. the host state (`Runtime::host`)
///
/// The sets and maps that only remember something, such as
/// `Runtime::helper_stopped_jobs`, are held for one lookup or change and may be
/// locked at any point. `Runtime::job_streams` is the exception: dropping the
/// replays of finished jobs reads the host state while it holds that map, so
/// never lock the map while holding the host state.
#[derive(Default)]
pub(super) struct JobLocks(Mutex<BTreeMap<String, Arc<Mutex<()>>>>);

impl JobLocks {
    /// Runs `work` once no other thread works on `job` here.
    pub(super) fn with<T>(&self, job: &str, work: impl FnOnce() -> T) -> T {
        let lock = self.lock_of(job);
        let result = {
            let _held = lock.lock().expect("job lock");
            work()
        };
        self.retire(job, lock);
        result
    }

    /// Like `with`, but returns `None` at once if another thread is at it.
    pub(super) fn try_with<T>(&self, job: &str, work: impl FnOnce() -> T) -> Option<T> {
        let lock = self.lock_of(job);
        let result = match lock.try_lock() {
            Ok(_held) => Some(work()),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(_)) => panic!("job lock poisoned"),
        };
        self.retire(job, lock);
        result
    }

    fn lock_of(&self, job: &str) -> Arc<Mutex<()>> {
        self.0
            .lock()
            .expect("job locks")
            .entry(job.to_owned())
            .or_default()
            .clone()
    }

    /// Removes the job's lock once nobody else holds or waits for it. A thread
    /// gets its copy only under the map's lock, so none can appear meanwhile.
    fn retire(&self, job: &str, lock: Arc<Mutex<()>>) {
        let mut locks = self.0.lock().expect("job locks");
        if Arc::strong_count(&lock) == 2 {
            locks.remove(job);
        }
        // Before the map is unlocked, so that the last thread to leave sees
        // that it is the last.
        drop(lock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn one_jobs_work_excludes_itself_but_no_other_job() {
        let locks = Arc::new(JobLocks::default());
        let (entered, first_runs) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let held = locks.clone();
        let first = std::thread::spawn(move || {
            held.with("a", || {
                entered.send(()).unwrap();
                released.recv().unwrap();
            })
        });
        first_runs.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(locks.try_with("a", || 0), None);
        assert_eq!(locks.try_with("b", || 1), Some(1));
        assert_eq!(locks.with("b", || 2), 2);
        release.send(()).unwrap();
        first.join().unwrap();
        assert_eq!(locks.try_with("a", || 3), Some(3));
        assert!(locks.0.lock().unwrap().is_empty(), "no lock is left behind");
    }
}
