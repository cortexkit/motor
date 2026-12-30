use super::{decode_state, read_checkpoint, replay, segments_with_records, CheckpointError};
use std::{fmt, fs::File, io, path::Path};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoreIssue {
    /// Journal segments hold records, but the checkpoint they build on is gone.
    CheckpointMissing,
    Damaged(StoreDamage),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreDamage {
    CheckpointNotJson,
    JournalCorrupt,
    NewerFormat(u8),
}

#[derive(Debug)]
struct InvalidStore {
    damage: StoreDamage,
    detail: String,
}

impl fmt::Display for InvalidStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for InvalidStore {}

impl StoreDamage {
    pub(super) fn error(self, detail: impl ToString) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            InvalidStore {
                damage: self,
                detail: detail.to_string(),
            },
        )
    }

    pub(super) fn json_error(self, error: serde_json::Error) -> io::Error {
        if error.is_io() {
            error.into()
        } else {
            self.error(error)
        }
    }

    pub(crate) fn from_error(error: &io::Error) -> Option<Self> {
        Some(error.get_ref()?.downcast_ref::<InvalidStore>()?.damage)
    }
}

pub(crate) fn verify_store(root: &Path) -> io::Result<Option<StoreIssue>> {
    verify(root, &super::open_store_file)
}

fn verify(
    root: &Path,
    open: &impl Fn(&Path, StoreDamage) -> io::Result<File>,
) -> io::Result<Option<StoreIssue>> {
    match verify_once(root, open) {
        // A running writer can publish a new checkpoint after we read the old
        // one and remove its now-covered segments. Re-read both before calling
        // a disagreement corruption.
        Ok(Some(
            StoreIssue::Damaged(StoreDamage::JournalCorrupt) | StoreIssue::CheckpointMissing,
        )) => verify_once(root, open),
        Err(error) if error.kind() == io::ErrorKind::NotFound => verify_once(root, open),
        issue => issue,
    }
}

fn verify_once(
    root: &Path,
    open: &impl Fn(&Path, StoreDamage) -> io::Result<File>,
) -> io::Result<Option<StoreIssue>> {
    let (mut value, position) =
        match read_checkpoint(root, |path| open(path, StoreDamage::CheckpointNotJson)) {
            Ok(checkpoint) => checkpoint,
            // Startup can initialize a store with no checkpoint yet.
            Err(CheckpointError::Read(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((!segments_with_records(root)?.is_empty())
                    .then_some(StoreIssue::CheckpointMissing));
            }
            Err(error) => return verify_error(error.into()),
        };
    if let Some(position) = position {
        if let Err(error) = replay(root, &mut value, position, |path| {
            open(path, StoreDamage::JournalCorrupt)
        }) {
            return verify_error(error);
        }
    }
    match decode_state(value) {
        Ok(_) => Ok(None),
        Err(error) => verify_error(error),
    }
}

fn verify_error(error: io::Error) -> io::Result<Option<StoreIssue>> {
    match StoreDamage::from_error(&error) {
        Some(damage) => Ok(Some(StoreIssue::Damaged(damage))),
        None => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::journal::{
        create_segment, serialize_snapshot, Position, State, FORMAT_VERSION,
    };
    use cortexkit_test_support::ScratchDir;
    use std::{cell::Cell, fs};
    use uuid::Uuid;

    #[test]
    fn retries_when_checkpoint_rotation_removes_the_segment_between_reads() {
        let root = ScratchDir::new("doctor-checkpoint-rotation");
        let checkpoint = root.join("state.json");
        let mut position = Position {
            version: FORMAT_VERSION,
            epoch: Uuid::now_v7(),
            seq: 0,
            checkpoint_at_ms: 0,
        };
        let (file, first) = create_segment(&root, position.epoch, 1).unwrap();
        drop(file);
        let state = State::default();
        fs::write(
            &checkpoint,
            serialize_snapshot(&state, Some(&position)).unwrap(),
        )
        .unwrap();
        position.seq = 1;

        let checkpoint_reads = Cell::new(0);
        let issue = verify(&root, &|path, _| {
            let file = File::open(path)?;
            if path == checkpoint {
                let count = checkpoint_reads.get();
                checkpoint_reads.set(count + 1);
                if count == 0 {
                    // Finish rotation after the reader opens the old checkpoint.
                    drop(create_segment(&root, position.epoch, 2).unwrap());
                    let next = root.join("state.tmp");
                    fs::write(&next, serialize_snapshot(&state, Some(&position)).unwrap()).unwrap();
                    fs::rename(next, &checkpoint).unwrap();
                    fs::remove_file(&first.path).unwrap();
                }
            }
            Ok(file)
        })
        .unwrap();

        assert_eq!(checkpoint_reads.get(), 2);
        assert_eq!(issue, None);
    }

    #[test]
    fn a_journal_read_error_is_not_evidence_of_corruption() {
        let root = ScratchDir::new("doctor-journal-inaccessible");
        let checkpoint = root.join("state.json");
        let position = Position {
            version: FORMAT_VERSION,
            epoch: Uuid::now_v7(),
            seq: 0,
            checkpoint_at_ms: 0,
        };
        drop(create_segment(&root, position.epoch, 1).unwrap());
        fs::write(
            &checkpoint,
            serialize_snapshot(&State::default(), Some(&position)).unwrap(),
        )
        .unwrap();
        let error = verify(&root, &|path, _| {
            if path == checkpoint {
                File::open(path)
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(StoreDamage::from_error(&error), None);
    }
}
