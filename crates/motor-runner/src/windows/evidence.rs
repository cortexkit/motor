use motor_protocol::Uuid;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs, io,
    path::Path,
    sync::Mutex,
    time::{Duration, SystemTime},
};

// Keep logs long enough to inspect a failed job the next day, even after the
// 24-hour job history has expired.
const EVIDENCE_RETENTION: Duration = Duration::from_secs(72 * 60 * 60);

pub(super) fn start_failure(layout_root: &Path, id: Uuid, memory_mib: u64) -> Option<io::Error> {
    use std::io::{BufRead, BufReader, Read};

    #[derive(serde::Deserialize)]
    struct Record {
        job: Uuid,
        event: String,
        detail: serde_json::Value,
    }

    let evidence = layout_root.join("evidence");
    let path = evidence.join(format!("{id}.jsonl"));
    for path in [layout_root, &evidence, &path] {
        let metadata = fs::symlink_metadata(path).ok()?;
        refuse_link(path, &metadata).ok()?;
    }
    // Start failures appear just after the creation record, before any monitor
    // samples. Bound the read even if the evidence grows or is malformed.
    let file = fs::File::open(path).ok()?.take(16 * 1024);
    for line in BufReader::new(file).split(b'\n').flatten() {
        let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line);
        let Ok(record) = serde_json::from_slice::<Record>(line) else {
            continue;
        };
        if record.job == id && record.event == "start-failed" {
            let detail = record.detail.as_str()?.trim();
            if detail.is_empty() {
                return None;
            }
            let explanation = if detail.to_ascii_lowercase().contains("0x8007000e") {
                "not enough host memory: "
            } else {
                ""
            };
            return Some(io::Error::other(format!(
                "Hyper-V could not start the job VM ({memory_mib} MiB requested): {explanation}{detail}"
            )));
        }
    }
    None
}

/// Why the host's monitor ended a job VM that had started, from the last
/// records of its evidence file.
pub(super) fn monitor_failure(layout_root: &Path, id: Uuid) -> Option<io::Error> {
    use std::io::{Read, Seek, SeekFrom};

    #[derive(serde::Deserialize)]
    struct Record {
        job: Uuid,
        event: String,
        detail: serde_json::Value,
    }

    const TAIL: u64 = 16 * 1024;
    let evidence = layout_root.join("evidence");
    let path = evidence.join(format!("{id}.jsonl"));
    for path in [layout_root, &evidence, &path] {
        let metadata = fs::symlink_metadata(path).ok()?;
        refuse_link(path, &metadata).ok()?;
    }
    let mut file = fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .ok()?;
    let mut tail = Vec::new();
    file.take(TAIL).read_to_end(&mut tail).ok()?;
    tail.split(|byte| *byte == b'\n').rev().find_map(|line| {
        let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        let record = serde_json::from_slice::<Record>(line).ok()?;
        let detail = record.detail.as_str()?.trim();
        (record.job == id && record.event == "host-isolation-failed" && !detail.is_empty())
            .then(|| io::Error::other(format!("the host stopped the Windows job VM: {detail}")))
    })
}

#[derive(Default)]
pub(super) struct GuestEvidence {
    // Partial deletion can update a directory's mtime. Retry it anyway: a job
    // UUID is not reused for new evidence.
    failed_removals: Mutex<BTreeSet<OsString>>,
}

impl GuestEvidence {
    pub(super) fn prune(&self, layout_root: &Path, held: &BTreeSet<Uuid>, now: SystemTime) {
        let (removed, bytes_freed) = self.prune_with(layout_root, held, now, |path| {
            if fs::symlink_metadata(path)?.is_dir() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }
        });
        if removed != 0 {
            tracing::info!(removed, bytes_freed, "pruned expired Windows job evidence");
        }
    }

    fn prune_with(
        &self,
        layout_root: &Path,
        held: &BTreeSet<Uuid>,
        now: SystemTime,
        remove: impl Fn(&Path) -> io::Result<()>,
    ) -> (usize, u64) {
        let mut removed = (0, 0u64);
        let evidence = layout_root.join("evidence");
        let entries = match read_evidence(layout_root, &evidence) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return removed,
            Err(error) => {
                tracing::warn!(path = %evidence.display(), %error, "Windows guest evidence could not be scanned");
                return removed;
            }
        };
        let mut failed_removals = self.failed_removals.lock().unwrap();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(path = %evidence.display(), %error, "Windows guest evidence entry could not be read");
                    continue;
                }
            };
            let name = entry.file_name();
            let Some((id, folder)) = name.to_str().and_then(evidence_job_id) else {
                continue;
            };
            if held.contains(&id) {
                continue;
            }
            let path = entry.path();
            let result = match expired_bytes(&path, folder, now, failed_removals.contains(&name)) {
                Ok(Some(bytes)) => match remove(&path) {
                    Ok(()) => {
                        failed_removals.remove(&name);
                        removed.0 += 1;
                        removed.1 = removed.1.saturating_add(bytes);
                        Ok(())
                    }
                    Err(error) => {
                        failed_removals.insert(name);
                        Err(error)
                    }
                },
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                tracing::warn!(path = %path.display(), %error, "Windows guest evidence could not be pruned; will retry");
            }
        }
        failed_removals.retain(|name| {
            !matches!(fs::symlink_metadata(evidence.join(name)), Err(error) if error.kind() == io::ErrorKind::NotFound)
        });
        removed
    }
}

/// The job whose evidence `name` holds, and whether that is a folder: the logs
/// harvested from its guest, or else one of the host's record files. Files that
/// belong to no job, such as the parent disk's verifications, are kept.
fn evidence_job_id(name: &str) -> Option<(Uuid, bool)> {
    let (id, folder) = match name.strip_suffix("-guest") {
        Some(id) => (id, true),
        None => {
            let id = name.strip_suffix(".jsonl")?;
            (id.strip_suffix("-qualification").unwrap_or(id), false)
        }
    };
    if id.len() != uuid::fmt::Hyphenated::LENGTH {
        return None;
    }
    Some((Uuid::parse_str(id).ok()?, folder))
}

fn read_evidence(layout_root: &Path, evidence: &Path) -> io::Result<fs::ReadDir> {
    refuse_link(layout_root, &fs::symlink_metadata(layout_root)?)?;
    refuse_link(evidence, &fs::symlink_metadata(evidence)?)?;
    fs::read_dir(evidence)
}

fn refuse_link(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    let linked = metadata.file_type().is_symlink();
    #[cfg(windows)]
    let linked = {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        linked || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    };
    if linked {
        return Err(io::Error::other(format!(
            "symlink or reparse point at {}; leaving evidence in place",
            path.display()
        )));
    }
    Ok(())
}

fn expired_bytes(
    path: &Path,
    folder: bool,
    now: SystemTime,
    retry: bool,
) -> io::Result<Option<u64>> {
    let metadata = fs::symlink_metadata(path)?;
    refuse_link(path, &metadata)?;
    let expected = if folder {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !expected
        || (!retry
            && !now
                .duration_since(metadata.modified()?)
                .is_ok_and(|age| age > EVIDENCE_RETENTION))
    {
        return Ok(None);
    }
    if !folder {
        return Ok(Some(metadata.len()));
    }

    // Skip the entire folder if it contains a link. Check entries before
    // descending, then let remove_dir_all do the no-follow deletion.
    let mut dirs = vec![path.to_owned()];
    let mut bytes = 0u64;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            refuse_link(&path, &metadata)?;
            if metadata.is_dir() {
                dirs.push(path);
            } else if metadata.is_file() {
                bytes = bytes.saturating_add(metadata.len());
            }
        }
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests;
