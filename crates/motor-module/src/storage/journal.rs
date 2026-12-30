//! Record-sized durable transactions with legacy-readable JSON checkpoints.
use super::State;
use crate::local_files;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

#[cfg(test)]
#[path = "journal_delta_tests.rs"]
mod delta_tests;
#[cfg(test)]
mod memory_tests;
mod scan;
mod verify;
pub(crate) use verify::{verify_store, StoreDamage, StoreIssue};

pub(super) const SOFT_BYTES: u64 = 1024 * 1024;
pub(super) const HARD_BYTES: u64 = 8 * SOFT_BYTES;
pub(super) const MAX_AGE: Duration = Duration::from_secs(5 * 60);
pub(crate) const FORMAT_VERSION: u8 = 1;

#[derive(Default)]
pub(super) struct Metrics {
    pub append_bytes: AtomicU64,
    pub checkpoint_bytes: AtomicU64,
    pub syncs: AtomicU64,
}

fn write(file: &mut File, mut bytes: &[u8], counter: &AtomicU64) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = file.write(bytes)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        counter.fetch_add(n as u64, Ordering::Relaxed);
        bytes = &bytes[n..];
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Position {
    version: u8,
    epoch: Uuid,
    seq: u64,
    #[serde(default)]
    checkpoint_at_ms: u64,
}

// All durable maps participate, including deletions caused by retention pruning.
#[derive(Serialize, Deserialize)]
struct Delta(BTreeMap<String, BTreeMap<String, Option<Value>>>);
impl Delta {
    fn between(before: &State, after: &State) -> io::Result<Self> {
        let mut delta = BTreeMap::new();
        Self::map_changes_by(&mut delta, "jobs", &before.jobs, &after.jobs, shared_eq)?;
        Self::map_changes(&mut delta, "snapshots", &before.snapshots, &after.snapshots)?;
        Self::map_changes(
            &mut delta,
            "snapshot_used_at_ms",
            &before.snapshot_used_at_ms,
            &after.snapshot_used_at_ms,
        )?;
        Ok(Self(delta))
    }

    fn map_changes<K: Ord + ToString, V: PartialEq + Serialize>(
        delta: &mut BTreeMap<String, BTreeMap<String, Option<Value>>>,
        name: &str,
        before: &BTreeMap<K, V>,
        after: &BTreeMap<K, V>,
    ) -> io::Result<()> {
        Self::map_changes_by(delta, name, before, after, PartialEq::eq)
    }

    fn map_changes_by<K: Ord + ToString, V: Serialize>(
        delta: &mut BTreeMap<String, BTreeMap<String, Option<Value>>>,
        name: &str,
        before: &BTreeMap<K, V>,
        after: &BTreeMap<K, V>,
        equal: impl Fn(&V, &V) -> bool,
    ) -> io::Result<()> {
        let mut changes = BTreeMap::new();
        // Compare stored records without allocating JSON trees for unchanged entries.
        for (key, value) in after {
            if !before.get(key).is_some_and(|old| equal(old, value)) {
                changes.insert(
                    key.to_string(),
                    Some(serde_json::to_value(value).map_err(io::Error::other)?),
                );
            }
        }
        for key in before.keys() {
            if !after.contains_key(key) {
                changes.insert(key.to_string(), None);
            }
        }
        if !changes.is_empty() {
            delta.insert(name.to_owned(), changes);
        }
        Ok(())
    }
    fn apply(self, state: &mut Value) -> io::Result<()> {
        for (name, changes) in self.0 {
            // Older versions also saved "verified_tips", which this one doesn't read.
            if !["jobs", "snapshots", "snapshot_used_at_ms", "verified_tips"]
                .contains(&name.as_str())
            {
                return Err(invalid("unknown journal map"));
            }
            let map = state
                .as_object_mut()
                .ok_or_else(|| invalid("invalid checkpoint"))?
                .entry(name)
                .or_insert_with(|| Value::Object(Default::default()))
                .as_object_mut()
                .ok_or_else(|| invalid("invalid journal map"))?;
            for (key, value) in changes {
                if let Some(value) = value {
                    map.insert(key, value);
                } else {
                    map.remove(&key);
                }
            }
        }
        Ok(())
    }
}

