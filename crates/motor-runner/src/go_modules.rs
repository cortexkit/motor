//! Offline Go inputs are read from the main snapshot, not from its checkout.

mod download;
mod manifest;
mod name;
mod planner;
mod snapshot;
mod staging;
mod transfer;
mod verify;

#[cfg(test)]
mod input_tests;

use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

use crate::caller_path::HostPath;

pub(crate) struct Outcome {
    pub(crate) populated: bool,
    pub(crate) advisory: Option<String>,
}

/// Prepare the file proxy below an existing setup-owned directory. `objects`
/// and `tree` identify the trusted main snapshot and `cwd` is relative to it.
pub(crate) fn prepare(
    control: &Control<'_>,
    objects: HostPath<'_>,
    tree: &str,
    cwd: &Path,
    parent: HostPath<'_>,
) -> io::Result<Outcome> {
    download::prepare(
        control,
        snapshot::Reader::new(objects, tree, control),
        cwd,
        parent.as_path(),
        transfer::Budget::new(transfer::MAX_DOWNLOADED),
        transfer::Http::new,
    )
}

pub(crate) struct Control<'a> {
    stop: &'a (dyn Fn() -> io::Result<()> + Sync),
    now: &'a (dyn Fn() -> Instant + Sync),
    enclosing_deadline: Instant,
    pub(crate) deadline: Instant,
}

impl<'a> Control<'a> {
    pub(crate) fn new(
        stop: &'a (dyn Fn() -> io::Result<()> + Sync),
        enclosing_deadline: Instant,
    ) -> Self {
        let enclosing_deadline = crate::setup_control::clamp_deadline(enclosing_deadline);
        Self {
            stop,
            now: &Instant::now,
            enclosing_deadline,
            deadline: enclosing_deadline.min(Instant::now() + Duration::from_secs(180)),
        }
    }

    fn now(&self) -> Instant {
        (self.now)()
    }

    fn check_setup(&self) -> io::Result<()> {
        self.check_setup_at(self.now())
    }

    fn check_setup_at(&self, now: Instant) -> io::Result<()> {
        // Check the captured dispatch control after sampling the time used for
        // both Go cutoffs, so an expired dispatch is never just a Go timeout.
        (self.stop)()?;
        if now >= self.enclosing_deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Go preparation exceeded the setup deadline",
            ));
        }
        Ok(())
    }

    fn check_snapshot_read(&self) -> io::Result<()> {
        let now = self.now();
        self.check_setup_at(now)?;
        if now >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Go preparation step deadline reached",
            ));
        }
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<(), InputError> {
        let now = self.now();
        self.check_setup_at(now).map_err(InputError::Stopped)?;
        if now >= self.deadline {
            return Err(InputError::StepLimit);
        }
        Ok(())
    }
}

/// A setup warning can name the reason preparation skipped Go dependencies
/// without exposing any paths or file contents from the snapshot.
#[derive(Debug)]
pub(crate) enum InputError {
    Stopped(io::Error),
    StepLimit,
    Limit,
    Syntax,
    Snapshot,
    UnexpectedCompletion,
}
