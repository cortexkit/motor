use super::*;

#[cfg(target_os = "linux")]
struct PurgeHold(Arc<(Mutex<bool>, std::sync::Condvar)>);
#[cfg(target_os = "linux")]
impl PurgeHold {
    fn new() -> Self {
        Self(Arc::new((Mutex::new(false), std::sync::Condvar::new())))
    }
    fn hook(&self) -> Arc<dyn Fn(&'static str) + Send + Sync> {
        let gate = self.0.clone();
        Arc::new(move |operation| {
            if operation == "remove" {
                let (lock, wake) = &*gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = wake.wait(released).unwrap();
                }
            }
        })
    }
}
#[cfg(target_os = "linux")]
impl Drop for PurgeHold {
    fn drop(&mut self) {
        let (lock, wake) = &*self.0;
        *lock.lock().unwrap() = true;
        wake.notify_all();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn background_delete_waiter_blocks_until_purge_finishes_and_reports_pending_count() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let path = f.scratch.join("retired-tree");
    fs::create_dir_all(&path).unwrap();
    let hold = PurgeHold::new();
    // Use a fresh instance so every purge runs through the held deletion hook.
    let mut config = runner.config().clone();
    drop(runner);
    config.long_work = Some(hold.hook());
    let runner = reopen(config);
    runner.discard(&path).unwrap();
    assert_eq!(runner.core.background_deletes.load(Ordering::SeqCst), 1);
    let timeout = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runner.wait_for_background_deletes(Duration::from_millis(20));
    }))
    .unwrap_err();
    let message = timeout.downcast_ref::<String>().unwrap();
    assert!(message.contains("1 background deletions still in flight"));
    drop(hold);
    runner.wait_for_background_deletes(Duration::from_secs(10));
    assert!(fs::read_dir(runner.trash()).unwrap().next().is_none());
    let core = Arc::downgrade(&runner.core);
    drop(runner);
    until(|| core.strong_count() == 0).await;
}