fn shared_eq<T: PartialEq>(before: &Arc<T>, after: &Arc<T>) -> bool {
    // Job's serialized equality omits migration bookkeeping and is not Eq, so
    // Arc's PartialEq implementation does not skip comparisons for shared jobs.
    Arc::ptr_eq(before, after) || before == after
}

#[derive(Serialize, Deserialize)]
struct Frame {
    epoch: Uuid,
    seq: u64,
    delta: Delta,
}
struct Segment {
    path: PathBuf,
    first: u64,
    bytes: u64,
}

pub(super) struct Journal {
    position: Position,
    checkpoint_seq: u64,
    file: File,
    segments: Vec<Segment>,
    pub last_checkpoint: Instant,
    pub poisoned: bool,
}

pub(super) enum Backend {
    Legacy,
    Journal(Journal),
}
impl Backend {
    pub fn pending(&self) -> bool {
        matches!(self, Self::Journal(j) if j.position.seq != j.checkpoint_seq)
    }
    pub fn bytes(&self) -> u64 {
        match self {
            Self::Legacy => 0,
            Self::Journal(j) => j.segments.iter().map(|s| s.bytes).sum(),
        }
    }
    pub fn due(&self) -> bool {
        match self {
            Self::Legacy => false,
            Self::Journal(j) => {
                self.pending()
                    && (self.bytes() >= SOFT_BYTES || j.last_checkpoint.elapsed() >= MAX_AGE)
            }
        }
    }
    pub fn append(
        &mut self,
        root: &Path,
        before: &State,
        after: &State,
        metrics: &Metrics,
    ) -> io::Result<()> {
        let Self::Journal(j) = self else {
            return snapshot(root, after, None, metrics);
        };
        if j.poisoned {
            return Err(io::Error::other(
                "storage journal requires reopening after failed append",
            ));
        }
        let delta = Delta::between(before, after)?;
        j.append_delta(delta, metrics)
    }
}

impl Journal {
    fn append_delta(&mut self, delta: Delta, metrics: &Metrics) -> io::Result<()> {
        if delta.0.is_empty() {
            return Ok(());
        }
        let seq = self
            .position
            .seq
            .checked_add(1)
            .ok_or_else(|| invalid("journal sequence exhausted"))?;
        let payload = serde_json::to_vec(&Frame {
            epoch: self.position.epoch,
            seq,
            delta,
        })
        .map_err(io::Error::other)?;
        let mut bytes = format!("{:x}\t", Sha256::digest(&payload)).into_bytes();
        bytes.extend(payload);
        bytes.push(b'\n');
        let old_len = self.segments.last().unwrap().bytes;
        let result = write(&mut self.file, &bytes, &metrics.append_bytes)
            .and_then(|()| self.file.sync_all());
        if let Err(error) = result {
            // Never put a valid later frame behind an uncertain append.
            if self
                .file
                .set_len(old_len)
                .and_then(|()| self.file.seek(SeekFrom::Start(old_len)))
                .and_then(|_| self.file.sync_all())
                .is_err()
            {
                self.poisoned = true;
            }
            return Err(error);
        }
        metrics.syncs.fetch_add(1, Ordering::Relaxed);
        self.position.seq = seq;
        self.segments.last_mut().unwrap().bytes += bytes.len() as u64;
        Ok(())
    }
}

pub(super) fn snapshot(
    root: &Path,
    state: &State,
    position: Option<&Position>,
    metrics: &Metrics,
) -> io::Result<()> {
    write_snapshot(root, &serialize_snapshot(state, position)?, metrics)
}

pub(super) fn serialize_snapshot(
    state: &State,
    position: Option<&Position>,
) -> io::Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Checkpoint<'a> {
        #[serde(flatten)]
        state: &'a State,
        #[serde(rename = "_journal", skip_serializing_if = "Option::is_none")]
        position: Option<&'a Position>,
    }
    serde_json::to_vec(&Checkpoint { state, position }).map_err(io::Error::other)
}

