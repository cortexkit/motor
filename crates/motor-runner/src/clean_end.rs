//! What the runner of a job's own machine leaves behind when that machine ends
//! in an orderly way.
//!
//! Such a machine boots once per job, while its checkout disk stays. Whatever
//! the runner knew about the disk would be lost with each machine, and the next
//! job would have to check everything again. The mark carries it over.
//!
//! The mark is true at every moment it exists. It is written after the job has
//! ended and all data of the disk was flushed, so a power loss that follows
//! can't damage what it vouches for. The next runner removes it, durably, before
//! it changes anything on the disk. A recovery of the disk removes it too.
//!
//! It lies in the runner's state directory, which no job can reach: a job has a
//! root directory of its own with only the listed paths bound in.

use crate::storage::{atomic_json_private, read_json};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

const NAME: &str = "clean-end.json";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Mark {
    version: u32,
    /// Sibling snapshots whose metadata names this period are whole. See
    /// `sibling_snapshots::store::SnapshotStore::period`.
    snapshots: String,
}

/// Takes the mark off the disk and returns the period of its snapshots. An
/// error means that the mark may still be there or come back, so the caller must
/// not add snapshots to that period.
pub(crate) fn take(state: &Path) -> io::Result<Option<String>> {
    let mark = read_json::<Mark>(&state.join(NAME));
    if !forget(state)? {
        return Ok(None);
    }
    Ok(mark
        .ok()
        .filter(|mark| mark.version == VERSION)
        .map(|mark| mark.snapshots))
}

/// Removes the mark without using it. Returns whether there was one.
pub(crate) fn forget(state: &Path) -> io::Result<bool> {
    match fs::remove_file(state.join(NAME)) {
        Ok(()) => crate::filesystem::sync_directory(state).map(|()| true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Flushes the disk and then writes the mark. Nothing may prepare or run a job
/// any more.
pub(crate) fn leave(state: &Path, snapshots: &str) -> io::Result<()> {
    flush_disk(state)?;
    atomic_json_private(
        &state.join(NAME),
        &Mark {
            version: VERSION,
            snapshots: snapshots.to_owned(),
        },
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn flush_disk(state: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let directory = fs::File::open(state)?;
    // SAFETY: the descriptor stays open for the call.
    if unsafe { libc::syncfs(directory.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Only tests get here: job machines run Linux.
#[cfg(not(target_os = "linux"))]
pub(crate) fn flush_disk(state: &Path) -> io::Result<()> {
    crate::filesystem::sync_directory(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_is_taken_once_and_an_unreadable_one_says_nothing() {
        let state = cortexkit_test_support::ScratchDir::new("motor-clean-end");
        assert_eq!(take(&state).unwrap(), None);
        leave(&state, "period").unwrap();
        assert_eq!(take(&state).unwrap().as_deref(), Some("period"));
        assert_eq!(take(&state).unwrap(), None);
        for text in ["not json", r#"{"version":2,"snapshots":"period"}"#] {
            fs::write(state.join(NAME), text).unwrap();
            assert_eq!(take(&state).unwrap(), None);
            assert!(!state.join(NAME).exists());
        }
    }
}
