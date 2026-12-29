//! Offline Go inputs are read from the main snapshot, not from its checkout.

#![allow(dead_code)] // The planner and platform callers are wired separately.

mod manifest;
mod name;
mod planner;
mod snapshot;
mod verify;

#[cfg(test)]
mod input_tests;

use std::{
    io,
    time::{Duration, Instant},
};

pub(crate) struct Control<'a> {
    stop: &'a (dyn Fn() -> io::Result<()> + Sync),
    enclosing_deadline: Instant,
    pub(crate) deadline: Instant,
}

impl<'a> Control<'a> {
    pub(crate) fn new(
        stop: &'a (dyn Fn() -> io::Result<()> + Sync),
        enclosing_deadline: Instant,
    ) -> Self {
        Self {
            stop,
            enclosing_deadline,
            deadline: enclosing_deadline.min(Instant::now() + Duration::from_secs(180)),
        }
    }

    fn check_setup(&self) -> io::Result<()> {
        (self.stop)()?;
        if Instant::now() >= self.enclosing_deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Go preparation exceeded the setup deadline",
            ));
        }
        Ok(())
    }

    fn check_snapshot_read(&self) -> io::Result<()> {
        self.check_setup()?;
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Go preparation step deadline reached",
            ));
        }
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<(), InputError> {
        self.check_setup().map_err(InputError::Stopped)?;
        if Instant::now() >= self.deadline {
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