pub(super) fn write_snapshot(root: &Path, bytes: &[u8], metrics: &Metrics) -> io::Result<()> {
    let path = root.join("state.tmp");
    let mut file = File::create(&path)?;
    write(&mut file, bytes, &metrics.checkpoint_bytes)?;
    file.sync_all()?;
    drop(file);
    local_files::replace(&path, &root.join("state.json"))?;
    metrics.syncs.fetch_add(2, Ordering::Relaxed);
    Ok(())
}

fn create_segment(root: &Path, epoch: Uuid, first: u64) -> io::Result<(File, Segment)> {
    let name = format!("journal-{epoch}-{first:020}.jsonl");
    let file = local_files::create_durable(root, &name)?;
    Ok((
        file,
        Segment {
            path: root.join(name),
            first,
            bytes: 0,
        },
    ))
}

enum OpenMode {
    Initialize,
    Existing,
}

enum CheckpointError {
    Read(io::Error),
    Decode(serde_json::Error),
    UnsupportedVersion(u8),
}

impl From<CheckpointError> for io::Error {
    fn from(error: CheckpointError) -> Self {
        match error {
            CheckpointError::Read(error) => error,
            CheckpointError::Decode(error) => StoreDamage::CheckpointNotJson.json_error(error),
            CheckpointError::UnsupportedVersion(version) => {
                let damage = if version > FORMAT_VERSION {
                    StoreDamage::NewerFormat(version)
                } else {
                    StoreDamage::CheckpointNotJson
                };
                damage.error("unsupported storage journal version")
            }
        }
    }
}

fn read_checkpoint(
    root: &Path,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<(Value, Option<Position>), CheckpointError> {
    let file = open(&root.join("state.json")).map_err(CheckpointError::Read)?;
    let value: Value =
        serde_json::from_reader(BufReader::new(file)).map_err(CheckpointError::Decode)?;
    let position = value
        .get("_journal")
        .cloned()
        .map(serde_json::from_value::<Position>)
        .transpose()
        .map_err(CheckpointError::Decode)?;
    if let Some(position) = &position {
        if position.version != FORMAT_VERSION {
            return Err(CheckpointError::UnsupportedVersion(position.version));
        }
    }
    Ok((value, position))
}

fn decode_state(value: Value) -> io::Result<State> {
    serde_json::from_value(value).map_err(|error| StoreDamage::CheckpointNotJson.json_error(error))
}

fn open_store_file(path: &Path, damage: StoreDamage) -> io::Result<File> {
    // Neither startup nor doctor should follow links or block on a FIFO.
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(damage.error("not a regular store file"));
    }
    File::open(path)
}

pub(super) fn missing_checkpoint() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "storage checkpoint state.json is missing; verify the store root and preserve any journal segments for recovery",
    )
}

pub(super) fn open(root: &Path, metrics: &Arc<Metrics>) -> io::Result<(State, Backend)> {
    open_with_mode(root, metrics, OpenMode::Initialize)
}

pub(super) fn open_existing(root: &Path, metrics: &Arc<Metrics>) -> io::Result<(State, Backend)> {
    open_with_mode(root, metrics, OpenMode::Existing)
}

