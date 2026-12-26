//! A service stop must not cut off a request that is changing a disk or a VM.
//! SIGTERM and SIGINT are blocked in every helper thread and taken
//! synchronously by one thread, which waits for such requests before the
//! process exits. Child processes do not inherit the mask: the standard
//! library resets it before exec.
use crate::Result;

pub struct StopSignals(libc::sigset_t);

impl StopSignals {
    /// Blocks SIGTERM and SIGINT in the calling thread. Threads it spawns
    /// later inherit the mask, so call this before starting any thread;
    /// otherwise a thread without the mask takes the default action and the
    /// process dies in the middle of a request.
    pub fn block() -> Result<Self> {
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGINT);
        }
        let error = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error).into());
        }
        Ok(Self(set))
    }
    /// Waits until SIGTERM or SIGINT is pending and returns its number.
    pub fn wait(&self) -> Result<i32> {
        let mut signal = 0;
        let error = unsafe { libc::sigwait(&self.0, &mut signal) };
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error).into());
        }
        Ok(signal)
    }
}
