//! Local installation of returned files, bounded by the submitting checkout.
use cortexkit_exec_remote_types as shared;
use motor_protocol::Uuid;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Seek, Write},
    path::{Component, Path, PathBuf},
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as disk;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as disk;

const NOT_REGULAR: &str = "destination is not a regular file (symlinks are refused)";

/// The SHA-256 of each return path's local file when the job got its copy of the
/// folder. A path without an entry had no file, or nothing is known about it:
/// either way a file found there later is somebody's work.
pub(super) type Before = BTreeMap<String, String>;

/// Reads the return paths whole, so call it from a blocking thread, and before
/// the job is submitted: an edit made while ck-motor copies the folder must
/// count as a change, whether or not the copy has it.
pub(super) fn before(root: &Path, paths: &[String]) -> Before {
    let read = |path: &String| -> Option<String> {
        let relative = relative_path(root, Path::new(path)).ok()?;
        digest(disk::open(root, relative).ok()??).ok()
    };
    // A path can be named twice, also spelled differently.
    let mut known = BTreeMap::<&Path, Option<String>>::new();
    paths
        .iter()
        .filter_map(|path| {
            let digest = known.entry(Path::new(path)).or_insert_with(|| read(path));
            Some((path.clone(), digest.clone()?))
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    /// How many files this thread has read whole.
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn digest(mut file: File) -> io::Result<String> {
    #[cfg(test)]
    READS.set(READS.get() + 1);
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&buffer[..read]);
    }
}

pub(super) struct Returns {
    root: Option<PathBuf>,
    /// The folder of the job, also if it isn't there any more.
    folder: Option<PathBuf>,
    before: Before,
    requested: Vec<String>,
    /// Whether the request or ck-motor said which files the job asked for. The
    /// server's own list never counts: its names lead into the checkout.
    listed: bool,
    /// Whether the server sent files that nobody named.
    unlisted_files: bool,
    from_run: bool,
    workspace_from_job: bool,
    cap: u64,
    assembler: Option<motor_protocol::ReturnAssembler>,
    chunks: Vec<Option<Staged>>,
    result: Option<Vec<Result<Staged, String>>>,
    invalid: Option<String>,
}

impl Returns {
    pub(super) fn new(root: Option<PathBuf>, requested: Option<Vec<String>>, cap: u64) -> Self {
        Self {
            folder: root.clone(),
            root,
            before: Before::new(),
            from_run: requested.is_some(),
            listed: requested.is_some(),
            unlisted_files: false,
            workspace_from_job: false,
            requested: requested.unwrap_or_default(),
            cap,
            assembler: None,
            chunks: Vec::new(),
            result: None,
            invalid: None,
        }
    }

    /// What [`before`] read. Without it, as on a later attach, every local file
    /// with other contents counts as changed.
    pub(super) fn with_before(mut self, before: Before) -> Self {
        self.before = before;
        self
    }

    pub(super) fn requested(&mut self, paths: Vec<String>) {
        if !self.listed && paths.len() <= 64 {
            self.requested = paths;
            self.listed = true;
        }
    }

    pub(super) fn job_cap(&mut self, cap: u64) {
        if !self.from_run && self.assembler.is_none() && cap <= shared::RETURN_LARGE_MAX_BYTES_CAP {
            self.cap = cap;
        }
    }

    pub(super) fn job_workspace(&mut self, workspace: &str) {
        if self.from_run || self.workspace_from_job {
            return;
        }
        self.workspace_from_job = true;
        self.folder = Some(workspace.into());
        self.root = super::workspace_root(Some(Path::new(workspace)))
            .ok()
            .filter(|root| root == Path::new(workspace));
    }

    pub(super) fn restart(&mut self) {
        // A reattachment replays all pieces of the files. Discard incomplete assembly,
        // and install only after the terminal so a replay never writes twice.
        self.assembler = None;
        self.chunks.clear();
        self.result = None;
        self.invalid = None;
    }

    /// Whether files can come. The first record of a stream says which, so without it
    /// an older ck-motor sent the stream.
    fn expects_files(&mut self) -> bool {
        self.unlisted_files |= !self.listed;
        !self.requested.is_empty()
    }

    pub(super) fn chunk(&mut self, chunk: &shared::ReturnChunk) {
        if !self.expects_files() || self.invalid.is_some() {
            return;
        }
        let assembler = self.assembler.get_or_insert_with(|| {
            self.chunks = (0..self.requested.len()).map(|_| None).collect();
            motor_protocol::ReturnAssembler::new(&self.requested, self.cap)
        });
        match assembler.accept_chunk(chunk) {
            Ok(bytes) => {
                let index = chunk.path_index as usize;
                let written = (|| {
                    if self.chunks[index].is_none() {
                        self.chunks[index] = Some(Staged::new(self.root.as_deref())?);
                    }
                    self.chunks[index].as_mut().unwrap().write(bytes)
                })();
                if let Err(error) = written {
                    self.invalid = Some(error);
                }
            }
            Err(error) => self.invalid = Some(format!("read_error ({error})")),
        }
        if self.invalid.is_some() {
            self.chunks.clear();
            self.result = None;
        }
    }

    pub(super) fn manifest(&mut self, manifest: &shared::ReturnManifest, last_output_seq: u64) {
        if !self.expects_files() || self.invalid.is_some() {
            return;
        }
        let started = self.assembler.take();
        let assembler = || motor_protocol::ReturnAssembler::new(&self.requested, self.cap);
        let verified = if manifest
            .files
            .iter()
            .any(|entry| entry.cause() == Some(&shared::ReturnPathsFailureCause::Expired))
        {
            // The runner keeps returned files for an hour, which can end between
            // two pieces of a replay. The pieces that came before are no use then,
            // and the manifest still has to account for all of them.
            self.chunks.clear();
            assembler().finish_expired_replay(manifest, last_output_seq)
        } else {
            started.unwrap_or_else(assembler).finish(manifest)
        };
        match verified {
            Ok(verified) => {
                self.result = Some(
                    verified
                        .into_iter()
                        .map(|entry| match entry.outcome() {
                            shared::ReturnManifestOutcome::Returned { size, sha256 } => {
                                let mut staged = self
                                    .chunks
                                    .get_mut(entry.path_index() as usize)
                                    .and_then(Option::take)
                                    .map(Ok)
                                    .unwrap_or_else(|| Staged::new(self.root.as_deref()))?;
                                if staged.size != *size
                                    || format!("{:x}", staged.hash.clone().finalize()) != *sha256
                                {
                                    return Err("read_error (staging digest mismatch)".into());
                                }
                                staged.file.rewind().map_err(|e| {
                                    format!("read_error (could not rewind staging file: {e})")
                                })?;
                                staged.executable =
                                    manifest.files[entry.path_index() as usize].executable();
                                Ok(staged)
                            }
                            shared::ReturnManifestOutcome::Failed { cause, .. } => {
                                Err(String::from(cause.clone()))
                            }
                            _ => Err("read_error (unknown manifest outcome)".into()),
                        })
                        .collect(),
                );
            }
            Err(error) => self.invalid = Some(format!("read_error ({error})")),
        }
        self.chunks.clear();
    }

    pub(super) fn legacy(&mut self, result: &shared::ReturnResult) {
        if !self.expects_files() {
            return;
        }
        if let Some(files) = result.returned_files() {
            let total: u64 = files.iter().map(|file| file.data().len() as u64).sum();
            if total > self.cap.min(shared::RETURN_MAX_BYTES_CAP) {
                self.invalid = Some("over_cap".into());
                return;
            }
            self.result = Some(
                self.requested
                    .iter()
                    .map(|path| {
                        let file = files
                            .iter()
                            .find(|file| file.path() == path)
                            .ok_or_else(|| "missing".to_string())?;
                        if format!("{:x}", Sha256::digest(file.data())) != file.sha256() {
                            return Err("read_error (digest mismatch)".into());
                        }
                        let mut staged = Staged::new(self.root.as_deref())?;
                        staged.write(file.data())?;
                        staged.file.rewind().map_err(|e| {
                            format!("read_error (could not rewind staging file: {e})")
                        })?;
                        staged.executable = file.executable();
                        Ok(staged)
                    })
                    .collect(),
            );
        } else if let Some(failure) = result.return_paths_failed() {
            self.invalid = Some(String::from(failure.cause().clone()));
        }
    }

    /// Puts the returned files in place and says for each what happened to it.
    /// Comparing and writing them can take a while, so it happens on a blocking
    /// thread.
    pub(super) async fn finish(&mut self, job: Uuid, err: &mut dyn Write) {
        if std::mem::take(&mut self.unlisted_files) {
            let _ = writeln!(
                err,
                "ck motor attach: the server sent files, but ck-motor doesn't say which ones the \
                 job asked for, so none was written; run `ck upgrade`, then attach again"
            );
        }
        let delivery = self.delivery(job);
        if delivery.files.is_empty() {
            return;
        }
        match tokio::task::spawn_blocking(move || delivery.install()).await {
            Ok(lines) => {
                for line in lines {
                    let _ = writeln!(err, "{line}");
                }
            }
            Err(error) => {
                let _ = writeln!(
                    err,
                    "ck motor run: writing the returned files failed: {error}"
                );
            }
        }
    }

    fn delivery(&mut self, job: Uuid) -> Delivery {
        let results = self.result.take().unwrap_or_else(|| {
            self.requested
                .iter()
                .map(|_| Err("read_error (no return result received)".into()))
                .collect()
        });
        let files = self
            .requested
            .iter()
            .zip(results)
            .map(|(path, result)| {
                let result = match &self.invalid {
                    Some(cause) => Err(cause.clone()),
                    None => result,
                };
                (path.clone(), self.before.get(path).cloned(), result)
            })
            .collect();
        Delivery {
            root: self.root.clone(),
            folder: self.folder.clone(),
            job,
            files,
        }
    }
}

/// Returned files on their way to the local checkout, each with the SHA-256 of
/// the local file from before the job.
struct Delivery {
    root: Option<PathBuf>,
    folder: Option<PathBuf>,
    job: Uuid,
    files: Vec<(String, Option<String>, Result<Staged, String>)>,
}

impl Delivery {
    /// Returns the lines for stderr.
    fn install(self) -> Vec<String> {
        let job = self.job;
        let Some(root) = self.root.filter(|root| root.is_dir()) else {
            return folder_gone(self.folder.as_deref(), job, &self.files);
        };
        // Where the files that were delivered so far are, for a path that was
        // named twice.
        let mut delivered = BTreeMap::<PathBuf, Option<PathBuf>>::new();
        self.files
            .into_iter()
            .map(|(path, before, staged)| {
                let result = staged.and_then(|mut staged| {
                    if let Some(beside) = delivered.get(Path::new(&path)) {
                        return Ok((staged.size, beside.clone()));
                    }
                    let beside =
                        deliver(&root, Path::new(&path), &mut staged, before, job)?;
                    delivered.insert(PathBuf::from(&path), beside.clone());
                    Ok((staged.size, beside))
                });
                match result {
                    Ok((size, None)) => format!("ck motor run: returned {path} ({size} bytes)"),
                    Ok((size, Some(beside))) => format!(
                        "ck motor run: kept your changed {path}; the returned file is beside it as {} ({size} bytes)",
                        beside.display()
                    ),
                    Err(cause) => {
                        let hint = match cause.as_str() {
                            "missing" => {
                                " (the job didn't create it, or it is outside the workspace)"
                            }
                            "not_regular" => " (the path does not name a regular file)",
                            "escape" => {
                                " (the path leaves the checkout or crosses a link or junction)"
                            }
                            "over_cap" => " (the returned files would exceed the byte limit)",
                            "frame_limit" => {
                                " (the return data would exceed the message size limit)"
                            }
                            "read_error" => " (the file could not be read or verified)",
                            "expired" => " (the runner no longer has the returned file)",
                            _ => "",
                        };
                        format!("ck motor run: not returned {path}: {cause}{hint}")
                    }
                }
            })
            .collect()
    }
}

/// The lines for files that can't be put anywhere, because the folder of the job
/// was moved or deleted. The server still has them for a while.
fn folder_gone(
    folder: Option<&Path>,
    job: Uuid,
    files: &[(String, Option<String>, Result<Staged, String>)],
) -> Vec<String> {
    let advice = match folder {
        Some(folder) => format!(
            "the job's folder {} isn't there any more. Move it back and run `ck motor attach {job}` once",
            folder.display()
        ),
        None => format!(
            "the job's folder isn't known. Run `ck motor attach {job}` in that folder"
        ),
    };
    let mut lines: Vec<_> = files
        .iter()
        .map(|(path, ..)| format!("ck motor run: not returned {path}"))
        .collect();
    lines.push(format!(
        "ck motor run: {advice}; the server keeps the files for an hour after the job's end"
    ));
    lines
}

/// How many edited copies of one returned file are kept side by side.
const MAX_COPIES: u32 = 20;

/// Puts a returned file at `path`, unless that would take away what somebody
/// wrote there since the job got its copy. Then it goes beside the local file,
/// and the result is where.
fn deliver(
    root: &Path,
    path: &Path,
    staged: &mut Staged,
    before: Option<String>,
    job: Uuid,
) -> Result<Option<PathBuf>, String> {
    let refused = |error: io::Error| format!("read_error (local write refused: {error})");
    let relative = relative_path(root, path)?;
    let returned = format!("{:x}", staged.hash.clone().finalize());
    let mode = shared::returned_file_mode(staged.executable, relative);
    if let Some(file) = disk::open(root, relative).map_err(refused)? {
        let metadata = file.metadata().map_err(refused)?;
        // Always read the file. A generator or a sync program can put other
        // contents of the same size there and keep the old time, and then this
        // is the only thing that shows the change.
        let local = digest(file).map_err(refused)?;
        if local == returned {
            if disk::has_mode(&metadata, mode) {
                return Ok(None);
            }
        } else if before.is_none_or(|before| before != local) {
            // Job numbers begin with the time, so jobs started within a minute
            // differ only towards the end.
            let label = format!(".returned-{}", &job.simple().to_string()[24..]);
            // An attach delivers the file again. Somebody may have edited the
            // copy from the first time, so only one with the same bytes is reused.
            for copy in 1..=MAX_COPIES {
                let mut name = path.file_name().unwrap_or_default().to_owned();
                name.push(&label);
                if copy > 1 {
                    name.push(format!("-{copy}"));
                }
                let beside = path.with_file_name(name);
                if let Some(file) =
                    disk::open(root, relative_path(root, &beside)?).map_err(refused)?
                {
                    let has_mode = disk::has_mode(&file.metadata().map_err(refused)?, mode);
                    if digest(file).map_err(refused)? != returned {
                        continue;
                    }
                    if has_mode {
                        return Ok(Some(beside));
                    }
                }
                install(root, &beside, &mut staged.file, staged.executable)?;
                return Ok(Some(beside));
            }
            return Err(format!(
                "read_error (you changed {MAX_COPIES} copies of the returned file)"
            ));
        }
    }
    install(root, path, &mut staged.file, staged.executable)?;
    Ok(None)
}

struct Staged {
    file: File,
    hash: Sha256,
    size: u64,
    executable: Option<bool>,
}

impl Staged {
    fn new(root: Option<&Path>) -> Result<Self, String> {
        let root = root.ok_or("read_error (the job's folder isn't there)")?;
        Ok(Self {
            file: disk::stage(root).map_err(|e| format!("read_error ({e})"))?,
            hash: Sha256::new(),
            size: 0,
            executable: None,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.file
            .write_all(bytes)
            .map_err(|e| format!("read_error ({e})"))?;
        self.hash.update(bytes);
        self.size += bytes.len() as u64;
        Ok(())
    }
}

/// Reject traversal rather than normalising it: the same spelling must remain
/// safe when directories are created or replaced while the job runs.
pub(super) fn relative_path<'a>(root: &Path, path: &'a Path) -> Result<&'a Path, &'static str> {
    let relative = path.strip_prefix(root).map_err(|_| "escape")?;
    if !path.is_absolute()
        || relative.as_os_str().is_empty()
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err("escape");
    }
    Ok(relative)
}

pub(super) fn install(
    root: &Path,
    path: &Path,
    mut data: impl io::Read,
    executable: Option<bool>,
) -> Result<(), String> {
    let relative = relative_path(root, path)?;
    disk::install(
        root,
        relative,
        &mut data,
        shared::returned_file_mode(executable, relative),
    )
    .map_err(|error| format!("read_error (local write refused: {error})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_cli_returns_use_disk_staging_and_install_only_after_terminal() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-large-returns");
        let root = scratch.path().canonicalize().unwrap();
        let destination = root.join("returned");
        std::fs::write(&destination, b"original").unwrap();
        let path = destination.to_string_lossy().into_owned();
        let mut returns = Returns::new(
            Some(root.clone()),
            None,
            shared::RETURN_CHUNKED_MAX_BYTES_CAP,
        )
        .with_before(before(&root, std::slice::from_ref(&path)));
        returns.requested(vec![path.clone()]);
        returns.job_cap(shared::RETURN_LARGE_MAX_BYTES_CAP);
        let id = motor_protocol::Uuid::now_v7();
        let bytes = vec![7; shared::RETURN_CHUNK_MAX_BYTES];
        let mut hash = Sha256::new();
        for i in 0..256u64 {
            returns.chunk(&shared::ReturnChunk::new(
                id,
                i + 1,
                0,
                i * bytes.len() as u64,
                shared::BytePayload(bytes.clone()),
            ));
            hash.update(&bytes);
        }
        assert!(returns.invalid.is_none());
        assert_eq!(
            returns.chunks[0]
                .as_ref()
                .unwrap()
                .file
                .metadata()
                .unwrap()
                .len(),
            134_217_728
        );
        assert_eq!(std::fs::read(&destination).unwrap(), b"original");
        let manifest = shared::ReturnManifest::new(
            id,
            257,
            vec![shared::ReturnManifestEntry::returned(
                path.clone(),
                134_217_728,
                format!("{:x}", hash.finalize()),
            )
            .with_chunks(256)],
            134_217_728,
            134_217_728,
        );
        returns.manifest(&manifest, 0);
        assert_eq!(std::fs::read(&destination).unwrap(), b"original");
        assert!(returns.delivery(id).install()[0].contains("134217728 bytes"));
        assert_eq!(std::fs::metadata(&destination).unwrap().len(), 134_217_728);
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            1,
            "staging files have no directory entries"
        );
    }

    #[test]
    fn a_local_file_is_read_once_before_and_once_after_the_job() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-return-reads");
        // Use the same spelling as the CLI. A Windows verbatim path treats
        // the slashes in `./returned` as file name characters.
        let root = crate::local_files::canonicalize(scratch.path()).unwrap();
        let destination = root.join("returned");
        std::fs::write(&destination, b"old").unwrap();
        let path = destination.to_str().unwrap().to_owned();
        let spelled = format!("{}/./returned", root.to_str().unwrap());
        assert_ne!(path, spelled);
        assert_eq!(destination, Path::new(&spelled));
        let paths = vec![path.clone(), path.clone(), spelled.clone()];
        READS.set(0);
        let before = before(&root, &paths);
        assert_eq!(READS.replace(0), 1);
        assert_eq!(before[&path], before[&spelled]);
        let mut returns = Returns::new(Some(root), Some(paths.clone()), 1024).with_before(before);
        let staged = || {
            let mut staged = Staged::new(returns.root.as_deref()).unwrap();
            staged.write(b"new").unwrap();
            staged.file.rewind().unwrap();
            Ok(staged)
        };
        returns.result = Some(paths.iter().map(|_| staged()).collect());
        let lines = returns.delivery(motor_protocol::Uuid::now_v7()).install();
        assert_eq!(READS.get(), 1);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| line.contains(": returned ")));
        assert_eq!(std::fs::read(destination).unwrap(), b"new");
    }

    #[test]
    fn reset_expiry_and_invalid_manifest_discard_cli_staging() {
        let scratch = cortexkit_test_support::ScratchDir::new("cli-return-reset");
        let root = scratch.path().canonicalize().unwrap();
        let destination = root.join("returned");
        let path = destination.to_string_lossy().into_owned();
        let id = motor_protocol::Uuid::now_v7();
        let mut returns = Returns::new(Some(root.clone()), Some(vec![path.clone()]), 134_217_728);
        let chunk = shared::ReturnChunk::new(id, 1, 0, 0, shared::BytePayload(b"discard".to_vec()));
        returns.chunk(&chunk);
        returns.restart();
        assert!(returns.chunks.is_empty());
        returns.chunk(&chunk);
        let manifest = shared::ReturnManifest::new(
            id,
            2,
            vec![shared::ReturnManifestEntry::failed(
                path.clone(),
                shared::ReturnPathsFailureCause::Expired,
            )
            .with_size(7)
            .with_chunks(1)],
            0,
            134_217_728,
        );
        returns.manifest(&manifest, 0);
        assert!(returns.chunks.is_empty());
        returns.delivery(id).install();
        assert!(!destination.exists());
        // The first of three pieces came before the runner deleted the file.
        for (seq, cause) in [(4, "expired"), (3, "read_error")] {
            returns.restart();
            returns.chunk(&chunk);
            let entry = shared::ReturnManifestEntry::failed(
                path.clone(),
                shared::ReturnPathsFailureCause::Expired,
            )
            .with_size(1_500_000)
            .with_chunks(3);
            let manifest = shared::ReturnManifest::new(id, seq, vec![entry], 0, 134_217_728);
            returns.manifest(&manifest, 0);
            let lines = returns.delivery(id).install();
            assert!(lines[0].contains(&format!(": {cause} (")), "{lines:?}");
            assert!(!destination.exists());
        }
        returns.restart();
        returns.chunk(&chunk);
        let bad = shared::ReturnManifest::new(
            id,
            2,
            vec![shared::ReturnManifestEntry::returned(path, 7, "0".repeat(64)).with_chunks(1)],
            7,
            134_217_728,
        );
        returns.manifest(&bad, 0);
        assert!(returns.chunks.is_empty());
        returns.delivery(id).install();
        assert!(!destination.exists());
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 0);
    }
}