fn open_with_mode(
    root: &Path,
    metrics: &Arc<Metrics>,
    mode: OpenMode,
) -> io::Result<(State, Backend)> {
    let (mut value, position) = match read_checkpoint(root, |path| {
        open_store_file(path, StoreDamage::CheckpointNotJson)
    }) {
        Ok(checkpoint) => checkpoint,
        Err(CheckpointError::Read(e)) if e.kind() == io::ErrorKind::NotFound => match mode {
            OpenMode::Initialize => {
                if let Some(kept) = set_records_aside(root)? {
                    tracing::warn!(path = %kept.display(), "the job store's state.json is missing; kept its journal in another folder and began a new store");
                }
                (
                    serde_json::to_value(State::default()).map_err(io::Error::other)?,
                    None,
                )
            }
            OpenMode::Existing => return Err(missing_checkpoint()),
        },
        Err(e) => return Err(e.into()),
    };
    if let Some(position) = position {
        let checkpoint_seq = position.seq;
        let replay = replay(root, &mut value, position, |path| {
            open_store_file(path, StoreDamage::JournalCorrupt)
        })?;
        // Validate the full state before recovery can truncate or remove any files.
        let state = decode_state(value)?;
        Ok((
            state,
            Backend::Journal(recover(root, replay, checkpoint_seq)?),
        ))
    } else {
        let state = decode_state(value)?;
        // An old writer drops unknown checkpoint metadata. Its JSON is authoritative;
        // stale journal epochs must never be replayed over its subsequent changes.
        let epoch = Uuid::now_v7();
        let migrated = (|| {
            let (file, segment) = create_segment(root, epoch, 1)?;
            let position = Position {
                version: FORMAT_VERSION,
                epoch,
                seq: 0,
                checkpoint_at_ms: super::now_ms(),
            };
            snapshot(root, &state, Some(&position), metrics)?;
            if let Err(error) = remove_other_epochs(root, epoch) {
                tracing::warn!(%error, "could not remove obsolete storage journal epochs");
            }
            Ok::<_, io::Error>(Backend::Journal(Journal {
                position,
                checkpoint_seq: 0,
                file,
                segments: vec![segment],
                last_checkpoint: Instant::now(),
                poisoned: false,
            }))
        })();
        let backend = migrated.unwrap_or_else(|error| {
            tracing::warn!(%error, "journal migration failed; continuing with synchronous JSON storage");
            Backend::Legacy
        });
        Ok((state, backend))
    }
}

fn segments(root: &Path, epoch: Uuid) -> io::Result<Vec<Segment>> {
    let prefix = format!("journal-{epoch}-");
    let mut segments = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(first) = name
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".jsonl"))
        {
            let first = first
                .parse()
                .map_err(|_| StoreDamage::JournalCorrupt.error("invalid journal segment name"))?;
            segments.push(Segment {
                path: entry.path(),
                first,
                bytes: entry.metadata()?.len(),
            });
        }
    }
    segments.sort_by_key(|s| s.first);
    Ok(segments)
}

struct Replay {
    position: Position,
    segments: Vec<Segment>,
    torn_tail: bool,
}

fn replay(
    root: &Path,
    value: &mut Value,
    mut position: Position,
    open: impl Fn(&Path) -> io::Result<File>,
) -> io::Result<Replay> {
    let checkpoint_seq = position.seq;
    let mut segments = segments(root, position.epoch)?;
    let count = segments.len();
    let mut torn_tail = false;
    for (index, segment) in segments.iter_mut().enumerate() {
        if segment.first <= checkpoint_seq {
            continue;
        }
        if segment.first
            != position
                .seq
                .checked_add(1)
                .ok_or_else(|| StoreDamage::JournalCorrupt.error("journal sequence exhausted"))?
        {
            return Err(StoreDamage::JournalCorrupt.error("gap between journal segments"));
        }
        let mut reader = BufReader::new(open(&segment.path)?);
        let mut valid = 0;
        // Read only the observed prefix; an append may finish during the scan.
        while let Some((length, valid_checksum)) =
            scan::frame(&mut reader.by_ref().take(segment.bytes - valid))?
        {
            let end = valid + length;
            let last = index + 1 == count && end == segment.bytes;
            if !valid_checksum {
                if !last {
                    return Err(StoreDamage::JournalCorrupt.error("corrupt interior journal frame"));
                }
                torn_tail = true;
                break;
            }
            // Verify before applying. A second pass parses only this frame,
            // without allocating bytes for either the frame or the segment.
            reader.seek(SeekFrom::Start(valid + 65))?;
            let frame: Frame = serde_json::from_reader(reader.by_ref().take(length - 66))
                .map_err(|error| StoreDamage::JournalCorrupt.json_error(error))?;
            if frame.epoch != position.epoch || Some(frame.seq) != position.seq.checked_add(1) {
                return Err(StoreDamage::JournalCorrupt.error("journal epoch or sequence mismatch"));
            }
            frame
                .delta
                .apply(value)
                .map_err(|error| StoreDamage::JournalCorrupt.error(error))?;
            position.seq = frame.seq;
            valid = end;
            reader.seek(SeekFrom::Start(valid))?;
        }
        segment.bytes = valid;
    }
    if position.seq == u64::MAX && segments.last().is_none_or(|s| s.first <= checkpoint_seq) {
        return Err(StoreDamage::JournalCorrupt.error("journal sequence exhausted"));
    }
    Ok(Replay {
        position,
        segments,
        torn_tail,
    })
}

