// In-process tests live here so they can exercise private transfer machinery
// without exposing fault injection in the production module's configuration.
use std::{io, time::Duration};

use crate::Motor;

// A spawned task can outlive its Motor's drop and release the storage lease
// later, so reopening that same module state must briefly wait for the lease.
pub(crate) async fn reopen_motor(open: impl FnMut() -> io::Result<Motor>) -> Motor {
    tokio::time::timeout(Duration::from_secs(5), async move {
        let mut open = open;
        loop {
            match open() {
                Ok(motor) => break motor,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("reopen module storage: {error}"),
            }
        }
    })
    .await
    .expect("timed out waiting for the previous Motor's storage lease")
}

pub(crate) mod placement;

// These run whole jobs on a runner inside the test program. It is reached
// through a Unix socket and starts its jobs as a Linux or macOS server does, so
// they need one of those systems.
#[cfg(unix)]
mod compatibility;
#[cfg(unix)]
mod detach;
#[cfg(unix)]
mod git_dependencies;
#[cfg(unix)]
mod operator_cli;
#[cfg(unix)]
mod recovery;
#[cfg(unix)]
mod return_paths;
#[cfg(unix)]
mod routing;
#[cfg(unix)]
mod safety;
#[cfg(unix)]
mod started;
#[cfg(unix)]
mod workspace_capture;
