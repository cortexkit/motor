use super::{
    decode_state, read_checkpoint, replay, segments_with_records, CheckpointError, FORMAT_VERSION,
};
use std::{fs, fs::File, io, path::Path};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoreIssue {
    CheckpointNotJson,
    /// Journal segments hold records, but the checkpoint they build on is gone.
    CheckpointMissing,
    JournalCorrupt,
    NewerFormat(u8),
}

pub(crate) fn verify_store(root: &Path) -> io::Result<Option<StoreIssue>> {
    verify(root, &|path| {
        // Store files are regular files. Don't follow links or open a FIFO
        // that could wait indefinitely for a writer.
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular store file",
            ));
        }
        File::open(path)
    })
}

fn verify(
    root: &Path,
    open: &impl Fn(&Path) -> io::Result<File>,
) -> io::Result<Option<StoreIssue>> {
    match verify_once(root, open)? {
        // A running writer can publish a new checkpoint after we read the old
        // one and remove its now-covered segments. Re-read both before calling
        // a disagreement corruption.
        Some(StoreIssue::JournalCorrupt | StoreIssue::CheckpointMissing) => verify_once(root, open),
        issue => Ok(issue),
    }
}

fn verify_once(
    root: &Path,
    open: &impl Fn(&Path) -> io::Result<File>,
) -> io::Result<Option<StoreIssue>> {
    let (mut value, position) = match read_checkpoint(root, open) {
        Ok(checkpoint) => checkpoint,
        // Startup can initialize a store with no checkpoint yet.
        Err(CheckpointError::Read(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(
                (!segments_with_records(root)?.is_empty()).then_some(StoreIssue::CheckpointMissing)
            );
        }
        Err(CheckpointError::Read(error)) if error.kind() != io::ErrorKind::InvalidData => {
            return Err(error);
        }
        Err(CheckpointError::UnsupportedVersion(version)) if version > FORMAT_VERSION => {
            return Ok(Some(StoreIssue::NewerFormat(version)));
        }
        Err(_) => return Ok(Some(StoreIssue::CheckpointNotJson)),
    };
    if let Some(position) = position {
        if replay(root, &mut value, position, open).is_err() {
            return Ok(Some(StoreIssue::JournalCorrupt));
        }
    }
    Ok(decode_state(value)
        .is_err()
        .then_some(StoreIssue::CheckpointNotJson))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::journal::{create_segment, serialize_snapshot, Position, State};
    use cortexkit_test_support::ScratchDir;
    use std::cell::Cell;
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
        let issue = verify(&root, &|path| {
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
}