fn recover(root: &Path, replay: Replay, checkpoint_seq: u64) -> io::Result<Journal> {
    let Replay {
        position,
        mut segments,
        torn_tail,
    } = replay;
    if torn_tail {
        let segment = segments
            .last()
            .expect("a torn tail belongs to the last segment");
        let file = OpenOptions::new().write(true).open(&segment.path)?;
        file.set_len(segment.bytes)?;
        file.sync_all()?;
    }
    let file = if let Some(segment) = segments.last().filter(|s| s.first > checkpoint_seq) {
        local_files::open_to_append(&segment.path)?
    } else {
        let first = position
            .seq
            .checked_add(1)
            .ok_or_else(|| invalid("journal sequence exhausted"))?;
        let (file, segment) = create_segment(root, position.epoch, first)?;
        segments.push(segment);
        file
    };
    let age = Duration::from_millis(super::now_ms().saturating_sub(position.checkpoint_at_ms))
        .min(MAX_AGE);
    let mut journal = Journal {
        position,
        checkpoint_seq,
        file,
        segments,
        last_checkpoint: Instant::now() - age,
        poisoned: false,
    };
    journal.remove_covered(root)?;
    Ok(journal)
}

impl Journal {
    #[cfg(test)]
    pub fn set_append_readonly(&mut self, readonly: bool) {
        self.file = OpenOptions::new()
            .read(true)
            .append(!readonly)
            .open(&self.segments.last().unwrap().path)
            .unwrap();
        self.poisoned = false;
    }
    pub fn begin_checkpoint(&mut self, root: &Path) -> io::Result<Option<Position>> {
        if self.poisoned {
            return Err(io::Error::other(
                "cannot checkpoint an uncertain journal append",
            ));
        }
        if self.position.seq == self.checkpoint_seq {
            self.remove_covered(root)?;
            self.last_checkpoint = Instant::now();
            return Ok(None);
        }
        // Rotate before releasing the state mutex. New transitions go only to
        // the suffix, so publishing the captured snapshot never rewrites them.
        if self.segments.last().unwrap().bytes != 0 {
            let first = self
                .position
                .seq
                .checked_add(1)
                .ok_or_else(|| invalid("journal sequence exhausted"))?;
            let (file, segment) = match create_segment(root, self.position.epoch, first) {
                Ok(segment) => segment,
                Err(error) => {
                    // Creation may have left an empty segment on disk. Do not
                    // append later sequences to the old segment behind it.
                    self.poisoned = true;
                    return Err(error);
                }
            };
            self.file = file;
            self.segments.push(segment);
        }
        let mut position = self.position.clone();
        position.checkpoint_at_ms = super::now_ms();
        Ok(Some(position))
    }
    pub fn finish_checkpoint(&mut self, root: &Path, position: &Position) -> io::Result<()> {
        self.checkpoint_seq = position.seq;
        self.last_checkpoint = Instant::now();
        self.remove_covered(root)
    }
    fn remove_covered(&mut self, root: &Path) -> io::Result<()> {
        let mut error = None;
        self.segments.retain(|s| {
            if s.first > self.checkpoint_seq {
                return true;
            }
            match fs::remove_file(&s.path) {
                Ok(()) => false,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => {
                    error = Some(e);
                    true
                }
            }
        });
        // Recovery skips a covered segment that a power cut brings back.
        local_files::sync_folder(root)?;
        error.map_or(Ok(()), Err)
    }
}

