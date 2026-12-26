//! What the runner of a job's own machine leaves behind when that machine ends
//! in an orderly way.
//!
//! Such a machine boots once per job, while its checkout disk stays. Whatever
//! the runner knew about the disk would be lost with each machine, and the next
//! job would have to check everything again. The mark carries it over.
//!
//! The mark is written after the job has ended and all data of the disk was
//! flushed. A flush inside a job's machine reaches the memory of the server, not
//! its disk. It therefore survives the end or a crash of the machine, but not a
//! crash or power loss of the server. So the mark names the server's boot and
//! says nothing in any other one, also after an orderly restart.
//!
//! The next runner removes the mark before it changes anything on the disk, and
//! a recovery of the disk removes it too. A runner version that doesn't know the
//! mark leaves it where it is, but it changes the catalog's newest job, which the
//! mark names as well.
//!
//! It lies in the runner's state directory, which no job can reach: a job has a
//! root directory of its own with only the listed paths bound in.

use crate::storage::{atomic_json_private, read_json};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};
use uuid::Uuid;

const NAME: &str = "clean-end.json";
const VERSION: u32 = 1;

/// What must not have changed between leaving a mark and taking it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Basis {
    /// The boot of the server that the machine ran on.
    pub(crate) host_boot: String,
    /// The newest job that a checkout on this disk was prepared for.
    pub(crate) last_job: Option<Uuid>,
}

#[derive(Serialize, Deserialize)]
struct Mark {
    version: u32,
    basis: Basis,
    /// Sibling snapshots whose metadata names this period are whole. See
    /// `sibling_snapshots::store::SnapshotStore::period`.
    snapshots: String,
}

/// Takes the mark off the disk and returns the period of its snapshots, if it
/// was left on the same basis. Without a basis every mark is ignored. An error
/// means that the mark may still be there or come back, so the caller must
/// not add snapshots to that period.
pub(crate) fn take(state: &Path, basis: Option<&Basis>) -> io::Result<Option<String>> {
    let mark = read_json::<Mark>(&state.join(NAME));
    if !forget(state)? {
        return Ok(None);
    }
    Ok(mark
        .ok()
        .filter(|mark| mark.version == VERSION && Some(&mark.basis) == basis)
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
pub(crate) fn leave(state: &Path, snapshots: &str, basis: Basis) -> io::Result<()> {
    flush_disk(state)?;
    atomic_json_private(
        &state.join(NAME),
        &Mark {
            version: VERSION,
            basis,
            snapshots: snapshots.to_owned(),
        },
    )
}

/// Writes everything to the machine's disk. In a job's machine that disk is a
/// file whose data may still be in the server's memory afterwards.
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

    fn basis(host_boot: &str, last_job: Option<Uuid>) -> Basis {
        Basis {
            host_boot: host_boot.into(),
            last_job,
        }
    }

    #[test]
    fn a_mark_is_taken_once_and_an_unreadable_one_says_nothing() {
        let state = cortexkit_test_support::ScratchDir::new("motor-clean-end");
        let basis = basis("boot", None);
        assert_eq!(take(&state, Some(&basis)).unwrap(), None);
        leave(&state, "period", basis.clone()).unwrap();
        let written = fs::read_to_string(state.join(NAME)).unwrap();
        assert_eq!(
            take(&state, Some(&basis)).unwrap().as_deref(),
            Some("period")
        );
        assert_eq!(take(&state, Some(&basis)).unwrap(), None);
        for text in [
            "not json".to_owned(),
            r#"{"version":1,"snapshots":"period"}"#.to_owned(),
            written.replace("\"version\":1", "\"version\":2"),
        ] {
            assert_ne!(text, written);
            fs::write(state.join(NAME), text).unwrap();
            assert_eq!(take(&state, Some(&basis)).unwrap(), None);
            assert!(!state.join(NAME).exists());
        }
    }

    #[test]
    fn a_mark_counts_only_in_its_server_boot_and_without_jobs_in_between() {
        let state = cortexkit_test_support::ScratchDir::new("motor-clean-end-basis");
        let job = Some(Uuid::now_v7());
        for (now, taken) in [
            (Some(basis("boot", job)), true),
            (Some(basis("next boot", job)), false),
            (Some(basis("boot", Some(Uuid::now_v7()))), false),
            (Some(basis("boot", None)), false),
            // An older server agent doesn't name its boot.
            (None, false),
        ] {
            leave(&state, "period", basis("boot", job)).unwrap();
            assert_eq!(take(&state, now.as_ref()).unwrap().is_some(), taken);
            assert!(!state.join(NAME).exists());
        }
    }
}
