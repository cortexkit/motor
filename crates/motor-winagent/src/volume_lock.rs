//! Every process of the job has ended when the cache volume is locked, but
//! Windows can keep one of their files open for a moment longer, for example
//! while a scanner reads it. The lock is refused until the last one is closed.
//! A single attempt would then throw away a cache disk that is intact.
use std::{
    io,
    time::{Duration, Instant},
};

/// Below the host's limit for the whole dismount (`REPLY_TIMEOUT_MS`). In a job
/// that ran a Go build and then Cargo tests, the volume stayed in use for 10 to
/// 15 seconds after the last process had ended.
const WAIT: Duration = Duration::from_secs(40);
const PAUSE: Duration = Duration::from_millis(100);

const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;

/// Repeats `lock` while Windows says that the volume is still in use.
pub fn acquire(lock: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let started = Instant::now();
    acquire_with(lock, || started.elapsed(), std::thread::sleep)
}

fn acquire_with(
    mut lock: impl FnMut() -> io::Result<()>,
    elapsed: impl Fn() -> Duration,
    mut pause: impl FnMut(Duration),
) -> io::Result<()> {
    loop {
        match lock() {
            Err(error) if in_use(&error) && elapsed() < WAIT => pause(PAUSE),
            result => return result,
        }
    }
}

fn in_use(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn attempts(results: impl Fn(u32) -> io::Result<()>) -> (io::Result<()>, u32) {
        let (clock, tries) = (Cell::new(Duration::ZERO), Cell::new(0));
        let result = acquire_with(
            || {
                tries.set(tries.get() + 1);
                results(tries.get())
            },
            || clock.get(),
            |pause| clock.set(clock.get() + pause),
        );
        (result, tries.get())
    }

    #[test]
    fn a_volume_that_is_released_a_moment_later_is_locked() {
        let (result, tries) = attempts(|attempt| match attempt {
            1..=3 => Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED)),
            _ => Ok(()),
        });
        result.unwrap();
        assert_eq!(tries, 4);
    }

    #[test]
    fn a_volume_that_stays_in_use_is_refused_after_the_wait() {
        let (result, tries) =
            attempts(|_| Err(io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION)));
        assert_eq!(
            result.unwrap_err().raw_os_error(),
            Some(ERROR_SHARING_VIOLATION)
        );
        assert_eq!(tries, 401);
    }

    #[test]
    fn another_error_is_not_repeated() {
        let (result, tries) = attempts(|_| Err(io::Error::from_raw_os_error(21)));
        assert_eq!(result.unwrap_err().raw_os_error(), Some(21));
        assert_eq!(tries, 1);
    }
}