/// The journal segments that hold records. A first start that failed can leave
/// an empty segment without a checkpoint; that one holds nothing worth keeping.
fn segments_with_records(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if segment_epoch(&entry.file_name()).is_some() {
            let metadata = entry.metadata()?;
            if metadata.is_file() && metadata.len() > 0 {
                found.push(entry.path());
            }
        }
    }
    Ok(found)
}

/// What the name of a folder with set-aside records begins with. The time, and
/// a number if that name is taken, follows.
fn kept_prefix(root: &Path) -> OsString {
    let mut name = root.file_name().unwrap_or_default().to_owned();
    name.push(".kept-");
    name
}

/// Moves journal segments with records to a new folder beside the store and
/// says where. Without their checkpoint they can't be replayed, but they may be
/// all that is left of running jobs and undelivered cancels, and beginning a new
/// store removes the segments of every other one. Nothing deletes the folder:
/// `ck doctor` names it, and its owner decides.
fn set_records_aside(root: &Path) -> io::Result<Option<PathBuf>> {
    let segments = segments_with_records(root)?;
    if segments.is_empty() {
        return Ok(None);
    }
    let mut name = kept_prefix(root);
    // Windows allows no colon in a file name.
    name.push(super::history::utc(super::now_ms())?.1.replace(':', "-"));
    let mut number = 1;
    let kept = loop {
        let mut name = name.clone();
        if number > 1 {
            name.push(format!("-{number}"));
        }
        let kept = root.with_file_name(name);
        match fs::create_dir(&kept) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
            result => break result.map(|()| kept)?,
        }
    };
    for segment in segments {
        fs::rename(&segment, kept.join(segment.file_name().unwrap_or_default()))?;
    }
    local_files::sync_folder(&kept)?;
    if let Some(parent) = kept.parent().filter(|parent| parent.is_dir()) {
        local_files::sync_folder(parent)?;
    }
    local_files::sync_folder(root)?;
    Ok(Some(kept))
}

/// The newest folder with records that were set aside from this store.
pub(crate) fn kept_records(root: &Path) -> io::Result<Option<PathBuf>> {
    let Some(parent) = root.parent() else {
        return Ok(None);
    };
    let prefix = kept_prefix(root);
    let mut newest: Option<PathBuf> = None;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let is_kept = entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(prefix.as_encoded_bytes());
        if is_kept && entry.file_type()?.is_dir() {
            newest = newest.max(Some(entry.path()));
        }
    }
    Ok(newest)
}

// Tests inspect bytes already on disk at the network-effect boundary, not a
// clone of the live in-memory state or a shutdown-generated checkpoint.
#[cfg(test)]
pub(crate) fn durable_value(root: &Path) -> io::Result<Value> {
    let mut value: Value =
        serde_json::from_slice(&fs::read(root.join("state.json"))?).map_err(io::Error::other)?;
    if let Some(position) = value.get("_journal").cloned() {
        replay(
            root,
            &mut value,
            serde_json::from_value(position).map_err(io::Error::other)?,
            |path| File::open(path),
        )?;
    }
    Ok(value)
}

/// The epoch in the name of a journal segment. None for every other file.
fn segment_epoch(name: &OsStr) -> Option<Uuid> {
    let (epoch, sequence) = name
        .to_str()?
        .strip_prefix("journal-")?
        .strip_suffix(".jsonl")?
        .rsplit_once('-')?;
    sequence.parse::<u64>().ok()?;
    Uuid::parse_str(epoch).ok()
}

fn remove_other_epochs(root: &Path, epoch: Uuid) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if segment_epoch(&entry.file_name()).is_some_and(|old| old != epoch) {
            fs::remove_file(entry.path())?;
        }
    }
    // Recovery reads only the checkpoint's own epoch, so it also ignores an old
    // one that a power cut brings back.
    local_files::sync_folder(root)
}
