use crate::{
    local_files::{canonicalize, from_git, to_git},
    Config,
};
use motor_protocol::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::Mutex,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod index_modes;
pub(crate) mod letter_case;
pub(crate) mod named_ignored;

const INDEX_LOCK_WAIT: Duration = Duration::from_secs(10);
const INDEX_LOCK_POLL: Duration = Duration::from_millis(50);
const CHECKOUT_CHANGED: &str = "checkout changed during capture";
/// A snapshot's git steps normally finish well under a second. A much slower
/// one usually means large untracked, non-ignored files being hashed and
/// compressed into the caller's repository, so it is logged with its checkout.
const SLOW_GIT: Duration = Duration::from_secs(2);

#[cfg(test)]
thread_local! {
    /// How many Git commands this thread has made, for tests of what a step costs.
    pub(crate) static GIT_COMMANDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn command(path: &Path) -> Command {
    #[cfg(test)]
    GIT_COMMANDS.set(GIT_COMMANDS.get() + 1);
    let mut cmd = crate::child_process::low_priority_git();
    // Ignore ambient repository/index selectors and AFT's injected hook path.
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_KEY_0",
        "GIT_CONFIG_VALUE_0",
    ] {
        cmd.env_remove(name);
    }
    cmd.args(["--no-optional-locks", "-c", "pack.threads=4"]);
    // Windows limits most programs to 260 characters per path. Git can go beyond
    // it, but asks for this setting first.
    #[cfg(windows)]
    cmd.args(["-c", "core.longpaths=true"]);
    cmd.arg("-C").arg(path);
    cmd
}
pub(crate) fn output_bytes(cmd: &mut Command) -> io::Result<Vec<u8>> {
    let started = Instant::now();
    let result = cmd.output()?;
    let elapsed = started.elapsed();
    if elapsed >= SLOW_GIT {
        tracing::info!(
            elapsed_ms = elapsed.as_millis() as u64,
            command = ?cmd.get_args().collect::<Vec<_>>(),
            "slow git command"
        );
    }
    if !result.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&result.stderr).into_owned(),
        ));
    }
    Ok(result.stdout)
}
/// Runs a command that packs objects, once it is this job's turn.
fn packing_output(cmd: &mut Command) -> io::Result<String> {
    let _turn = crate::packing::turn()?;
    output(cmd)
}
fn output(cmd: &mut Command) -> io::Result<String> {
    Ok(String::from_utf8(output_bytes(cmd)?)
        .map_err(io::Error::other)?
        .trim()
        .into())
}
/// Runs Git with `input` on its standard input.
fn git_input(cmd: &mut Command, input: &[u8]) -> io::Result<std::process::Output> {
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("Git stdin was piped");
    thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let result = child.wait_with_output()?;
        let written = writer.join().expect("Git input writer panicked");
        if result.status.success() {
            written?;
        }
        Ok(result)
    })
}

pub(crate) fn git(path: &Path, args: &[&str]) -> io::Result<String> {
    output(command(path).args(args))
}
/// The one path that Git prints for `args`. Only the end of the line is taken
/// off: outside Windows a folder's name can end in a space.
pub(crate) fn git_path(path: &Path, args: &[&str]) -> io::Result<PathBuf> {
    let mut line =
        String::from_utf8(output_bytes(command(path).args(args))?).map_err(io::Error::other)?;
    if line.ends_with('\n') {
        line.pop();
    }
    Ok(line.into())
}
fn text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other("non-UTF8 repository path"))
}

/// Git's own reason, to put behind a check that failed: the first line of its
/// error, without control characters and not too long. For example, Git refuses a
/// folder that belongs to another account, and only its message says so.
fn git_says(error: &io::Error) -> String {
    const LONGEST: usize = 300;
    let text = error.to_string();
    let line = text.lines().map(str::trim).find(|line| !line.is_empty());
    let Some(line) = line else {
        return String::new();
    };
    let printable = |character: char| {
        if character.is_control() {
            ' '
        } else {
            character
        }
    };
    let mut said: String = line.chars().map(printable).take(LONGEST + 1).collect();
    if said.chars().count() > LONGEST {
        said = said.chars().take(LONGEST).collect::<String>() + "...";
    }
    format!(" (Git: {said})")
}

pub(crate) fn validate(key: &str, root: &str, cwd: &str) -> io::Result<()> {
    if !Path::new(key).is_absolute()
        || !Path::new(root).is_absolute()
        || !Path::new(cwd).is_absolute()
    {
        return Err(io::Error::other("paths must be absolute"));
    }
    let key = canonicalize(key).map_err(|_| io::Error::other("key cannot be canonicalized"))?;
    let root = canonicalize(root)
        .map_err(|_| io::Error::other("repository_root cannot be canonicalized"))?;
    let cwd = canonicalize(cwd).map_err(|_| io::Error::other("cwd cannot be canonicalized"))?;
    if !cwd.starts_with(&key) {
        return Err(io::Error::other("cwd is outside workspace key"));
    }
    if crate::child_process::find_git().is_none() {
        return Err(io::Error::other(
            "Git isn't installed on this computer, or ck-motor can't find it",
        ));
    }
    let canonical_git_path = |path: &Path, flag: &str, check: &str| {
        let found = git_path(path, &["rev-parse", "--path-format=absolute", flag])
            .map_err(|error| io::Error::other(format!("{check}{}", git_says(&error))))?;
        canonicalize(found).map_err(|_| io::Error::other(check.to_string()))
    };
    if canonical_git_path(&key, "--show-toplevel", "key has no repository toplevel")? != key {
        return Err(io::Error::other("key is not the worktree root"));
    }
    if canonical_git_path(
        &root,
        "--show-toplevel",
        "repository_root has no repository toplevel",
    )? != root
    {
        return Err(io::Error::other("repository_root is not a repository root"));
    }
    // Path containment alone also admits nested repositories and linked worktrees.
    // The command's checkout must be the one that will actually be snapshotted.
    let cwd_check = "cwd belongs to a different checkout than the workspace key";
    if canonical_git_path(&cwd, "--show-toplevel", cwd_check)? != key {
        return Err(io::Error::other(cwd_check));
    }
    let dir = canonical_git_path(&key, "--git-dir", "key has no git dir")?;
    let common = canonical_git_path(&key, "--git-common-dir", "key has no common dir")?;
    let stated = canonical_git_path(
        &root,
        "--git-common-dir",
        "repository_root has no common dir",
    )?;
    if common != stated || (key != root && dir == common) {
        return Err(io::Error::other(
            "not a linked worktree of the stated repository",
        ));
    }
    Ok(())
}

pub(crate) fn workspace_kind(config: &Config, key: &str) -> io::Result<WorkspaceKind> {
    let key = canonicalize(key)?;
    Ok(
        if config
            .worktree_roots
            .iter()
            .any(|root| canonicalize(root).is_ok_and(|root| key.starts_with(root)))
        {
            WorkspaceKind::Task
        } else {
            WorkspaceKind::Head
        },
    )
}

pub(crate) struct Spool(pub PathBuf);
impl Spool {
    pub fn new(parent: &Path, id: Uuid) -> io::Result<Self> {
        let path = parent.join(format!("transfer-{id}"));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    /// Deletes every leftover transfer folder. Call it only at startup, while
    /// this process holds the job store's exclusive lock and before it starts
    /// any upload, so no folder still in use can be removed.
    pub(crate) fn sweep(parent: &Path) -> io::Result<()> {
        let entries = match fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("transfer-"))
                && entry.file_type()?.is_dir()
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    fn clear_bundles(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.0)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let bundle = name
                .strip_prefix("bundle-")
                .map(|suffix| suffix.strip_suffix(".lock").unwrap_or(suffix));
            let dependency = name
                .strip_prefix("dependency-")
                .and_then(|suffix| suffix.strip_suffix(".git"));
            if !bundle.or(dependency).is_some_and(|index| {
                !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
            }) {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}
impl Drop for Spool {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Index(PathBuf);
impl Drop for Index {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(self.0.with_extension("lock"));
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub path: PathBuf,
    pub repository: String,
    pub head: String,
    pub commit: String,
    pub tree_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    common_git_dir: Option<PathBuf>,
    /// The untracked files in the snapshot. Checked once, when it is new.
    #[serde(skip)]
    untracked: Untracked,
    /// Committed files that have only one place on the caller's disk.
    #[serde(skip)]
    pub(crate) shared_files: Vec<letter_case::SharedFiles>,
}

impl Snapshot {
    pub(crate) fn git_dir(&self) -> &Path {
        self.common_git_dir
            .as_deref()
            .expect("a built or reopened snapshot has a Git common directory")
    }

    fn check_repository(&self) -> io::Result<()> {
        let dir = self.git_dir();
        if !dir.is_absolute() {
            return Err(io::Error::other(
                "saved Git common directory is not absolute",
            ));
        }
        match fs::metadata(dir.join("objects")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::other(RepositoryMissing {
                    checkout: self.path.clone(),
                    git_dir: dir.to_owned(),
                }));
            }
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        // Let normal Git discovery enforce ownership; --git-dir would bypass it
        // on some Git versions. Do not accept discovery of a parent repository.
        if !common_git_dir(dir).is_ok_and(|found| found == dir) {
            return Err(io::Error::other(format!(
                "cannot open the repository for checkout {}",
                self.path.display()
            )));
        }
        Ok(())
    }
}

fn common_git_dir(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other("repository path is not absolute"));
    }
    let common = git_path(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    canonicalize(common)
}

#[derive(Debug)]
pub(crate) struct RepositoryMissing {
    checkout: PathBuf,
    git_dir: PathBuf,
}

impl std::fmt::Display for RepositoryMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the repository for checkout {} no longer exists at {}",
            self.checkout.display(),
            self.git_dir.display(),
        )
    }
}
impl std::error::Error for RepositoryMissing {}

pub(crate) struct Snapshots {
    pub main: Snapshot,
    pub siblings: Vec<Snapshot>,
    pub spool: Spool,
    pub git_dependencies: BTreeMap<String, Vec<String>>,
    pub workspace_kind: WorkspaceKind,
    pub paths: Option<CapturedPaths>,
    /// The offered history of the captured commits, by those commits. It can take
    /// long to list, and a job that has to try another server needs it again.
    ancestry: Mutex<BTreeMap<Vec<String>, Vec<String>>>,
}

/// The checkout's and its repository's paths with symlinks resolved, read
/// while both still exist. Placement identifies a checkout by these paths, and
/// it can start after the caller has removed the checkout.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct CapturedPaths {
    pub workspace: String,
    pub repository_root: String,
}

impl CapturedPaths {
    pub(crate) fn resolve(key: &str, root: &str) -> Option<Self> {
        let resolve = |path| canonicalize(path).ok()?.to_str().map(str::to_owned);
        Some(Self {
            workspace: resolve(key)?,
            repository_root: resolve(root)?,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SnapshotCapture {
    main: Snapshot,
    siblings: Vec<Snapshot>,
    git_dependencies: BTreeMap<String, Vec<String>>,
    /// Those of `git_dependencies` that the job itself doesn't need. Always
    /// saved empty: older versions can't read a capture without the field, and
    /// they listed the default branch's dependencies here.
    tip_only_dependencies: BTreeSet<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_kind: Option<WorkspaceKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    paths: Option<CapturedPaths>,
}

impl SnapshotCapture {
    pub(crate) fn reopen(
        mut self,
        config: &Config,
        parent: &Path,
        id: Uuid,
    ) -> io::Result<Snapshots> {
        for snapshot in std::iter::once(&mut self.main).chain(&mut self.siblings) {
            if snapshot.common_git_dir.is_none() {
                snapshot.common_git_dir = Some(common_git_dir(&snapshot.path).map_err(|_| {
                    io::Error::other(format!(
                        "cannot find the repository for checkout {}",
                        snapshot.path.display()
                    ))
                })?);
            }
            snapshot.check_repository().map_err(|error| {
                io::Error::other(format!(
                    "saved snapshot commit {} is unavailable: {error}",
                    snapshot.commit
                ))
            })?;
            for commit in [&snapshot.head, &snapshot.commit] {
                if !valid_dependency_commit(commit)
                    || !git(snapshot.git_dir(), &["cat-file", "-t", commit])
                        .is_ok_and(|kind| kind == "commit")
                {
                    return Err(io::Error::other(format!(
                        "saved snapshot commit {commit} is unavailable in {}",
                        snapshot.path.display()
                    )));
                }
            }
        }
        let workspace_kind = match self.workspace_kind {
            Some(kind) => kind,
            None => workspace_kind(config, text(&self.main.path)?)?,
        };
        let paths = match self.paths {
            Some(paths) => Some(paths),
            None => CapturedPaths::resolve(text(&self.main.path)?, &self.main.repository),
        };
        self.git_dependencies.retain(|url, commits| {
            commits.retain(|commit| {
                !self
                    .tip_only_dependencies
                    .contains(&(url.clone(), commit.clone()))
            });
            !commits.is_empty()
        });
        Ok(Snapshots {
            main: self.main,
            siblings: self.siblings,
            spool: Spool::new(parent, id)?,
            git_dependencies: self.git_dependencies,
            workspace_kind,
            paths,
            ancestry: Mutex::default(),
        })
    }
}
#[derive(Debug)]
pub(crate) struct Failure {
    pub tree_hash: Option<String>,
    pub check: String,
}

// Allow incidental unignored build artifacts, but cap their total size so a
// snapshot cannot silently include large database copies.
pub(crate) const UNTRACKED_CONTENT_LIMIT: u64 = 2 * 1024 * 1024 * 1024;

// Exclude the root target entry and all its descendants regardless of Git
// tracking or ignore status; nested directories such as src/target are source.
fn runner_owned(name: &[u8]) -> bool {
    name == b"target" || name.starts_with(b"target/")
}

fn target_is_ignored(path: &Path) -> io::Result<bool> {
    let ignored = command(path)
        .args(["check-ignore", "--no-index", "--quiet", "--", "target"])
        .output()?;
    match ignored.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(io::Error::other(format!(
            "git check-ignore: {}",
            String::from_utf8_lossy(&ignored.stderr)
        ))),
    }
}

fn untracked_limit() -> u64 {
    #[cfg(test)]
    if let Some(limit) = TEST_UNTRACKED_LIMIT.get() {
        return limit;
    }
    UNTRACKED_CONTENT_LIMIT
}

#[cfg(test)]
thread_local! {
    static TEST_UNTRACKED_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// How much untracked content there is, and its three largest files.
#[derive(Clone, Default)]
struct Untracked {
    total: u64,
    largest: Vec<(u64, String)>,
}

impl Untracked {
    /// Counts a file of `checkout`, whose name is needed only for a sibling.
    fn add(&mut self, bytes: u64, checkout: &Path, sibling: bool, relative: &Path) {
        self.total = self.total.saturating_add(bytes);
        let label = if sibling {
            format!(
                "{}/{}",
                checkout.file_name().unwrap_or_default().to_string_lossy(),
                relative.display()
            )
        } else {
            relative.to_string_lossy().into_owned()
        };
        self.keep_largest([(bytes, shown_name(&label))]);
    }

    fn merge(mut self, other: &Self) -> Self {
        self.total = self.total.saturating_add(other.total);
        self.keep_largest(other.largest.iter().cloned());
        self
    }

    fn keep_largest(&mut self, files: impl IntoIterator<Item = (u64, String)>) {
        self.largest.extend(files);
        self.largest.sort_unstable_by(|a, b| b.cmp(a));
        self.largest.truncate(3);
    }

    fn check(self, tree_hash: Option<String>) -> Result<(), Failure> {
        let (total, limit) = (self.total, untracked_limit());
        if total <= limit {
            return Ok(());
        }
        let files = self
            .largest
            .into_iter()
            .map(|(bytes, name)| format!("untracked {name} is {bytes} bytes"))
            .collect::<Vec<_>>()
            .join("; ");
        Err(Failure {
            tree_hash,
            check: format!("untracked total is {total} bytes; the limit is {limit} bytes; {files}"),
        })
    }
}

/// A file's name for a refusal, on one line and not too long.
fn shown_name(name: &str) -> String {
    let mut shown: String = name.chars().flat_map(char::escape_default).collect();
    if shown.len() > 160 {
        shown.truncate(160);
        shown.push_str("...");
    }
    shown
}

/// Refuses a checkout that is far too large before Git reads all its files. The
/// files can still grow until they are captured, so the captures count again.
pub(crate) fn check_untracked_content<'a>(
    paths: impl Iterator<Item = &'a Path>,
    spool: &Path,
) -> Result<(), Failure> {
    let mut untracked = Untracked::default();
    for (i, path) in paths.enumerate() {
        let index = Index(spool.join(format!("untracked-index-{i}")));
        let head = git(path, &["rev-parse", "HEAD"])
            .map_err(|error| untracked_head_failure(i, path, error))?;
        let initialized = output(
            command(path)
                .env("GIT_INDEX_FILE", &index.0)
                .args(["read-tree", &head]),
        );
        if let Err(error) = initialized {
            // Without a revision, rev-parse can echo a worktree file named HEAD.
            return Err(if head == "HEAD" {
                untracked_head_failure(i, path, error)
            } else {
                untracked_inspection_failure(error)
            });
        }
        // Match the snapshot's HEAD-based index, not the caller's staged index.
        // Inspect logical sizes without reading contents or following symlinks.
        let listed = command(path)
            .env("GIT_INDEX_FILE", &index.0)
            .args(["ls-files", "--others", "--exclude-standard", "-z"])
            .output()
            .map_err(untracked_inspection_failure)?;
        if !listed.status.success() {
            return Err(untracked_inspection_failure(
                "cannot enumerate untracked snapshot files",
            ));
        }
        for name in listed.stdout.split(|b| *b == 0).filter(|n| !n.is_empty()) {
            if runner_owned(name) {
                continue;
            }
            let relative = from_git(name);
            let metadata = fs::symlink_metadata(path.join(&relative)).map_err(|error| {
                let shown = shown_name(&relative.to_string_lossy());
                // Git listed the file a moment ago, so a missing one was
                // removed or renamed while the snapshot was being taken.
                if error.kind() == io::ErrorKind::NotFound {
                    untracked_inspection_failure(format!(
                        "untracked {shown} disappeared while the snapshot was taken; \
                         resubmit once nothing is changing the checkout"
                    ))
                } else {
                    untracked_inspection_failure(format!("untracked {shown}: {error}"))
                }
            })?;
            if metadata.is_file() || metadata.is_symlink() {
                untracked.add(metadata.len(), path, i > 0, &relative);
            }
        }
    }
    untracked.check(None)
}

fn untracked_inspection_failure(error: impl std::fmt::Display) -> Failure {
    Failure {
        tree_hash: None,
        check: format!("cannot inspect untracked snapshot files: {error}"),
    }
}

fn untracked_head_failure(index: usize, checkout: &Path, error: io::Error) -> Failure {
    if !head_names_missing_branch(checkout) {
        return untracked_inspection_failure(error);
    }
    let kind = checkout_kind(index);
    let name = checkout_basename(checkout, 160);
    Failure {
        tree_hash: None,
        check: format!(
            "{kind} {name}: this branch has no commits. Make a first commit before starting a remote build."
        ),
    }
}

fn head_names_missing_branch(checkout: &Path) -> bool {
    let Ok(branch) = output_bytes(command(checkout).args(["symbolic-ref", "--quiet", "HEAD"]))
    else {
        return false;
    };
    let branch = branch.trim_ascii_end();
    branch.starts_with(b"refs/heads/")
        && command(checkout)
            .args(["show-ref", "--verify", "--quiet", "--"])
            .arg(from_git(branch).as_os_str())
            .output()
            .is_ok_and(|result| result.status.code() == Some(1))
}

fn prune(path: &Path) -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    for reference in git(
        path,
        &["for-each-ref", "--format=%(refname)", "refs/ck-motor/"],
    )?
    .lines()
    {
        if let Some(id) = reference
            .strip_prefix("refs/ck-motor/")
            .and_then(|s| s.split('/').next())
            .and_then(|s| Uuid::parse_str(s).ok())
        {
            if let Some((seconds, nanos)) = id.get_timestamp().map(|t| t.to_unix()) {
                if now.saturating_sub(seconds * 1000 + u64::from(nanos) / 1_000_000) > 3_600_000 {
                    git(path, &["update-ref", "-d", reference])?;
                }
            }
        }
    }
    Ok(())
}
fn snapshot(
    path: &Path,
    repository: String,
    spool: &Path,
    index_number: usize,
    inject: bool,
) -> Result<Snapshot, Failure> {
    snapshot_with_hook_and_timeout(
        path,
        repository,
        spool,
        index_number,
        inject,
        INDEX_LOCK_WAIT,
        &[],
        |_| {},
    )
}

#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    head: String,
    files: BTreeMap<PathBuf, Option<FileStamp>>,
    staged_ignored: BTreeSet<PathBuf>,
    /// The files that HEAD doesn't have, as far as they aren't ignored.
    untracked: Vec<PathBuf>,
    /// The ignored files that the capture takes along.
    named: Vec<Option<FileStamp>>,
    /// The submodules in HEAD.
    gitlinks: Rc<BTreeSet<PathBuf>>,
}

#[derive(Clone, Copy)]
enum CaptureChangeKind {
    HeadMoved,
    PathAdded,
    PathRemoved,
    FileMetadataChanged,
    DirectoryEntryChurn,
}

impl CaptureChangeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::HeadMoved => "HEAD moved",
            Self::PathAdded => "path added",
            Self::PathRemoved => "path removed",
            Self::FileMetadataChanged => "file metadata changed",
            Self::DirectoryEntryChurn => "folder timestamps or size changed",
        }
    }
}

struct CaptureChange {
    kind: CaptureChangeKind,
    path: PathBuf,
}

impl CaptureChange {
    fn refusal_detail(&self) -> String {
        let path = refusal_path(&self.path);
        let mut detail = format!("{CHECKOUT_CHANGED}: {} {path}", self.kind.as_str());
        let mut end = detail.len().min(REFUSAL_DETAIL_MAX_BYTES);
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
        detail
    }
}

fn refusal_path(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        ".".into()
    } else {
        // Keep a path containing a newline from splitting the refusal detail.
        path.to_string_lossy().escape_debug().collect()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    directory: bool,
    times: Times,
    identity: Identity,
    submodule_head: Option<String>,
}

/// When a file changed.
#[derive(Debug, PartialEq, Eq)]
#[cfg(unix)]
struct Times {
    modified: (i64, i64),
    changed: (i64, i64),
}

/// Which file it is, and what kind.
#[derive(Debug, PartialEq, Eq)]
#[cfg(unix)]
struct Identity {
    inode: u64,
    device: u64,
    mode: u32,
}

#[cfg(unix)]
impl Times {
    fn of(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

#[cfg(unix)]
impl Identity {
    fn of(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            inode: metadata.ino(),
            device: metadata.dev(),
            mode: metadata.mode(),
        }
    }
}

// Windows tells when a file's name or permissions changed only after opening the
// file, which is slow for a whole checkout. Git itself also trusts size and last
// write time there.
#[derive(Debug, PartialEq, Eq)]
#[cfg(windows)]
struct Times {
    modified: u64,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(windows)]
struct Identity {
    attributes: u32,
}

#[cfg(windows)]
impl Times {
    fn of(metadata: &fs::Metadata) -> Self {
        use std::os::windows::fs::MetadataExt;
        Self {
            modified: metadata.last_write_time(),
        }
    }
}

#[cfg(windows)]
impl Identity {
    fn of(metadata: &fs::Metadata) -> Self {
        use std::os::windows::fs::MetadataExt;
        Self {
            attributes: metadata.file_attributes(),
        }
    }
}

impl FileStamp {
    fn same_content_ignoring_directory_entry_churn(&self, other: &Self) -> bool {
        // A directory's size and times reflect its entry list. Its identity, mode
        // and any tracked submodule HEAD still affect capture stability.
        self == other
            || (self.directory
                && other.directory
                && self.identity == other.identity
                && self.submodule_head == other.submodule_head)
    }
}

impl Fingerprint {
    fn first_change(&self, after: &Self) -> Option<CaptureChange> {
        if self.head != after.head {
            return Some(CaptureChange {
                kind: CaptureChangeKind::HeadMoved,
                path: PathBuf::new(),
            });
        }
        let paths: BTreeSet<_> = self.files.keys().chain(after.files.keys()).collect();
        for path in paths {
            let kind = match (self.files.get(path), after.files.get(path)) {
                (None, Some(_)) | (Some(None), Some(Some(_))) => CaptureChangeKind::PathAdded,
                (Some(_), None) | (Some(Some(_)), Some(None)) => CaptureChangeKind::PathRemoved,
                (Some(Some(before)), Some(Some(after))) if before != after => {
                    if before.same_content_ignoring_directory_entry_churn(after) {
                        CaptureChangeKind::DirectoryEntryChurn
                    } else {
                        CaptureChangeKind::FileMetadataChanged
                    }
                }
                _ => continue,
            };
            return Some(CaptureChange {
                kind,
                path: path.to_path_buf(),
            });
        }
        self.staged_ignored
            .symmetric_difference(&after.staged_ignored)
            .next()
            .map(|path| CaptureChange {
                kind: if after.staged_ignored.contains(path) {
                    CaptureChangeKind::PathAdded
                } else {
                    CaptureChangeKind::PathRemoved
                },
                path: path.clone(),
            })
    }

    /// Whether nothing changed except perhaps the named ignored files.
    fn same_source(&self, other: &Self) -> bool {
        self.head == other.head
            && self.staged_ignored == other.staged_ignored
            && self.files == other.files
    }

    fn same_source_ignoring_directory_entry_churn(&self, other: &Self) -> bool {
        self.head == other.head
            && self.staged_ignored == other.staged_ignored
            && self.files.len() == other.files.len()
            && self
                .files
                .iter()
                .all(|(path, before)| match (before, other.files.get(path)) {
                    (Some(before), Some(Some(after))) => {
                        before.same_content_ignoring_directory_entry_churn(after)
                    }
                    (None, Some(None)) => true,
                    _ => false,
                })
    }
}

fn head_gitlinks(path: &Path, head: &str) -> io::Result<BTreeSet<PathBuf>> {
    let mut cmd = command(path);
    cmd.args(["ls-tree", "-r", "-z", head]);
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    let mut gitlinks = BTreeSet::new();
    for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        if entry.starts_with(b"160000 commit") {
            if let Some(tab) = entry.iter().position(|b| *b == b'\t') {
                let name = &entry[tab + 1..];
                gitlinks.insert(from_git(name).into_owned());
            }
        }
    }
    Ok(gitlinks)
}

fn is_untracked_repository(
    root: &Path,
    relative: &Path,
    head_gitlinks: &BTreeSet<PathBuf>,
) -> bool {
    let target = root.join(relative);
    !relative.as_os_str().is_empty()
        && fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir())
        && target.join(".git").exists()
        && !head_gitlinks.contains(relative)
}

fn untracked_directories(
    root: &Path,
    relative: &Path,
    head_gitlinks: &BTreeSet<PathBuf>,
    paths: &mut BTreeSet<PathBuf>,
) -> io::Result<()> {
    if runner_owned(to_git(relative).as_encoded_bytes())
        || is_untracked_repository(root, relative, head_gitlinks)
    {
        return Ok(());
    }
    paths.insert(relative.to_path_buf());
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        if entry.file_name() == ".git" || !entry.file_type()?.is_dir() {
            continue;
        }
        let child = relative.join(entry.file_name());
        if is_untracked_repository(root, &child, head_gitlinks) {
            continue;
        }
        let ignored = command(root)
            .args(["check-ignore", "--quiet", "--"])
            .arg(&child)
            .output()?;
        match ignored.status.code() {
            Some(0) => {}
            Some(1) => untracked_directories(root, &child, head_gitlinks, paths)?,
            _ => {
                return Err(io::Error::other(format!(
                    "cannot enumerate snapshot directories: {}",
                    String::from_utf8_lossy(&ignored.stderr)
                )))
            }
        }
    }
    Ok(())
}

fn staged_ignored_paths(path: &Path) -> io::Result<BTreeSet<PathBuf>> {
    let listed = command(path)
        .args([
            "ls-files",
            "-z",
            "--stage",
            "--cached",
            "--ignored",
            "--exclude-standard",
        ])
        .output()?;
    if !listed.status.success() {
        return Err(io::Error::other(format!(
            "cannot list staged ignored snapshot files: {}",
            String::from_utf8_lossy(&listed.stderr)
        )));
    }
    let mut paths = BTreeSet::new();
    for entry in listed.stdout.split(|&byte| byte == 0) {
        // Each entry is "MODE HASH STAGE", a tab and the name.
        let Some(tab) = entry.iter().position(|&byte| byte == b'\t') else {
            continue;
        };
        let name = &entry[tab + 1..];
        if runner_owned(name) {
            continue;
        }
        let name = from_git(name).into_owned();
        // The staged file is gone when a folder has taken its place. `git add
        // --force` would send everything in that folder, which nobody staged.
        // A staged submodule (mode 160000) is a folder by nature.
        if !entry.starts_with(b"160000 ")
            && fs::symlink_metadata(path.join(&name)).is_ok_and(|found| found.is_dir())
        {
            continue;
        }
        paths.insert(name);
    }
    Ok(paths)
}

fn force_add_staged_ignored(
    path: &Path,
    index: &Index,
    staged_ignored: &BTreeSet<PathBuf>,
) -> io::Result<()> {
    let mut paths = Vec::new();
    for name in staged_ignored {
        // A staged path deleted from the working tree is left as HEAD has it;
        // `add -A` already recorded the deletion of any committed path.
        if fs::symlink_metadata(path.join(name)).is_ok() {
            paths.extend_from_slice(to_git(name).as_encoded_bytes());
            paths.push(0);
        }
    }
    if paths.is_empty() {
        return Ok(());
    }
    let mut child = command(path)
        .env("GIT_INDEX_FILE", &index.0)
        .args([
            "--literal-pathspecs",
            "add",
            "--force",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&paths)?;
    }
    let result = child.wait_with_output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "cannot add staged ignored files to the snapshot: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(())
}

/// `earlier` is a fingerprint of the same checkout. Listing the whole tree of
/// HEAD again is needless while HEAD is still the same commit.
fn fingerprint(
    path: &Path,
    index: &Index,
    named_files: &[String],
    earlier: Option<&Fingerprint>,
) -> io::Result<Fingerprint> {
    let head = git(path, &["rev-parse", "HEAD"])?;
    let gitlinks = match earlier {
        Some(earlier) if earlier.head == head => earlier.gitlinks.clone(),
        _ => Rc::new(head_gitlinks(path, &head)?),
    };
    output(
        command(path)
            .env("GIT_INDEX_FILE", &index.0)
            .args(["read-tree", &head]),
    )?;
    // Enumerate against HEAD, just like capture, not the caller's staged index.
    // NUL framing preserves whitespace and non-UTF8 names. Missing tracked files
    // remain in the map so deletion/recreation cannot disappear from the check.
    let listed = command(path)
        .env("GIT_INDEX_FILE", &index.0)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-t",
            "-z",
        ])
        .output()?;
    if !listed.status.success() {
        return Err(io::Error::other(format!(
            "cannot enumerate snapshot files: {}",
            String::from_utf8_lossy(&listed.stderr)
        )));
    }
    let mut paths = BTreeSet::from([PathBuf::new()]);
    let staged_ignored = staged_ignored_paths(path)?;
    // These files bypass the temporary index's ignore rules during capture.
    // Watch their membership and metadata as well as the rest of the inventory.
    for relative in &staged_ignored {
        paths.extend(relative.ancestors().map(Path::to_path_buf));
    }
    let mut untracked = Vec::new();
    for entry in listed.stdout.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        // With -t a letter and a space precede each name; "?" is an untracked one.
        let (tag, name) = entry.split_at(entry.len().min(2));
        if runner_owned(name) {
            continue;
        }
        let is_dir = name.ends_with(b"/");
        let clean = name.strip_suffix(b"/").unwrap_or(name);
        let relative = from_git(clean).into_owned();
        if is_dir && is_untracked_repository(path, &relative, &gitlinks) {
            if let Some(parent) = relative.parent() {
                paths.extend(parent.ancestors().map(Path::to_path_buf));
            }
            continue;
        }
        paths.extend(relative.ancestors().map(Path::to_path_buf));
        if tag == b"? " {
            untracked.push(relative);
        }
    }
    let directories = command(path)
        .env("GIT_INDEX_FILE", &index.0)
        .args([
            "ls-files",
            "--others",
            "--directory",
            "--exclude-standard",
            "-z",
        ])
        .output()?;
    if !directories.status.success() {
        return Err(io::Error::other(format!(
            "cannot enumerate snapshot directories: {}",
            String::from_utf8_lossy(&directories.stderr)
        )));
    }
    // Empty untracked directories can gain and lose files during git add. Their
    // timestamps catch that race even when both file inventories are identical.
    for name in directories
        .stdout
        .split(|b| *b == 0)
        .filter(|n| n.ends_with(b"/"))
    {
        let clean = name.strip_suffix(b"/").unwrap_or(name);
        let relative = from_git(clean).into_owned();
        untracked_directories(path, &relative, &gitlinks, &mut paths)?;
    }
    let common = git_path(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    // The stamp of a path, and whether it is a folder or a link to one.
    let inspect = |relative: &Path| -> io::Result<(Option<FileStamp>, bool)> {
        let file = path.join(relative);
        let metadata = match fs::symlink_metadata(&file) {
            Ok(metadata) => metadata,
            // Where a file has taken the place of a folder, the names that HEAD
            // still has below it are gone. The file itself is in this list too.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok((None, false))
            }
            Err(error) => return Err(error),
        };
        let stamp = FileStamp {
            size: metadata.len(),
            directory: metadata.is_dir(),
            times: Times::of(&metadata),
            identity: Identity::of(&metadata),
            submodule_head: if metadata.is_dir()
                && !relative.as_os_str().is_empty()
                && gitlinks.contains(relative)
                && file.join(".git").exists()
            {
                Some(git(&file, &["rev-parse", "HEAD"])?)
            } else {
                None
            },
        };
        let folder = metadata.is_dir() || metadata.is_symlink() && file.is_dir();
        Ok((Some(stamp), folder))
    };
    let mut files = BTreeMap::new();
    // Git reads ignore and attribute files even when their own ignore rules
    // exclude them from the source inventory. Watch those checkout inputs too.
    let mut controls = vec![
        common.join("config"),
        common.join("info/exclude"),
        common.join("info/attributes"),
    ];
    for relative in paths {
        let (stamp, folder) = inspect(&relative)?;
        if folder {
            controls.push(relative.join(".gitignore"));
            controls.push(relative.join(".gitattributes"));
        }
        files.insert(relative, stamp);
    }
    for control in controls {
        if let Entry::Vacant(entry) = files.entry(control) {
            let (stamp, _) = inspect(entry.key())?;
            entry.insert(stamp);
        }
    }
    // Not their folders: those are ignored, and what else changes there is not
    // in the snapshot.
    let mut named = Vec::new();
    for name in named_files {
        named.push(inspect(Path::new(name))?.0);
    }
    Ok(Fingerprint {
        head,
        files,
        staged_ignored,
        untracked,
        named,
        gitlinks,
    })
}

#[cfg(test)]
pub(crate) fn snapshot_with_hook(
    path: &Path,
    repository: String,
    spool: &Path,
    index_number: usize,
    inject: bool,
    after_capture: impl FnMut(usize),
) -> Result<Snapshot, Failure> {
    snapshot_with_hook_and_timeout(
        path,
        repository,
        spool,
        index_number,
        inject,
        INDEX_LOCK_WAIT,
        &[],
        after_capture,
    )
}

fn index_lock_path(path: &Path) -> io::Result<PathBuf> {
    let lock = git_path(path, &["rev-parse", "--git-path", "index.lock"])?;
    Ok(if lock.is_absolute() {
        lock
    } else {
        path.join(lock)
    })
}

fn wait_for_index_lock_clear(path: &Path, lock: &Path, deadline: Instant) -> io::Result<bool> {
    let mut saw_lock = false;
    loop {
        match fs::symlink_metadata(lock) {
            Ok(_) => saw_lock = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(saw_lock),
            Err(error) => return Err(error),
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::other(format!(
                "a git operation is still running in {} ({} exists); retry when it finishes, or remove the lock if no git process is running",
                path.display(),
                lock.display()
            )));
        }
        thread::sleep(INDEX_LOCK_POLL.min(deadline - now));
    }
}

#[allow(clippy::too_many_arguments)]
fn snapshot_with_hook_and_timeout(
    path: &Path,
    repository: String,
    spool: &Path,
    index_number: usize,
    inject: bool,
    lock_wait_timeout: Duration,
    named_files: &[String],
    mut after_capture: impl FnMut(usize),
) -> Result<Snapshot, Failure> {
    let mut tree_hash = None;
    let mut previous_tree = None;
    let deadline = Instant::now() + lock_wait_timeout;
    let result = (|| -> io::Result<Snapshot> {
        prune(path)?;
        let common_git_dir = common_git_dir(path)?;
        // Git keeps this lock in the per-worktree Git directory while it updates
        // the index and moves HEAD; rev-parse resolves the correct linked-worktree path.
        let lock = index_lock_path(path)?;
        for attempt in 0..3 {
            // Only an immediately preceding completed comparison can corroborate
            // directory-entry churn in this attempt.
            let prior_tree = previous_tree.take();
            // A writer that started before capture must finish before we read HEAD.
            wait_for_index_lock_clear(path, &lock, deadline)?;
            let index = Index(spool.join(format!("index-{index_number}")));
            let before = match fingerprint(path, &index, named_files, None) {
                Ok(f) => f,
                Err(error) if attempt == 2 => return Err(error),
                Err(_) => continue,
            };
            // Between the two fingerprints like everything else, so that these
            // files fit the source they are captured with.
            let named_entries = match named_ignored::read(path, named_files)
                .map_err(io::Error::other)
                .and_then(|files| named_ignored::write_blobs(path, &files))
            {
                Ok(entries) => entries,
                Err(error) if attempt == 2 => return Err(error),
                Err(_) => continue,
            };
            let head = before.head.clone();
            letter_case::adopt_staged_renames(path, &head, &index)?;
            // If an untracked repository has no commit checked out, git add -A
            // would fail with "fatal: adding files failed" trying to resolve its
            // HEAD as a gitlink. Exclude untracked repositories that have no
            // commit from git add.
            let others = command(path)
                .args(["ls-files", "--others", "--exclude-standard", "-z"])
                .output()?;
            if !others.status.success() {
                return Err(io::Error::other(format!(
                    "cannot enumerate untracked snapshot files: {}",
                    String::from_utf8_lossy(&others.stderr)
                )));
            }
            let mut excludes = Vec::new();
            for name in others.stdout.split(|b| *b == 0).filter(|n| !n.is_empty()) {
                if runner_owned(name) {
                    continue;
                }
                if name.ends_with(b"/") {
                    let clean = name.strip_suffix(b"/").unwrap_or(name);
                    let rel = from_git(clean);
                    if is_untracked_repository(path, &rel, &before.gitlinks) {
                        let has_commit =
                            git(&path.join(&rel), &["rev-parse", "--verify", "HEAD"]).is_ok();
                        if !has_commit {
                            excludes.push(clean.to_vec());
                        }
                    }
                }
            }
            let mut cmd = command(path);
            cmd.env("GIT_INDEX_FILE", &index.0)
                .args(["add", "-A", "--", "."]);
            // Git rejects even a negative pathspec when target is ignored.
            // Recursive add already skips it; cached removal below also
            // drops any committed entries from the temporary index.
            if !target_is_ignored(path)? {
                cmd.arg(":(top,exclude)target");
            }
            for exclude in &excludes {
                let mut arg = std::ffi::OsString::from(":(exclude,literal)");
                arg.push(from_git(exclude).as_os_str());
                cmd.arg(arg);
            }
            output(&mut cmd)?;
            output(command(path).env("GIT_INDEX_FILE", &index.0).args([
                "rm",
                "-r",
                "--cached",
                "--quiet",
                "--ignore-unmatch",
                "--",
                ":(top)target",
            ]))?;
            // Git tracks a path once it is in the caller's index, even when it
            // matches .gitignore. The snapshot index starts from HEAD, so `add -A`
            // above skips such a path when it is staged but not yet committed.
            // Add those explicitly from the caller's real index.
            force_add_staged_ignored(path, &index, &before.staged_ignored)?;
            // Untracked nested repositories and linked worktrees are added as
            // mode 160000 gitlinks by git add -A when they have a commit checked out.
            // Remove every mode-160000 entry whose path is not a gitlink in HEAD.
            let listed = command(path)
                .env("GIT_INDEX_FILE", &index.0)
                .args(["ls-files", "-s", "-z"])
                .output()?;
            if !listed.status.success() {
                return Err(io::Error::other(format!(
                    "cannot inspect snapshot index: {}",
                    String::from_utf8_lossy(&listed.stderr)
                )));
            }
            let mut remove_paths = Vec::new();
            for entry in listed.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                if let Some(tab) = entry.iter().position(|b| *b == b'\t') {
                    let entry_path = &entry[tab + 1..];
                    let rel = from_git(entry_path);
                    if entry.starts_with(b"160000 ") && !before.gitlinks.contains(rel.as_ref()) {
                        remove_paths.extend_from_slice(entry_path);
                        remove_paths.push(0);
                    }
                }
            }
            if !remove_paths.is_empty() {
                let mut child = command(path)
                    .env("GIT_INDEX_FILE", &index.0)
                    .args(["update-index", "--force-remove", "-z", "--stdin"])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(&remove_paths)?;
                }
                let status = child.wait_with_output()?;
                if !status.status.success() {
                    return Err(io::Error::other(
                        String::from_utf8_lossy(&status.stderr).into_owned(),
                    ));
                }
            }
            index_modes::adopt_staged(path, &index, &listed.stdout)?;
            // The inventory before `git add` still has every tracked name,
            // even those that Git for Windows dropped from the temporary index.
            let shared_files = if letter_case::may_share(before.files.keys()) {
                letter_case::separate(path, &head, &index)?
            } else {
                Vec::new()
            };
            let write_tree = || {
                output(
                    command(path)
                        .env("GIT_INDEX_FILE", &index.0)
                        .arg("write-tree"),
                )
            };
            let source_tree = write_tree()?;
            let tree = if named_entries.is_empty() {
                source_tree.clone()
            } else {
                named_ignored::add_to_index(path, &index, &named_entries)?;
                write_tree()?
            };
            after_capture(attempt);
            // If a writer overlapped capture, wait for it and rebuild from its final HEAD.
            if wait_for_index_lock_clear(path, &lock, deadline)? {
                continue;
            }
            // A moving checkout must never publish the temporary index's mixed tree.
            // Rebuild the index on each retry and compare HEAD and the complete path
            // inventory, including newly created untracked files and symlink metadata.
            match fingerprint(path, &index, named_files, Some(&before)) {
                // A program can write a named file all the time, such as a log or a
                // database. Waiting longer doesn't help then, so the last attempt
                // takes the file as it was read.
                Ok(after)
                    if (before.named == after.named || attempt == 2)
                        && (before.same_source(&after)
                            || (prior_tree.as_ref() == Some(&source_tree)
                                && before.same_source_ignoring_directory_entry_churn(&after))) => {}
                Ok(after) => {
                    previous_tree = Some(source_tree);
                    if attempt == 2 {
                        let change = before
                            .first_change(&after)
                            .expect("different fingerprints must have a first change");
                        return Err(io::Error::other(change.refusal_detail()));
                    }
                    continue;
                }
                Err(error) if attempt == 2 => return Err(error),
                _ => continue,
            }
            tree_hash = Some(tree.clone());
            let head_tree = git(path, &["rev-parse", &format!("{head}^{{tree}}")])?;
            let head = if has_partial_history(path, &common_git_dir, &head)? {
                history_stand_in(path, &head, &head_tree)?
            } else {
                head
            };
            let commit = if !inject && head_tree == tree {
                head.clone()
            } else {
                let mut cmd = command(path);
                // Stable metadata makes an unchanged snapshot the same commit on the
                // next run, allowing have/bundle to exclude its large unchanged blobs.
                cmd.envs(SNAPSHOT_IDENTITY).args([
                    "commit-tree",
                    if inject { "invalid-tree" } else { &tree },
                    "-p",
                    &head,
                    "-m",
                    "ck-motor snapshot",
                ]);
                output(&mut cmd)?
            };
            let mut untracked = Untracked::default();
            for name in &before.untracked {
                if let Some(Some(stamp)) = before.files.get(name) {
                    if !stamp.directory {
                        untracked.add(stamp.size, path, index_number > 0, name);
                    }
                }
            }
            return Ok(Snapshot {
                path: path.into(),
                repository,
                head,
                commit,
                tree_hash: tree,
                common_git_dir: Some(common_git_dir),
                untracked,
                shared_files,
            });
        }
        Err(io::Error::other(CHECKOUT_CHANGED))
    })();
    result.map_err(|error| {
        let detail = error.to_string();
        Failure {
            tree_hash,
            check: if detail
                .strip_prefix(CHECKOUT_CHANGED)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(": "))
                || detail.starts_with("a git operation is still running in ")
            {
                detail
            } else {
                format!("snapshot capture failed: {detail}")
            },
        }
    })
}

impl Snapshots {
    pub(crate) fn capture(&self) -> SnapshotCapture {
        SnapshotCapture {
            main: self.main.clone(),
            siblings: self.siblings.clone(),
            git_dependencies: self.git_dependencies.clone(),
            tip_only_dependencies: BTreeSet::new(),
            workspace_kind: Some(self.workspace_kind),
            paths: self.paths.clone(),
        }
    }

    /// Whether the captured Git objects stay readable when the caller removes
    /// a linked worktree. Its own objects live with the main checkout, but a
    /// sibling's repository could lie inside the folder being removed. An
    /// ordinary checkout holds its own objects and is never free to remove.
    pub(crate) fn outlive_checkout(&self) -> bool {
        // Without the resolved paths, placement still has to look at the folder.
        let Some(paths) = &self.paths else {
            return false;
        };
        let inside = |snapshot: &Snapshot| snapshot.git_dir().starts_with(&paths.workspace);
        inside(&self.main) || !self.siblings.iter().any(inside)
    }

    #[cfg(test)]
    pub fn build(
        config: &Config,
        key: &str,
        root: &str,
        siblings: &[String],
        parent: &Path,
        id: Uuid,
        base: Option<&str>,
    ) -> Result<Self, Failure> {
        Self::build_with_named(config, key, root, siblings, parent, id, base, &[])
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_with_named(
        config: &Config,
        key: &str,
        root: &str,
        siblings: &[String],
        parent: &Path,
        id: Uuid,
        base: Option<&str>,
        named_files: &[String],
    ) -> Result<Self, Failure> {
        let spool = Spool::new(parent, id).map_err(|_| Failure {
            tree_hash: None,
            check: "cannot create snapshot spool".into(),
        })?;
        check_untracked_content(
            std::iter::once(Path::new(key)).chain(siblings.iter().map(Path::new)),
            &spool.0,
        )?;
        let workspace_kind = workspace_kind(config, key).map_err(|_| Failure {
            tree_hash: None,
            check: format!("cannot resolve workspace {key}"),
        })?;
        let paths = CapturedPaths::resolve(key, root);
        // A symbolic prepare base can name a ref specific to the selected worktree.
        let base_commit = base.map(|base| {
            git(
                Path::new(key),
                &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
            )
        });
        let mut main = snapshot_with_hook_and_timeout(
            Path::new(key),
            root.into(),
            &spool.0,
            0,
            config.inject_snapshot_failure,
            INDEX_LOCK_WAIT,
            named_files,
            |_| {},
        )?;
        let hash = Some(main.tree_hash.clone());
        if let Some((base, base_commit)) = base.zip(base_commit) {
            // prepare warms the caller's base, not uncommitted main-tree edits.
            main.commit = base_commit.map_err(|_| Failure {
                tree_hash: hash.clone(),
                check: format!("prepare base {base} is not a commit in {key}"),
            })?;
            main.tree_hash = git(
                main.git_dir(),
                &["rev-parse", &format!("{}^{{tree}}", main.commit)],
            )
            .map_err(|_| Failure {
                tree_hash: hash.clone(),
                check: format!("cannot read the tree of prepare base {}", main.commit),
            })?;
        }
        let mut snapshots = Vec::new();
        for (i, sibling) in siblings.iter().enumerate() {
            let path = canonicalize(sibling).map_err(|error| Failure {
                tree_hash: hash.clone(),
                check: format!("sibling {sibling} cannot be resolved: {error}"),
            })?;
            snapshots.push(
                snapshot(
                    &path,
                    text(&path)
                        .map_err(|_| Failure {
                            tree_hash: hash.clone(),
                            check: format!("sibling path {} is not valid UTF-8", path.display()),
                        })?
                        .into(),
                    &spool.0,
                    i + 1,
                    config.inject_snapshot_failure,
                )
                .map_err(|f| Failure {
                    tree_hash: hash.clone(),
                    check: f.check,
                })?,
            );
        }
        snapshots
            .iter()
            .fold(main.untracked.clone(), |total, sibling| {
                total.merge(&sibling.untracked)
            })
            .check(hash.clone())?;
        let mut git_dependencies: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (index, checkout) in std::iter::once(&main).chain(&snapshots).enumerate() {
            let sources =
                lockfile_sources(checkout.git_dir(), &checkout.commit).map_err(|error| {
                    Failure {
                        tree_hash: hash.clone(),
                        check: format!(
                            "cannot read git dependencies from Cargo.lock in {} at {}: {error}",
                            checkout.repository, checkout.commit
                        ),
                    }
                })?;
            if let Some(refusal) = sources.local_source_refusal {
                return Err(Failure {
                    tree_hash: hash,
                    check: refusal.detail(index, &checkout.path),
                });
            }
            for (url, commits) in sources.commits_by_url {
                git_dependencies.entry(url).or_default().extend(commits);
            }
        }
        for commits in git_dependencies.values_mut() {
            commits.sort();
            commits.dedup();
        }
        Ok(Self {
            main,
            siblings: snapshots,
            spool,
            git_dependencies,
            workspace_kind,
            paths,
            ancestry: Mutex::default(),
        })
    }
    pub fn commits(&self) -> BTreeMap<String, String> {
        std::iter::once(&self.main)
            .chain(&self.siblings)
            .map(|s| (s.repository.clone(), s.commit.clone()))
            .collect()
    }
    pub fn sibling_frames(&self) -> Vec<SiblingSnapshot> {
        self.siblings
            .iter()
            .map(|s| SiblingSnapshot {
                canonical_path: s.repository.clone(),
                commit: s.commit.clone(),
                tree_hash: s.tree_hash.clone(),
                base_commit: Some(s.head.clone()),
            })
            .collect()
    }
    /// In-place and Windows runners still reconstruct siblings beside the main
    /// checkout. Check their advertised mode before sending Have, Run or Prepare.
    pub fn validate_sibling_paths(&self, arbitrary_paths: bool) -> io::Result<()> {
        if arbitrary_paths {
            return Ok(());
        }
        let root = Path::new(&self.main.repository);
        for sibling in &self.siblings {
            if Path::new(&sibling.repository).parent() != root.parent() {
                return Err(io::Error::other(format!(
                    "sibling {} must sit in the same folder as the repository root {}; this runner does not advertise sibling_paths; for a linked worktree, the repository root is its main checkout",
                    sibling.repository, root.display()
                )));
            }
        }
        Ok(())
    }
    /// Can walk a long history, so call it from a blocking thread.
    pub fn candidates(&self, previous: &BTreeMap<String, String>) -> Vec<RepositoryCandidates> {
        std::iter::once(&self.main)
            .chain(&self.siblings)
            .map(|s| {
                let mut commits = vec![s.head.clone(), s.commit.clone()];
                if let Some(previous) = previous.get(&s.repository) {
                    commits.push(previous.clone());
                }
                // Offer ancestry as well as the new endpoints. A held commit can be
                // older than this worktree's HEAD and hidden by the ref-report
                // cap, or be a dirty snapshot unavailable in the local object
                // store. Its shared history is still a valid prerequisite.
                commits.extend(self.offered_ancestry(s));
                let mut seen = std::collections::BTreeSet::new();
                commits.retain(|c| seen.insert(c.clone()));
                RepositoryCandidates {
                    repository: s.repository.clone(),
                    commits,
                }
            })
            .collect()
    }
    fn offered_ancestry(&self, snapshot: &Snapshot) -> Vec<String> {
        let revisions = vec![snapshot.head.clone(), snapshot.commit.clone()];
        if let Some(known) = self.ancestry.lock().unwrap().get(&revisions) {
            return known.clone();
        }
        let listed = output(
            command(snapshot.git_dir())
                .args(["rev-list", "--topo-order"])
                .args(&revisions)
                .arg("--"),
        );
        // The history is only an offer, and the next attempt asks again.
        let Ok(listed) = listed else {
            return Vec::new();
        };
        let ancestry = sampled_ancestry(listed.lines());
        self.ancestry
            .lock()
            .unwrap()
            .insert(revisions, ancestry.clone());
        ancestry
    }
    pub fn bundle(
        &self,
        id: Uuid,
        held: &[RepositoryCandidates],
    ) -> io::Result<Vec<BundleManifest>> {
        let mut manifests = Vec::new();
        for snapshot in std::iter::once(&self.main).chain(&self.siblings) {
            let held = held
                .iter()
                .find(|r| r.repository == snapshot.repository)
                .map(|r| r.commits.as_slice())
                .unwrap_or_default();
            if held.contains(&snapshot.commit) {
                continue;
            }
            snapshot.check_repository()?;
            // Exclude what the runner reports holding: the candidates we
            // offered, and the commits its own refs point at (its earlier
            // snapshots), as far as we have them locally. A reported commit is
            // a bundle prerequisite only if git can walk it here, so require
            // its tree as well as the commit object.
            let excluded = readable_commits(snapshot.git_dir(), held)?;
            // The runner reports only the newest held commits, so a commit it
            // holds as an ancestor of a reported one is not listed: a snapshot
            // behind a held later commit. Then every object this bundle would
            // carry is already on the runner, and `git bundle create` refuses
            // the empty bundle. The runner only needs the objects in its
            // mirror, not a bundle per repository, so send none for this one.
            let mut missing = vec!["rev-list".to_owned(), "--max-count=1".to_owned()];
            missing.push(snapshot.commit.clone());
            missing.extend(excluded.iter().map(|commit| format!("^{commit}")));
            missing.push("--".into());
            let missing: Vec<&str> = missing.iter().map(String::as_str).collect();
            if git(snapshot.git_dir(), &missing)?.is_empty() {
                continue;
            }
            let index = manifests.len() as u32;
            let mut refs = Refs::new(&self.spool.0, index, snapshot)?;
            refs.add(format!("refs/ck-motor/{id}/snapshot"), &snapshot.commit)?;
            let path = self.spool.0.join(format!("bundle-{index}"));
            let mut parents = vec![snapshot.commit.clone()];
            parents.extend(outside_history(
                snapshot.git_dir(),
                &excluded,
                &snapshot.commit,
            )?);
            if parents.len() > 1 {
                // Dirty snapshots are siblings parented on HEAD, not on each
                // other. Git's negative revision walk does not prune unchanged
                // blobs from a non-ancestor snapshot. A transport-only merge
                // makes held commits traversal boundaries without changing the
                // snapshot sent in run/prepare or its single HEAD parent.
                let tree = git(
                    snapshot.git_dir(),
                    &["rev-parse", &format!("{}^{{tree}}", snapshot.commit)],
                )?;
                let mut anchor = refs.command();
                anchor.envs(SNAPSHOT_IDENTITY).arg("commit-tree").arg(tree);
                for parent in parents {
                    anchor.args(["-p", &parent]);
                }
                anchor.args(["-m", "ck-motor transport reachability"]);
                let commit = output(&mut anchor)?;
                refs.add(format!("refs/ck-motor/{id}/delta"), &commit)?;
            }
            let mut cmd = refs.command();
            cmd.args(["bundle", "create"]).arg(&path).args(&refs.names);
            for commit in excluded {
                cmd.arg(format!("^{commit}"));
            }
            // Without this Git looks for files with the names of the refs, and on
            // Windows it gives up where such a path would be too long.
            cmd.arg("--");
            packing_output(&mut cmd)?;
            drop(refs);
            let mut file = File::open(path)?;
            let length = file.metadata()?.len();
            let mut digest = Sha256::new();
            let mut bytes = [0; 65536];
            loop {
                let n = file.read(&mut bytes)?;
                if n == 0 {
                    break;
                }
                digest.update(&bytes[..n]);
            }
            manifests.push(BundleManifest {
                index,
                repository: snapshot.repository.clone(),
                length,
                sha256: format!("{:x}", digest.finalize()),
            });
        }
        Ok(manifests)
    }

    pub fn with_fetched_git_dependencies(
        self,
        cache: &crate::git_dependency_cache::Cache,
        network: bool,
    ) -> Result<Self, Failure> {
        if !network && !self.git_dependencies.is_empty() {
            cargo_home()
                .and_then(|home| fetch_locked_git_dependencies(&self, &home, cache))
                .map_err(|error| Failure {
                    tree_hash: Some(self.main.tree_hash.clone()),
                    check: error.to_string(),
                })?;
        }
        Ok(self)
    }

    pub fn transfer_bundles(
        &self,
        id: Uuid,
        held: &[RepositoryCandidates],
        dependency_capability: Option<&[GitDependencyCandidates]>,
        dependency_deltas: bool,
        cache: &crate::git_dependency_cache::Cache,
        network: bool,
    ) -> io::Result<(Vec<BundleManifest>, Vec<GitDependency>, Vec<BundleManifest>)> {
        // Retries reuse the job's spool, but each runner can need different bundles.
        // Discard earlier bundles, dependency repositories and abandoned Git locks.
        self.spool.clear_bundles()?;
        let workspace = self.bundle(id, held)?;
        let mut upload = workspace.clone();
        let dependencies = dependency_bundles(
            &self.git_dependencies,
            dependency_capability,
            dependency_deltas,
            &cargo_home()?,
            cache,
            &self.spool.0,
            &mut upload,
            id,
            network,
        )?;
        Ok((workspace, dependencies, upload))
    }
}

/// Whether the history of `head` ends at a commit whose parents this clone lacks,
/// as after `git clone --depth`. A bundle can't say so, and the server's Git
/// refuses one that names parents it neither contains nor lists as required.
fn has_partial_history(checkout: &Path, common_git_dir: &Path, head: &str) -> io::Result<bool> {
    let boundary = match fs::read_to_string(common_git_dir.join("shallow")) {
        Ok(boundary) => boundary,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    // Git shows a commit at the boundary without parents.
    let roots = git(checkout, &["rev-list", "--max-parents=0", head, "--"])?;
    Ok(roots
        .lines()
        .any(|root| boundary.lines().any(|line| line == root)))
}

/// A commit without parents that has the files of `head`, to send in its place.
/// The same `head` always gives the same commit, so the server can keep it.
fn history_stand_in(checkout: &Path, head: &str, tree: &str) -> io::Result<String> {
    let mut cmd = command(checkout);
    cmd.envs(SNAPSHOT_IDENTITY).args([
        "commit-tree",
        tree,
        "-m",
        &format!("Files of commit {head}, whose full history isn't in the clone"),
    ]);
    output(&mut cmd)
}

/// Those of `commits` that Git can read here together with their trees. One
/// process checks them all, because a runner can report thousands.
fn readable_commits(git_dir: &Path, commits: &[String]) -> io::Result<Vec<String>> {
    // The IDs come from the runner, and each must stay one line of input.
    let commits: Vec<_> = commits
        .iter()
        .filter(|commit| valid_dependency_commit(commit))
        .collect();
    if commits.is_empty() {
        return Ok(Vec::new());
    }
    let query: String = commits
        .iter()
        .map(|commit| format!("{commit}^{{tree}}\n"))
        .collect();
    let found = git_input(
        command(git_dir).args(["cat-file", "--batch-check=%(objecttype)"]),
        query.as_bytes(),
    )?;
    // If Git gives up on a damaged object, the commits without an answer count
    // as unreadable, and the bundle only gets larger.
    let found = String::from_utf8_lossy(&found.stdout);
    Ok(commits
        .into_iter()
        .zip(found.lines())
        .filter(|(_, found)| *found == "tree")
        .map(|(commit, _)| commit.clone())
        .collect())
}

/// Those of `commits` that are not in the history of `tip`.
fn outside_history(git_dir: &Path, commits: &[String], tip: &str) -> io::Result<Vec<String>> {
    if commits.is_empty() {
        return Ok(Vec::new());
    }
    let query: String = commits
        .iter()
        .map(|commit| format!("{commit}\n"))
        .chain([format!("^{tip}\n")])
        .collect();
    let listed = git_input(
        command(git_dir).args(["rev-list", "--stdin"]),
        query.as_bytes(),
    )?;
    // Git can't walk a history with a gap. Taking a commit for an outside one
    // does no harm: it becomes one more parent of a commit made for the transfer.
    if !listed.status.success() {
        return Ok(commits.to_vec());
    }
    let listed = String::from_utf8_lossy(&listed.stdout);
    let outside: BTreeSet<_> = listed.lines().collect();
    Ok(commits
        .iter()
        .filter(|commit| outside.contains(commit.as_str()))
        .cloned()
        .collect())
}

/// Ancestors offered in a Have frame: every one of the newest
/// `DENSE_ANCESTORS`, then one at each power-of-two step further back. Offering
/// the whole history made the frame grow with the repository: about 24,000
/// commits fill the 1 MiB frame limit, so a large checkout or sibling could not
/// run at all. Any held ancestor is a valid bundle prerequisite, and with
/// power-of-two spacing the newest held one found is at most about twice as far
/// back as the nearest, so a bundle carries at most about twice the history it
/// strictly needs.
const DENSE_ANCESTORS: usize = 64;

fn sampled_ancestry<'a>(ancestors: impl Iterator<Item = &'a str>) -> Vec<String> {
    ancestors
        .enumerate()
        .filter(|(index, _)| {
            *index < DENSE_ANCESTORS || (index - DENSE_ANCESTORS + 1).is_power_of_two()
        })
        .map(|(_, commit)| commit.to_owned())
        .collect()
}

fn cargo_home() -> io::Result<PathBuf> {
    #[cfg(unix)]
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    #[cfg(windows)]
    let home = || cortexkit_paths::home().ok();
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home().map(|home| home.join(".cargo")))
        .ok_or_else(|| io::Error::other("no Cargo cache home"))
}

pub(crate) fn valid_dependency_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64)
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Default)]
pub(crate) struct LockfileSources {
    pub(crate) commits_by_url: BTreeMap<String, Vec<String>>,
    local_source_refusal: Option<LocalGitSource>,
}

struct LocalGitSource {
    package: String,
    lockfile: PathBuf,
}

impl LocalGitSource {
    fn detail(&self, index: usize, checkout: &Path) -> String {
        const PREFIX: &str = "git dependency ";
        const ADVICE: &str = " uses a local file:// source that the server cannot reach. Use an https:// or ssh:// Git URL or a path dependency. Found in ";
        const LOCKFILE: &str = ", lockfile ";
        // Hosted terminals can prefix this detail with a placement label and a refusal code.
        const DETAIL_MAX: usize = REFUSAL_DETAIL_MAX_BYTES - 64;

        let kind = checkout_kind(index);
        let label_max =
            (DETAIL_MAX - PREFIX.len() - ADVICE.len() - kind.len() - 1 - LOCKFILE.len()) / 4;
        let name = checkout_basename(checkout, label_max);
        let package = shorten_refusal_part(self.package.escape_debug().collect(), label_max, "…");
        let detail = format!("{PREFIX}{package}{ADVICE}{kind} {name}{LOCKFILE}");
        let lockfile = shorten_refusal_part(
            refusal_path(&self.lockfile),
            DETAIL_MAX - detail.len(),
            "…/Cargo.lock",
        );
        detail + &lockfile
    }
}

fn checkout_kind(index: usize) -> String {
    if index == 0 {
        "main checkout".into()
    } else {
        format!("sibling checkout #{index}")
    }
}

fn checkout_basename(checkout: &Path, max_bytes: usize) -> String {
    // Refusal details are also logged, so do not include the absolute checkout path.
    let basename = checkout
        .file_name()
        .map(Path::new)
        .unwrap_or(Path::new("."));
    shorten_refusal_part(refusal_path(basename), max_bytes, "…")
}

fn shorten_refusal_part(mut text: String, max_bytes: usize, suffix: &str) -> String {
    if text.len() > max_bytes {
        text.truncate(text.floor_char_boundary(max_bytes - suffix.len()));
        text.push_str(suffix);
    }
    text
}

pub(crate) fn parse_lockfile(lock: &str) -> io::Result<LockfileSources> {
    parse_lockfile_at(lock, Path::new("Cargo.lock"))
}

fn parse_lockfile_at(lock: &str, path: &Path) -> io::Result<LockfileSources> {
    let lock: toml::Value = toml::from_str(lock).map_err(io::Error::other)?;
    let mut sources = LockfileSources::default();
    for package in lock
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(source) = package
            .get("source")
            .and_then(toml::Value::as_str)
            .and_then(|s| s.strip_prefix("git+"))
        else {
            continue;
        };
        let local = source
            .split_once(':')
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"));
        if local {
            sources
                .local_source_refusal
                .get_or_insert_with(|| LocalGitSource {
                    package: package
                        .get("name")
                        .and_then(toml::Value::as_str)
                        .unwrap_or("<unnamed>")
                        .into(),
                    lockfile: path.into(),
                });
        }
        // The local-source refusal already explains the problem without logging the URL.
        let Some((url, commit)) = source.rsplit_once('#') else {
            if !local {
                tracing::warn!(source, "git dependency has no locked commit");
            }
            continue;
        };
        if !valid_dependency_commit(commit) {
            if !local {
                tracing::warn!(source, "git dependency has an invalid locked commit");
            }
            continue;
        }
        let url = url.split('?').next().unwrap();
        sources
            .commits_by_url
            .entry(url.into())
            .or_default()
            .push(commit.into());
    }
    for commits in sources.commits_by_url.values_mut() {
        commits.sort();
        commits.dedup();
    }
    Ok(sources)
}

pub(crate) fn lockfile_sources(path: &Path, commit: &str) -> io::Result<LockfileSources> {
    let object = format!("{commit}:Cargo.lock");
    let mut sources = if git(path, &["cat-file", "-e", &object]).is_ok() {
        parse_lockfile(&git(path, &["show", &object])?)?
    } else {
        LockfileSources::default()
    };
    let entries = output_bytes(command(path).args(["ls-tree", "-rz", commit]))?;
    let files: BTreeMap<_, _> = entries
        .split(|&byte| byte == 0)
        .filter_map(|entry| {
            let tab = entry.iter().position(|&byte| byte == b'\t')?;
            let header = &entry[..tab];
            Some((
                &entry[tab + 1..],
                header
                    .strip_prefix(b"100644 blob ")
                    .or_else(|| header.strip_prefix(b"100755 blob ")),
            ))
        })
        .collect();
    let mut count = usize::from(files.contains_key(b"Cargo.lock".as_slice()));
    for (lock, object) in &files {
        let lock = from_git(lock);
        if *lock == *Path::new("Cargo.lock")
            || lock.file_name().is_none_or(|name| name != "Cargo.lock")
        {
            continue;
        }
        count += 1;
        // Match the runner's bounded nested-prefetch discovery: both files
        // must be regular blobs in the captured snapshot, not later edits.
        if count > 128
            || files
                .get(to_git(&lock.with_file_name("Cargo.toml")).as_encoded_bytes())
                .is_none_or(Option::is_none)
        {
            continue;
        }
        let Some(object) = object else { continue };
        // Read by blob ID so a lockfile in a non-UTF-8 directory needs no path conversion.
        let object = std::str::from_utf8(object).map_err(io::Error::other)?;
        let content = git(path, &["cat-file", "blob", object])?;
        match parse_lockfile_at(&content, &lock) {
            Ok(nested) => {
                sources.local_source_refusal =
                    sources.local_source_refusal.or(nested.local_source_refusal);
                for (url, commits) in nested.commits_by_url {
                    sources
                        .commits_by_url
                        .entry(url)
                        .or_default()
                        .extend(commits);
                }
            }
            Err(error) => {
                tracing::warn!(lockfile = %lock.display(), %error, "skipping malformed optional nested Cargo.lock")
            }
        }
    }
    for commits in sources.commits_by_url.values_mut() {
        commits.sort();
        commits.dedup();
    }
    Ok(sources)
}

/// A repository of Cargo's cache that holds a locked commit.
struct CachedCommit {
    repository: PathBuf,
    submodules: bool,
}

/// The locked commits that Cargo has fetched on this computer already, by URL
/// and commit. Cargo keeps many old repositories, so list them once, and ask each
/// for all commits of a URL together.
fn cached_commits<'a>(
    home: &Path,
    sources: &'a BTreeMap<String, Vec<String>>,
) -> BTreeMap<(&'a str, &'a str), CachedCommit> {
    let mut found = BTreeMap::new();
    if sources.is_empty() {
        return found;
    }
    let mut repositories: Vec<_> = fs::read_dir(home.join("git/db"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    repositories.sort();
    for (url, commits) in sources {
        let name = url.trim_end_matches('/').rsplit('/').next();
        // Cargo writes some addresses in lower case before it names the folder. The
        // name only narrows the search: the repository is asked for the commit.
        let prefix = format!("{}-", name.unwrap_or_default().trim_end_matches(".git"));
        let prefix = prefix.to_lowercase();
        let mut missing: Vec<&str> = commits.iter().map(String::as_str).collect();
        for repository in &repositories {
            if missing.is_empty() {
                break;
            }
            let name = repository.file_name().unwrap_or_default();
            if !name.to_string_lossy().to_lowercase().starts_with(&prefix) {
                continue;
            }
            let query: String = missing
                .iter()
                .map(|commit| format!("{commit}\n{commit}:.gitmodules\n"))
                .collect();
            let Ok(answer) = git_input(
                command(repository).args(["cat-file", "--batch-check=%(objecttype)"]),
                query.as_bytes(),
            ) else {
                continue;
            };
            if !answer.status.success() {
                continue;
            }
            // One line for each question. An object that isn't there gets its
            // name and "missing".
            let answer = String::from_utf8_lossy(&answer.stdout);
            let mut lines = answer.lines();
            missing.retain(|commit| {
                let (kind, modules) = (lines.next(), lines.next());
                if kind != Some("commit") {
                    return true;
                }
                let cached = CachedCommit {
                    repository: repository.clone(),
                    submodules: modules.is_some_and(|line| !line.ends_with(" missing")),
                };
                found.insert((url.as_str(), *commit), cached);
                false
            });
        }
    }
    found
}

#[cfg(all(test, unix))]
pub(crate) fn cached_commit(home: &Path, url: &str, commit: &str) -> Option<PathBuf> {
    let sources = BTreeMap::from([(url.to_owned(), vec![commit.to_owned()])]);
    let mut found = cached_commits(home, &sources);
    found.remove(&(url, commit)).map(|cached| cached.repository)
}

fn fetch_locked_git_dependencies(
    snapshots: &Snapshots,
    home: &Path,
    cache: &crate::git_dependency_cache::Cache,
) -> io::Result<()> {
    let cached = cached_commits(home, &snapshots.git_dependencies);
    for (url, commits) in &snapshots.git_dependencies {
        for commit in commits {
            if cached.contains_key(&(url.as_str(), commit.as_str()))
                || cache.find(url, commit, false)?.is_some()
            {
                continue;
            }
            cache.find(url, commit, true)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dependency_bundles(
    sources: &BTreeMap<String, Vec<String>>,
    capability: Option<&[GitDependencyCandidates]>,
    deltas: bool,
    home: &Path,
    cache: &crate::git_dependency_cache::Cache,
    spool: &Path,
    upload: &mut Vec<BundleManifest>,
    id: Uuid,
    network: bool,
) -> io::Result<Vec<GitDependency>> {
    let Some(held) = capability else {
        return Ok(Vec::new());
    };
    let cached_by_cargo = cached_commits(home, sources);
    let mut declarations = Vec::new();
    for (url, commits) in sources {
        for commit in commits {
            let mut dependency = GitDependency {
                url: url.clone(),
                commits: vec![commit.clone()],
                bundle: None,
            };
            let runner_held = held
                .iter()
                .any(|h| h.url == *url && h.commits.contains(commit));
            let cargo = cached_by_cargo.get(&(url.as_str(), commit.as_str()));
            let motor = if cargo.is_none() && !runner_held {
                cache.find(url, commit, false)?
            } else {
                None
            };
            let cached = cargo
                .map(|cargo| cargo.repository.as_path())
                .or(motor.as_deref());
            let warning = match cargo {
                Some(cargo) => cargo.submodules.then(|| submodules_not_shipped(url)),
                None => motor
                    .as_deref()
                    .and_then(|cache| submodule_warning(cache, url, commit)),
            };
            if let Some(warning) = warning {
                tracing::warn!(job_id = %id, url, "{warning}");
            }
            if !runner_held {
                if let Some(cache) = cached {
                    let index = upload.len() as u32;
                    if deltas {
                        let held: Vec<_> = held
                            .iter()
                            .filter(|h| h.url == *url)
                            .flat_map(|h| h.commits.iter().cloned())
                            .collect();
                        match dependency_delta(cache, url, commit, &held, spool, index) {
                            Ok(DependencyDelta::Unrelated) => {}
                            Ok(DependencyDelta::Contained) => {
                                declarations.push(dependency);
                                continue;
                            }
                            Ok(DependencyDelta::Bundle(manifest)) => {
                                dependency.bundle = Some(manifest.clone());
                                upload.push(manifest);
                                declarations.push(dependency);
                                continue;
                            }
                            // The full history below needs nothing from the runner.
                            Err(error) => {
                                tracing::info!(job_id = %id, url, commit, %error, "sending the full history of a git dependency; its difference from the runner's history could not be bundled");
                            }
                        }
                    }
                    match dependency_bundle(cache, url, commit, spool, index) {
                        Ok(manifest) => {
                            dependency.bundle = Some(manifest.clone());
                            upload.push(manifest);
                        }
                        Err(error) if network => {
                            tracing::info!(job_id = %id, url, commit, %error, "skipping unavailable locked git dependency; the job's Cargo will fetch it");
                            continue;
                        }
                        // The job ended while it waited to pack.
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                            return Err(error)
                        }
                        Err(error) => {
                            let git = git_says(&error);
                            let reason = git.trim().trim_matches(['(', ')']).to_owned();
                            return Err(crate::git_dependency_cache::FetchFailure::unreadable(
                                url,
                                commit,
                                io::Error::other(reason),
                            ));
                        }
                    }
                } else if network {
                    tracing::info!(job_id = %id, url, commit, "skipping uncached locked git dependency; the job's Cargo will fetch it");
                    continue;
                } else {
                    return Err(crate::git_dependency_cache::FetchFailure::missing(
                        url, commit,
                    ));
                }
            }
            declarations.push(dependency);
        }
    }
    Ok(declarations)
}

fn dependency_bundle(
    cache: &Path,
    url: &str,
    commit: &str,
    spool: &Path,
    index: u32,
) -> io::Result<BundleManifest> {
    let temporary = dependency_repository(spool, commit)?;
    let reference = format!("refs/ck-motor/dep/{commit}");
    // Fetch into our own repository; even refs and gc metadata in Cargo's
    // cache must remain untouched. The fetch packs the whole history too.
    packing_output(
        command(&temporary)
            .args([
                "-c",
                "gc.auto=0",
                "fetch",
                "--no-auto-maintenance",
                "--no-tags",
            ])
            .arg(cache)
            .arg(format!("{commit}:{reference}")),
    )?;
    packing_output(
        command(&temporary)
            .args(["bundle", "create", "bundle"])
            .args([&reference, "--"]),
    )?;
    dependency_manifest(&temporary, url, spool, index)
}

/// A number for the name of a new repository in a spool, unique in this process,
/// which is the only one that uses the spool. The name must be short: on Windows
/// `git bundle` ignores `core.longpaths`, and with the names of the refs below it
/// a longer one could go beyond the limit of 260 characters.
fn next_repository() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A new bare repository in the spool. A failed bundle must not leave a
/// directory or lock at its upload index, which the next dependency of a job
/// with network access reuses, so its name does not contain the index.
fn dependency_repository(spool: &Path, commit: &str) -> io::Result<PathBuf> {
    let temporary = spool.join(format!("dependency-{}.git", next_repository()));
    fs::create_dir(&temporary)?;
    git(
        &temporary,
        &[
            "init",
            "--bare",
            if commit.len() == 64 {
                "--object-format=sha256"
            } else {
                "--object-format=sha1"
            },
        ],
    )?;
    Ok(temporary)
}

/// Move the finished `bundle` of a temporary repository to its upload index.
fn dependency_manifest(
    temporary: &Path,
    url: &str,
    spool: &Path,
    index: u32,
) -> io::Result<BundleManifest> {
    let bundle_path = temporary.join("bundle");
    let mut file = File::open(&bundle_path)?;
    let mut digest = Sha256::new();
    let mut length = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
        length += n as u64;
    }
    fs::rename(&bundle_path, spool.join(format!("bundle-{index}")))?;
    Ok(BundleManifest {
        index,
        repository: url.into(),
        length,
        sha256: format!("{:x}", digest.finalize()),
    })
}

enum DependencyDelta {
    /// The runner reported no commit that the local repository holds too.
    Unrelated,
    /// History the runner holds already contains the locked commit.
    Contained,
    Bundle(BundleManifest),
}

/// Bundle a locked commit without the history of the commits the runner holds
/// for the same URL. A held commit need not be an ancestor: locked commits often
/// sit on branches that were later rewritten, and Git then leaves out what the
/// two histories share.
fn dependency_delta(
    cache: &Path,
    url: &str,
    commit: &str,
    held: &[String],
    spool: &Path,
    index: u32,
) -> io::Result<DependencyDelta> {
    // These IDs come from the runner and become Git arguments below.
    let held: Vec<_> = held
        .iter()
        .filter(|held| held.len() == commit.len() && valid_dependency_commit(held))
        .collect();
    if held.is_empty() {
        return Ok(DependencyDelta::Unrelated);
    }
    let temporary = dependency_repository(spool, commit)?;
    // Read the cache's objects in place instead of copying the whole history.
    // Refs are written only to our own repository, never to Cargo's cache.
    let objects = canonicalize(cache)?.join("objects");
    let objects = text(&objects)?;
    if objects.contains('\n') {
        return Err(io::Error::other("newline in Git object directory path"));
    }
    fs::write(
        temporary.join("objects/info/alternates"),
        format!("{objects}\n"),
    )?;
    // Git can exclude a held commit only if it can read the commit and its tree
    // here. One process checks them all, because a runner can hold thousands.
    let query = temporary.join("held-commits");
    let names: String = held
        .iter()
        .map(|held| format!("{held}^{{commit}}^{{tree}}\n"))
        .collect();
    fs::write(&query, names)?;
    let found = output(
        command(&temporary)
            .args(["cat-file", "--batch-check=%(objecttype)"])
            .stdin(File::open(&query)?),
    )?;
    let excluded: Vec<_> = held
        .iter()
        .zip(found.lines())
        .filter(|(_, found)| *found == "tree")
        .map(|(held, _)| format!("^{held}"))
        .collect();
    if excluded.is_empty() {
        return Ok(DependencyDelta::Unrelated);
    }
    // `git bundle create` refuses to write a bundle without commits.
    let new = output(
        command(&temporary)
            .args(["rev-list", "--max-count=1", commit])
            .args(&excluded)
            .arg("--"),
    )?;
    if new.is_empty() {
        return Ok(DependencyDelta::Contained);
    }
    let reference = format!("refs/ck-motor/dep/{commit}");
    git(&temporary, &["update-ref", &reference, commit])?;
    packing_output(
        command(&temporary)
            .args(["bundle", "create", "bundle", &reference])
            .args(&excluded)
            .arg("--"),
    )?;
    dependency_manifest(&temporary, url, spool, index).map(DependencyDelta::Bundle)
}

#[cfg(test)]
#[path = "snapshot_memory_tests.rs"]
mod memory_tests;

pub(crate) fn submodule_warning(cache: &Path, url: &str, commit: &str) -> Option<String> {
    git(cache, &["cat-file", "-e", &format!("{commit}:.gitmodules")])
        .ok()
        .map(|_| submodules_not_shipped(url))
}

fn submodules_not_shipped(url: &str) -> String {
    format!("git dependency {url} has submodules; submodule repositories are not shipped")
}
const SNAPSHOT_IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "ck-motor"),
    ("GIT_AUTHOR_EMAIL", "motor@localhost"),
    ("GIT_COMMITTER_NAME", "ck-motor"),
    ("GIT_COMMITTER_EMAIL", "motor@localhost"),
    ("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z"),
    ("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z"),
];
struct Refs {
    path: PathBuf,
    names: Vec<String>,
}
impl Refs {
    fn new(spool: &Path, index: u32, snapshot: &Snapshot) -> io::Result<Self> {
        // The caller's Git commands must never see or race the bundle refs.
        let path = spool.join(format!("bundle-repo-{index}-{}", next_repository()));
        fs::create_dir(&path)?;
        let refs = Self {
            path,
            names: Vec::new(),
        };
        let object_format = if snapshot.commit.len() == 64 {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        output(
            refs.command()
                .args(["init", "--bare", "-q", "--template=", object_format]),
        )?;

        let common = snapshot.git_dir();
        let objects = common.join("objects");
        let objects = text(&objects)?;
        if objects.contains('\n') {
            return Err(io::Error::other("newline in Git object directory path"));
        }
        fs::write(
            refs.path.join("objects/info/alternates"),
            format!("{objects}\n"),
        )?;
        match fs::copy(common.join("shallow"), refs.path.join("shallow")) {
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        Ok(refs)
    }

    fn command(&self) -> Command {
        let mut cmd = command(&self.path);
        cmd.env_remove("GIT_OBJECT_DIRECTORY").args([
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ]);
        cmd
    }

    fn add(&mut self, name: String, commit: &str) -> io::Result<()> {
        output(self.command().args(["update-ref", &name, commit]))?;
        self.names.push(name);
        Ok(())
    }
}
impl Drop for Refs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod cargo_cache_tests;
#[cfg(test)]
mod preflight_tests;
#[cfg(test)]
mod validate_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    pub(super) fn repository() -> (ScratchDir, PathBuf, PathBuf, String) {
        let scratch = ScratchDir::new("motor-snapshot-index-lock");
        let checkout = scratch.join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        git(&checkout, &["init", "-q"]).unwrap();
        fs::write(checkout.join("source.txt"), "before\n").unwrap();
        git(&checkout, &["add", "-A"]).unwrap();
        git(
            &checkout,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        let head = git(&checkout, &["rev-parse", "HEAD"]).unwrap();
        let spool = scratch.join("spool");
        fs::create_dir_all(&spool).unwrap();
        (scratch, checkout, spool, head)
    }

    #[test]
    fn stray_git_dir_does_not_change_named_ignored_admission() {
        const CHILD: &str = "MOTOR_TEST_NAMED_IGNORED_WITH_GIT_DIR";
        if std::env::var_os(CHILD).is_some() {
            let (_scratch, checkout, spool, _) = repository();
            fs::write(checkout.join(".gitignore"), b"ignored\n").unwrap();
            fs::write(checkout.join("ignored"), b"named bytes").unwrap();
            let names = ["ignored".into()];
            let captured = snapshot_with_hook_and_timeout(
                &checkout,
                "repo".into(),
                &spool,
                0,
                false,
                INDEX_LOCK_WAIT,
                &names,
                |_| {},
            )
            .unwrap();
            assert_eq!(
                git(
                    &checkout,
                    &["show", &format!("{}:ignored", captured.commit)]
                )
                .unwrap(),
                "named bytes"
            );
            return;
        }

        // The child exercises the caller's Git commands without changing the environment of other tests.
        let scratch = ScratchDir::new("named-ignored-git-dir");
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "snapshot::tests::stray_git_dir_does_not_change_named_ignored_admission",
            ])
            .env(CHILD, "1")
            .env("GIT_DIR", scratch.join("not-a-git-directory"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    fn prepare_commit(checkout: &Path, parent: &str) -> String {
        git(checkout, &["add", "-A"]).unwrap();
        let tree = git(checkout, &["write-tree"]).unwrap();
        let commit = git(
            checkout,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                "next",
            ],
        )
        .unwrap();
        git(checkout, &["reset", "--mixed", parent]).unwrap();
        commit
    }

    /// A large history no longer fills the Have frame: offered ancestors are
    /// the newest 64 plus one per power-of-two step, so 1,000,000 commits stay
    /// far under the 1 MiB frame limit that 24,000 used to exceed.
    #[test]
    fn offered_ancestry_is_dense_then_exponential_and_bounded() {
        let ids: Vec<String> = (0..1_000_000).map(|i| format!("{i:040x}")).collect();
        let sampled = sampled_ancestry(ids.iter().map(String::as_str));
        assert_eq!(&sampled[..DENSE_ANCESTORS], &ids[..DENSE_ANCESTORS]);
        let expected: Vec<&String> = (0..)
            .map(|k: u32| DENSE_ANCESTORS - 1 + (1usize << k))
            .take_while(|index| *index < ids.len())
            .map(|index| &ids[index])
            .collect();
        assert_eq!(
            sampled[DENSE_ANCESTORS..].iter().collect::<Vec<_>>(),
            expected
        );
        let frame = serde_json::to_vec(&RepositoryCandidates {
            repository: "/Users/u/repo".into(),
            commits: sampled,
        })
        .unwrap();
        assert!(frame.len() < 8 * 1024, "{}", frame.len());
    }

    /// A runner holding only an older, sampled ancestor still gets a bundle
    /// it can apply: that ancestor is a valid prerequisite.
    #[test]
    fn bundle_against_a_sampled_old_ancestor_applies_to_a_mirror_holding_only_it() {
        let (scratch, checkout, spool, first) = repository();
        let mut chain = vec![first];
        for i in 0..200 {
            fs::write(checkout.join("source.txt"), format!("{i}\n")).unwrap();
            let next = prepare_commit(&checkout, chain.last().unwrap());
            git(&checkout, &["reset", "--hard", &next]).unwrap();
            chain.push(next);
        }
        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        let offered = &snapshots.candidates(&BTreeMap::new())[0].commits;
        assert!(offered.len() < 80, "{}", offered.len());
        // 64 dense ancestors then +1, +2, +4, +8, +16, +32, +64: the 128th
        // ancestor of HEAD is offered, the 100th is not.
        let old = &chain[chain.len() - 1 - 127];
        assert!(offered.contains(old));
        assert!(!offered.contains(&chain[chain.len() - 1 - 99]));
        let held = [held(&snapshots.main.repository, &[old.as_str()])];
        let manifests = snapshots.bundle(Uuid::now_v7(), &held).unwrap();
        assert_eq!(manifests.len(), 1);
        let mirror = scratch.join("mirror");
        fs::create_dir_all(&mirror).unwrap();
        git(&mirror, &["init", "--bare", "-q"]).unwrap();
        git(
            &mirror,
            &[
                "fetch",
                text(&checkout).unwrap(),
                &format!("{old}:refs/held"),
            ],
        )
        .unwrap();
        git(
            &mirror,
            &[
                "fetch",
                text(&snapshots.spool.0.join("bundle-0")).unwrap(),
                "refs/ck-motor/*:refs/ck-motor/*",
            ],
        )
        .unwrap();
        git(
            &mirror,
            &[
                "cat-file",
                "-e",
                &format!("{}^{{tree}}", snapshots.main.commit),
            ],
        )
        .unwrap();
    }

    fn build_snapshots(checkout: &Path, root: &Path, spool: &Path) -> Snapshots {
        Snapshots::build(
            &Config::default(),
            text(checkout).unwrap(),
            text(root).unwrap(),
            &[],
            spool,
            Uuid::now_v7(),
            None,
        )
        .unwrap_or_else(|failure| panic!("{}", failure.check))
    }

    #[test]
    fn saved_capture_and_rollback_reader_accept_each_others_records() {
        // The saved capture schema before it recorded Git directories and workspace kind.
        #[derive(Serialize, Deserialize)]
        struct LegacySnapshot {
            path: PathBuf,
            repository: String,
            head: String,
            commit: String,
            tree_hash: String,
            tip: Option<String>,
        }
        #[derive(Serialize, Deserialize)]
        struct LegacyCapture {
            main: LegacySnapshot,
            siblings: Vec<LegacySnapshot>,
            git_dependencies: BTreeMap<String, Vec<String>>,
            tip_only_dependencies: BTreeSet<(String, String)>,
        }

        let (_scratch, checkout, spool, _) = repository();
        let mut snapshots = build_snapshots(&checkout, &checkout, &spool);
        snapshots.siblings.push(snapshots.main.clone());
        let current = serde_json::to_value(snapshots.capture()).unwrap();
        let legacy: LegacyCapture = serde_json::from_value(current.clone()).unwrap();
        assert_eq!(legacy.main.commit, snapshots.main.commit);
        assert_eq!(legacy.siblings[0].commit, snapshots.siblings[0].commit);

        let legacy = serde_json::to_value(legacy).unwrap();
        assert!(legacy["main"]["tip"].is_null());
        let restored = serde_json::from_value::<SnapshotCapture>(legacy)
            .unwrap()
            .reopen(&Config::default(), &spool, Uuid::now_v7())
            .unwrap();
        assert_eq!(serde_json::to_value(restored.capture()).unwrap(), current);
    }

    /// An older version saved the default branch's commit and the dependencies
    /// that only its lockfile names. Neither may stop the job: nothing needs that
    /// commit, and those dependencies may be on no computer.
    #[test]
    fn capture_saved_with_a_default_branch_tip_keeps_only_what_the_job_needs() {
        let (_scratch, checkout, spool, head) = repository();
        let common = common_git_dir(&checkout).unwrap();
        let tree = git(&checkout, &["rev-parse", "HEAD^{tree}"]).unwrap();
        let (locked, gone) = ("b".repeat(40), "a".repeat(40));
        let both = "https://example.invalid/both.git";
        let tip_only = "https://example.invalid/tip-only.git";
        let saved = serde_json::json!({
            "main": {
                "path": checkout,
                "repository": checkout,
                "head": head,
                "commit": head,
                "tree_hash": tree,
                "tip": gone,
                "common_git_dir": common,
            },
            "siblings": [],
            "git_dependencies": {both: [gone, locked], tip_only: [gone]},
            "tip_only_dependencies": [[both, gone], [tip_only, gone]],
            "workspace_kind": "head",
            "paths": {"workspace": checkout, "repository_root": checkout},
        });
        let restored = serde_json::from_value::<SnapshotCapture>(saved)
            .unwrap()
            .reopen(&Config::default(), &spool, Uuid::now_v7())
            .unwrap();
        let needed = BTreeMap::from([(both.to_owned(), vec![locked])]);
        assert_eq!(restored.main.commit, head);
        assert_eq!(restored.git_dependencies, needed);
        assert_eq!(restored.bundle(Uuid::now_v7(), &[]).unwrap().len(), 1);

        let saved = serde_json::to_value(restored.capture()).unwrap();
        assert!(saved["main"].get("tip").is_none(), "{saved}");
        assert_eq!(saved["tip_only_dependencies"], serde_json::json!([]));
    }

    #[test]
    fn a_sibling_repository_inside_a_linked_worktree_keeps_the_worktree_needed() {
        let (scratch, checkout, _, _) = repository();
        git(&checkout, &["branch", "-M", "main"]).unwrap();
        let linked = scratch.path().join("linked");
        git(
            &checkout,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        )
        .unwrap();
        let nested = linked.join("nested");
        let beside = scratch.path().join("beside");
        for clone in [&nested, &beside] {
            git(&checkout, &["clone", "-q", ".", clone.to_str().unwrap()]).unwrap();
        }
        for (key, sibling, free) in [
            (&linked, &beside, true),
            (&linked, &nested, false),
            // An ordinary checkout is only free to edit, which a nested
            // repository doesn't change.
            (&checkout, &beside, true),
        ] {
            let snapshots = Snapshots::build(
                &Config::default(),
                key.to_str().unwrap(),
                checkout.to_str().unwrap(),
                &[sibling.to_str().unwrap().into()],
                scratch.path(),
                Uuid::now_v7(),
                None,
            )
            .unwrap();
            assert_eq!(snapshots.outlive_checkout(), free, "{key:?} {sibling:?}");
        }
    }

    #[test]
    fn saved_common_git_directory_must_be_absolute_and_not_a_subdirectory() {
        let (_scratch, checkout, spool, _) = repository();
        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        let subdirectory = snapshots.main.git_dir().join("not-the-common-dir");
        fs::create_dir_all(subdirectory.join("objects")).unwrap();
        for path in [Path::new(".git"), &subdirectory] {
            let mut capture = snapshots.capture();
            capture.main.common_git_dir = Some(path.to_owned());
            assert!(capture
                .reopen(&Config::default(), &spool, Uuid::now_v7())
                .is_err());
        }
    }

    #[test]
    fn untracked_top_level_target_does_not_change_snapshot_or_fingerprint() {
        for ignore in ["", "target/\n"] {
            let (_scratch, checkout, spool, head) = repository();
            fs::write(checkout.join(".gitignore"), ignore).unwrap();
            let head = prepare_commit(&checkout, &head);
            git(&checkout, &["reset", "--hard", &head]).unwrap();
            fs::create_dir_all(checkout.join("target/build")).unwrap();
            let index = Index(spool.join("fingerprint-index"));
            let before = fingerprint(&checkout, &index, &[], None).unwrap();
            fs::write(checkout.join("target/build/artifact"), "build output").unwrap();
            let captured = snapshot(&checkout, "test".into(), &spool, 0, false).unwrap();
            assert_eq!(
                captured.tree_hash,
                git(&checkout, &["rev-parse", "HEAD^{tree}"]).unwrap()
            );
            assert_eq!(captured.commit, head);
            assert_eq!(fingerprint(&checkout, &index, &[], None).unwrap(), before);
        }
    }

    #[test]
    fn a_second_fingerprint_lists_the_tree_again_only_after_head_moved() {
        let (_scratch, checkout, spool, head) = repository();
        let index = Index(spool.join("fingerprint-index"));
        let commands = |earlier: Option<&Fingerprint>| {
            let before = GIT_COMMANDS.get();
            let taken = fingerprint(&checkout, &index, &[], earlier).unwrap();
            (taken, GIT_COMMANDS.get() - before)
        };
        let (first, full) = commands(None);
        let (second, cost) = commands(Some(&first));
        assert_eq!(second, first);
        assert_eq!(cost, full - 1);
        // A new commit can bring a submodule, which the old list doesn't have.
        let commit = git(
            &checkout,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},module"),
            ],
        )
        .and_then(|_| git(&checkout, &["write-tree"]))
        .and_then(|tree| {
            output(command(&checkout).envs(SNAPSHOT_IDENTITY).args([
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-m",
                "module",
            ]))
        })
        .unwrap();
        git(&checkout, &["update-ref", "HEAD", &commit]).unwrap();
        let (moved, cost) = commands(Some(&first));
        assert_eq!(cost, full);
        assert!(moved.gitlinks.contains(Path::new("module")));
    }

    #[test]
    fn a_file_in_place_of_a_committed_folder_is_captured() {
        for staged in [false, true] {
            let (_scratch, checkout, spool, head) = repository();
            let folder = checkout.join("folder");
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("item"), "old\n").unwrap();
            let head = prepare_commit(&checkout, &head);
            git(&checkout, &["reset", "--hard", &head]).unwrap();
            fs::remove_dir_all(&folder).unwrap();
            fs::write(&folder, "a file now\n").unwrap();
            if staged {
                git(&checkout, &["add", "-A"]).unwrap();
            }
            let mut attempts = 0;
            let captured =
                snapshot_with_hook(&checkout, "test".into(), &spool, 0, false, |attempt| {
                    attempts += 1;
                    if attempt == 0 {
                        // The new file is watched like any other.
                        fs::write(&folder, "a longer file now\n").unwrap();
                    }
                })
                .unwrap_or_else(|failure| panic!("{}", failure.check));
            assert_eq!(attempts, 2);
            let show = |arguments: &[&str]| git(&checkout, arguments).unwrap();
            assert_eq!(
                show(&["ls-tree", "-r", "--name-only", &captured.tree_hash]),
                "folder\nsource.txt"
            );
            assert_eq!(
                show(&["show", &format!("{}:folder", captured.commit)]),
                "a longer file now"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_ignore_file_behind_a_linked_folder_is_watched() {
        let (scratch, checkout, spool, _) = repository();
        let folder = scratch.join("folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(".gitignore"), "a\n").unwrap();
        std::os::unix::fs::symlink(&folder, checkout.join("link")).unwrap();
        let index = Index(spool.join("fingerprint-index"));
        let before = fingerprint(&checkout, &index, &[], None).unwrap();
        for watched in ["", ".gitignore", "link", "link/.gitignore", "source.txt"] {
            assert!(before.files.contains_key(Path::new(watched)), "{watched}");
        }
        assert!(!before
            .files
            .contains_key(Path::new("source.txt/.gitignore")));
        fs::write(folder.join(".gitignore"), "a\nb\n").unwrap();
        assert_ne!(fingerprint(&checkout, &index, &[], None).unwrap(), before);
    }

    #[test]
    fn tracked_file_under_ignored_directory_is_captured_without_ignored_sibling() {
        let (_scratch, checkout, spool, head) = repository();
        fs::write(checkout.join(".gitignore"), "inputs/\n").unwrap();
        fs::create_dir_all(checkout.join("inputs")).unwrap();
        fs::write(checkout.join("inputs/tracked"), "committed input").unwrap();
        git(&checkout, &["add", "-f", "inputs/tracked"]).unwrap();
        let head = prepare_commit(&checkout, &head);
        git(&checkout, &["reset", "--hard", &head]).unwrap();
        fs::write(checkout.join("inputs/tracked"), "changed input").unwrap();
        fs::write(checkout.join("inputs/ignored"), "ignored sibling").unwrap();
        let before = git(&checkout, &["status", "--porcelain=v1"]).unwrap();
        let captured = snapshot(&checkout, "test".into(), &spool, 0, false).unwrap();
        assert_eq!(
            git(
                &checkout,
                &["show", &format!("{}:inputs/tracked", captured.tree_hash)]
            )
            .unwrap(),
            "changed input"
        );
        assert_eq!(
            git(
                &checkout,
                &["ls-tree", "-r", "--name-only", &captured.tree_hash]
            )
            .unwrap(),
            ".gitignore\ninputs/tracked\nsource.txt"
        );
        assert_eq!(
            git(&checkout, &["status", "--porcelain=v1"]).unwrap(),
            before
        );
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]).unwrap(), head);
    }

    #[test]
    fn staged_ignored_input_changed_during_capture_retries() {
        let (_scratch, checkout, spool, _) = repository();
        fs::write(checkout.join(".gitignore"), "inputs/\n").unwrap();
        fs::create_dir(checkout.join("inputs")).unwrap();
        let input = checkout.join("inputs/staged.txt");
        fs::write(&input, "old contents").unwrap();
        fs::write(checkout.join("inputs/ignored.txt"), "not staged").unwrap();
        git(&checkout, &["add", "--force", "inputs/staged.txt"]).unwrap();

        let snapshot = snapshot_with_hook(&checkout, "test".into(), &spool, 0, false, |attempt| {
            if attempt == 0 {
                // Change the existing file without touching its directory entry.
                fs::write(&input, "new, longer contents").unwrap();
            }
        })
        .unwrap();
        assert_eq!(
            git(
                &checkout,
                &["show", &format!("{}:inputs/staged.txt", snapshot.commit)]
            )
            .unwrap(),
            "new, longer contents"
        );
        assert!(git(
            &checkout,
            &[
                "cat-file",
                "-e",
                &format!("{}:inputs/ignored.txt", snapshot.commit)
            ]
        )
        .is_err());
    }

    #[test]
    fn an_ignored_folder_in_place_of_a_staged_file_stays_out() {
        for committed in [false, true] {
            let (_scratch, checkout, spool, _) = repository();
            fs::write(checkout.join(".gitignore"), "generated\nmodule\n").unwrap();
            let commit = |path: &Path| {
                git(
                    path,
                    &[
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.invalid",
                        "commit",
                        "--quiet",
                        "--allow-empty",
                        "--message=more",
                    ],
                )
                .unwrap()
            };
            let module = checkout.join("module");
            fs::create_dir(&module).unwrap();
            git(&module, &["init", "--quiet"]).unwrap();
            commit(&module);
            git(&checkout, &["add", "--force", "module"]).unwrap();
            commit(&checkout);
            fs::write(checkout.join("generated"), "one file").unwrap();
            git(&checkout, &["add", "--force", "generated"]).unwrap();
            if committed {
                commit(&checkout);
            }
            fs::remove_file(checkout.join("generated")).unwrap();
            fs::create_dir(checkout.join("generated")).unwrap();
            fs::write(checkout.join("generated/child"), "not staged").unwrap();

            let captured = snapshot(&checkout, "test".into(), &spool, 0, false)
                .unwrap_or_else(|failure| panic!("{}", failure.check));
            let tree = git(&checkout, &["ls-tree", "-r", &captured.tree_hash]).unwrap();
            assert!(!tree.contains("generated"), "{tree}");
            assert!(
                tree.lines()
                    .any(|line| line.starts_with("160000 ") && line.ends_with("\tmodule")),
                "a submodule in an ignored folder goes along: {tree}"
            );
        }
    }

    #[test]
    fn a_named_ignored_file_is_read_again_with_the_source_it_belongs_to() {
        let (_scratch, checkout, spool, _) = repository();
        fs::write(checkout.join(".gitignore"), "/data\n").unwrap();
        fs::write(checkout.join("data"), "first\n").unwrap();
        fs::write(checkout.join("source.txt"), "uses first\n").unwrap();
        let names = ["data".to_owned()];
        for (change_source, expected) in [(true, "second"), (false, "third")] {
            let captured = snapshot_with_hook_and_timeout(
                &checkout,
                "repo".into(),
                &spool,
                0,
                false,
                INDEX_LOCK_WAIT,
                &names,
                |attempt| {
                    if attempt == 0 {
                        fs::write(checkout.join("data"), format!("{expected}\n")).unwrap();
                        if change_source {
                            fs::write(checkout.join("source.txt"), "uses second\n").unwrap();
                        }
                    }
                },
            )
            .unwrap_or_else(|failure| panic!("{}", failure.check));
            let show = |name: &str| {
                let object = format!("{}:{name}", captured.commit);
                git(&checkout, &["show", &object]).unwrap()
            };
            assert_eq!(show("data"), expected);
            assert_eq!(show("source.txt"), "uses second");
        }
        // Without the file there is nothing to send.
        let failure = snapshot_with_hook_and_timeout(
            &checkout,
            "repo".into(),
            &spool,
            0,
            false,
            INDEX_LOCK_WAIT,
            &names,
            |_| drop(fs::remove_file(checkout.join("data"))),
        )
        .err()
        .expect("the named file is gone");
        assert!(
            failure.check.contains("cannot inspect the file"),
            "{}",
            failure.check
        );
    }

    #[test]
    fn a_named_ignored_file_that_never_rests_is_taken_as_it_was_read_last() {
        // A database also creates and removes a file beside it.
        for (journal, change_source) in [(false, false), (true, false), (false, true)] {
            let (_scratch, checkout, spool, _) = repository();
            fs::write(checkout.join(".gitignore"), "/data*\n").unwrap();
            fs::write(checkout.join("data"), "0").unwrap();
            let write = |name: &str, attempt: usize| {
                fs::write(checkout.join(name), "x".repeat(attempt + 2)).unwrap();
            };
            let mut attempts = 0;
            let captured = snapshot_with_hook_and_timeout(
                &checkout,
                "repo".into(),
                &spool,
                0,
                false,
                INDEX_LOCK_WAIT,
                &["data".to_owned()],
                |attempt| {
                    attempts += 1;
                    write("data", attempt);
                    if journal {
                        write("data-journal", attempt);
                        fs::remove_file(checkout.join("data-journal")).unwrap();
                    }
                    if change_source {
                        write("source.txt", attempt);
                    }
                },
            );
            assert_eq!(attempts, 3);
            match captured {
                Ok(captured) => {
                    assert!(!change_source);
                    let object = format!("{}:data", captured.commit);
                    // What the second attempt had written.
                    assert_eq!(git(&checkout, &["show", &object]).unwrap(), "xxx");
                }
                Err(failure) => {
                    assert!(change_source, "{}", failure.check);
                    assert!(
                        failure.check.starts_with(CHECKOUT_CHANGED)
                            && failure.check.ends_with(" source.txt"),
                        "{}",
                        failure.check
                    );
                }
            }
        }
    }

    #[test]
    fn line_endings_follow_the_callers_git_settings() {
        let (_scratch, checkout, spool, _) = repository();
        git(&checkout, &["config", "core.autocrlf", "true"]).unwrap();
        fs::write(checkout.join(".gitattributes"), "*.bat -text\n").unwrap();
        fs::write(checkout.join("source.txt"), "one\r\ntwo\r\n").unwrap();
        fs::write(checkout.join("run.bat"), "echo\r\n").unwrap();
        let tree = snapshot(&checkout, "test".into(), &spool, 0, false)
            .unwrap()
            .tree_hash;
        let content = |name: &str| {
            output_bytes(command(&checkout).args(["cat-file", "blob", &format!("{tree}:{name}")]))
                .unwrap()
        };
        assert_eq!(content("source.txt"), b"one\ntwo\n");
        assert_eq!(content("run.bat"), b"echo\r\n");
    }

    #[test]
    fn a_file_with_a_long_path_is_captured() {
        let (_scratch, checkout, spool, _) = repository();
        let folder: PathBuf = std::iter::repeat_n("a-folder-with-a-rather-long-name", 8).collect();
        fs::create_dir_all(checkout.join(&folder)).unwrap();
        let name = folder.join("file.txt");
        fs::write(checkout.join(&name), "deep\n").unwrap();
        let captured = snapshot(&checkout, "test".into(), &spool, 0, false).unwrap();
        assert_eq!(
            git(
                &checkout,
                &["ls-tree", "-r", "--name-only", &captured.tree_hash]
            )
            .unwrap()
            .lines()
            .next(),
            to_git(&name).to_str()
        );
    }

    #[test]
    fn top_level_target_file_symlink_and_repository_are_excluded() {
        for kind in [
            "file",
            #[cfg(unix)]
            "symlink",
            "unborn repository",
            "committed repository",
        ] {
            let (_scratch, checkout, spool, _) = repository();
            let target = checkout.join("target");
            match kind {
                "file" => {
                    fs::write(&target, "build output").unwrap();
                }
                #[cfg(unix)]
                "symlink" => {
                    std::os::unix::fs::symlink("source.txt", &target).unwrap();
                }
                _ => {
                    fs::create_dir(&target).unwrap();
                    git(&target, &["init", "-q"]).unwrap();
                    if kind == "committed repository" {
                        fs::write(target.join("source.txt"), "nested input").unwrap();
                        git(&target, &["add", "."]).unwrap();
                        git(
                            &target,
                            &[
                                "-c",
                                "user.name=Test",
                                "-c",
                                "user.email=test@example.invalid",
                                "commit",
                                "-m",
                                "nested input",
                            ],
                        )
                        .unwrap();
                    }
                }
            }
            let captured = snapshot(&checkout, "test".into(), &spool, 0, false).unwrap();
            assert_eq!(
                git(
                    &checkout,
                    &["ls-tree", "-r", "--name-only", &captured.tree_hash]
                )
                .unwrap(),
                "source.txt",
                "{kind}"
            );
        }
    }

    #[test]
    fn target_ignore_probe_reports_git_errors() {
        let scratch = ScratchDir::new("motor-snapshot-ignore-error");
        let error = target_is_ignored(&scratch).unwrap_err().to_string();
        assert!(error.starts_with("git check-ignore: fatal:"), "{error}");
    }

    #[test]
    fn untracked_size_cap_excludes_only_top_level_target() {
        let (_scratch, checkout, spool, _) = repository();
        fs::create_dir_all(checkout.join("target")).unwrap();
        let artifact = checkout.join("target/large");
        fs::File::create(&artifact)
            .unwrap()
            .set_len(UNTRACKED_CONTENT_LIMIT + 1)
            .unwrap();
        check_untracked_content(std::iter::once(checkout.as_path()), &spool).unwrap();
        fs::create_dir_all(checkout.join("src/target")).unwrap();
        fs::rename(artifact, checkout.join("src/target/large")).unwrap();
        assert!(
            check_untracked_content(std::iter::once(checkout.as_path()), &spool)
                .unwrap_err()
                .check
                .contains("src/target/large")
        );
    }

    #[test]
    fn untracked_content_that_grows_during_the_capture_counts() {
        let (scratch, checkout, spool, _) = repository();
        let sibling = scratch.join("sibling");
        git(&checkout, &["clone", "-q", ".", text(&sibling).unwrap()]).unwrap();
        fs::write(sibling.join("beside"), [b'x'; 100]).unwrap();
        // Git runs this filter only when it captures the file, after the first
        // look at the sizes. It stands for a build that writes at that moment.
        let filter = "test -e late || printf %01000d 0 >late; cat";
        git(&checkout, &["config", "filter.build.clean", filter]).unwrap();
        fs::create_dir_all(checkout.join(".git/info")).unwrap();
        fs::write(
            checkout.join(".git/info/attributes"),
            "input filter=build\n",
        )
        .unwrap();
        fs::write(checkout.join("input"), "input").unwrap();
        let build = |limit| {
            let _ = fs::remove_file(checkout.join("late"));
            TEST_UNTRACKED_LIMIT.set(Some(limit));
            let built = Snapshots::build(
                &Config::default(),
                text(&checkout).unwrap(),
                text(&checkout).unwrap(),
                &[text(&sibling).unwrap().into()],
                &spool,
                Uuid::now_v7(),
                None,
            );
            TEST_UNTRACKED_LIMIT.set(None);
            assert!(checkout.join("late").exists());
            built.map(|_| ()).map_err(|failure| failure.check)
        };
        // "input" has 5 bytes, "late" 1000 and the sibling's "beside" 100.
        assert_eq!(build(1105), Ok(()));
        assert_eq!(
            build(1104),
            Err(
                "untracked total is 1105 bytes; the limit is 1104 bytes; untracked late is 1000 \
                 bytes; untracked sibling/beside is 100 bytes; untracked input is 5 bytes"
                    .into()
            )
        );
    }

    #[test]
    fn nested_target_is_source_but_committed_top_level_target_is_not() {
        let (_scratch, checkout, spool, head) = repository();
        fs::create_dir_all(checkout.join("target")).unwrap();
        fs::create_dir_all(checkout.join("src/target")).unwrap();
        fs::write(checkout.join("target/committed"), "build output").unwrap();
        let commit = prepare_commit(&checkout, &head);
        git(&checkout, &["reset", "--hard", &commit]).unwrap();
        fs::write(checkout.join("target/committed"), "changed output").unwrap();
        fs::write(checkout.join("src/target/input"), "source input").unwrap();
        let captured = snapshot(&checkout, "test".into(), &spool, 0, false).unwrap();
        assert_eq!(
            git(
                &checkout,
                &["ls-tree", "-r", "--name-only", &captured.tree_hash]
            )
            .unwrap(),
            "source.txt\nsrc/target/input"
        );
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]).unwrap(), commit);
    }

    #[test]
    fn sibling_beside_a_linked_worktree_requires_snapshot_paths_capability() {
        let (scratch, checkout, spool, _) = repository();
        let gate = scratch.join("gate");
        fs::create_dir_all(&gate).unwrap();
        git(
            &gate,
            &["clone", "-q", checkout.to_str().unwrap(), "sibling"],
        )
        .unwrap();
        let linked = gate.join("workspace");
        git(
            &checkout,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        )
        .unwrap();
        let root = canonicalize(&checkout).unwrap();
        let sibling = canonicalize(gate.join("sibling")).unwrap();

        let snapshots = Snapshots::build(
            &Config::default(),
            text(&linked).unwrap(),
            text(&root).unwrap(),
            &[text(&sibling).unwrap().to_string()],
            &spool,
            Uuid::now_v7(),
            None,
        )
        .unwrap();

        snapshots.validate_sibling_paths(true).unwrap();
        assert_eq!(
            snapshots.validate_sibling_paths(false).unwrap_err().to_string(),
            format!(
                "sibling {} must sit in the same folder as the repository root {}; this runner does not advertise sibling_paths; for a linked worktree, the repository root is its main checkout",
                sibling.display(),
                root.display()
            )
        );
    }

    // Windows ignores the read-only mark of a folder.
    #[cfg(unix)]
    #[test]
    fn dirty_snapshot_bundles_with_read_only_caller_refs() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePermissions(PathBuf, fs::Permissions);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                fs::set_permissions(&self.0, self.1.clone()).unwrap();
            }
        }

        let (scratch, checkout, spool, head) = repository();
        git(&checkout, &["branch", "-m", "main"]).unwrap();
        fs::write(checkout.join("source.txt"), "dirty\n").unwrap();
        let common = git(
            &checkout,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap();
        let refs = Path::new(&common).join("refs");
        let original = fs::metadata(&refs).unwrap().permissions();
        let read_only = fs::Permissions::from_mode(original.mode() & !0o222);
        let restore = RestorePermissions(refs, original);
        fs::set_permissions(&restore.0, read_only).unwrap();

        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        assert_ne!(snapshots.main.commit, head);
        let id = Uuid::now_v7();
        assert_eq!(snapshots.bundle(id, &[]).unwrap().len(), 1);
        let mirror = scratch.join("mirror");
        fs::create_dir(&mirror).unwrap();
        git(&mirror, &["init", "--bare", "-q"]).unwrap();
        let path = snapshots.spool.0.join("bundle-0");
        git(&mirror, &["bundle", "verify", text(&path).unwrap()]).unwrap();
        assert!(git(&checkout, &["for-each-ref", "refs/ck-motor/"])
            .unwrap()
            .is_empty());

        assert_eq!(fs::read_dir(&snapshots.spool.0).unwrap().count(), 1);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(snapshots.bundle(id, &[]).is_err());
        assert_eq!(fs::read_dir(&snapshots.spool.0).unwrap().count(), 1);
    }

    #[test]
    fn a_clone_without_its_full_history_reaches_an_empty_server_mirror() {
        let (scratch, checkout, spool, head) = repository();
        let mut last = head;
        for text in ["second\n", "third\n"] {
            fs::write(checkout.join("source.txt"), text).unwrap();
            last = prepare_commit(&checkout, &last);
            git(&checkout, &["reset", "--hard", &last]).unwrap();
        }
        let source = text(&checkout).unwrap();
        for depth in ["1", "2"] {
            let clone = scratch.join(format!("clone-{depth}"));
            let mirror = scratch.join(format!("mirror-{depth}"));
            git(
                &checkout,
                &[
                    "clone",
                    "--no-local",
                    "--depth",
                    depth,
                    source,
                    text(&clone).unwrap(),
                ],
            )
            .unwrap();
            git(&checkout, &["init", "--bare", text(&mirror).unwrap()]).unwrap();
            let mut held = Vec::new();
            for change in [None, Some("dirty\n"), Some("dirty again\n")] {
                if let Some(change) = change {
                    fs::write(clone.join("source.txt"), change).unwrap();
                }
                let snapshots = build_snapshots(&clone, &clone, &spool);
                let main = &snapshots.main;
                // The base has the files of HEAD, so the server can tell what changed.
                let tree =
                    |commit: &str| git(&clone, &["rev-parse", &format!("{commit}^{{tree}}")]);
                assert_eq!(tree(&main.head).unwrap(), tree("HEAD").unwrap());
                assert_eq!(main.commit == main.head, change.is_none());
                assert_eq!(
                    build_snapshots(&clone, &clone, &spool).main.commit,
                    main.commit
                );

                let id = Uuid::now_v7();
                let sent = snapshots.bundle(
                    id,
                    &[RepositoryCandidates {
                        repository: main.repository.clone(),
                        commits: held.clone(),
                    }],
                );
                assert_eq!(sent.unwrap().len(), 1);
                let bundle = snapshots.spool.0.join("bundle-0");
                let reference = format!("refs/ck-motor/{id}/snapshot");
                // The same fetch as the server's.
                git(
                    &mirror,
                    &[
                        "fetch",
                        "--no-tags",
                        "--no-write-fetch-head",
                        text(&bundle).unwrap(),
                        &reference,
                    ],
                )
                .unwrap();
                git(
                    &mirror,
                    &[
                        "update-ref",
                        &format!("refs/snapshots/{}", main.commit),
                        &main.commit,
                    ],
                )
                .unwrap();
                assert_eq!(
                    git(&mirror, &["show", &format!("{}:source.txt", main.commit)]).unwrap(),
                    change.unwrap_or("third\n").trim_end()
                );
                held.push(main.commit.clone());
            }
        }
    }

    #[test]
    fn full_history_is_sent_when_only_another_branch_lacks_its_own() {
        let (_scratch, checkout, spool, head) = repository();
        fs::write(
            checkout.join(".git/shallow"),
            format!("{}\n", "a".repeat(40)),
        )
        .unwrap();
        assert_eq!(
            build_snapshots(&checkout, &checkout, &spool).main.head,
            head
        );
    }

    #[test]
    fn dirty_snapshot_bundles_from_shallow_checkout() {
        let (scratch, checkout, spool, head) = repository();
        fs::write(checkout.join("source.txt"), "second commit\n").unwrap();
        let second = prepare_commit(&checkout, &head);
        git(&checkout, &["reset", "--hard", &second]).unwrap();
        let shallow = scratch.join("shallow");
        git(
            &checkout,
            &[
                "clone",
                "--depth=1",
                "--no-local",
                ".",
                text(&shallow).unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(
            git(&shallow, &["rev-parse", "--is-shallow-repository"]).unwrap(),
            "true"
        );
        fs::write(shallow.join("source.txt"), "dirty\n").unwrap();
        let snapshots = build_snapshots(&shallow, &shallow, &spool);
        assert_ne!(snapshots.main.commit, second);
        let id = Uuid::now_v7();
        assert_eq!(snapshots.bundle(id, &[]).unwrap().len(), 1);
        let path = snapshots.spool.0.join("bundle-0");
        assert_eq!(
            git(
                &shallow,
                &[
                    "bundle",
                    "list-heads",
                    text(&path).unwrap(),
                    &format!("refs/ck-motor/{id}/snapshot"),
                ],
            )
            .unwrap(),
            format!("{} refs/ck-motor/{id}/snapshot", snapshots.main.commit)
        );
    }

    #[test]
    fn dirty_snapshot_bundle_builds_on_an_earlier_dirty_snapshot() {
        let (scratch, checkout, spool, _) = repository();
        let mirror = scratch.join("mirror");
        fs::create_dir_all(&mirror).unwrap();
        git(&mirror, &["init", "--bare", "-q"]).unwrap();
        fs::write(checkout.join("source.txt"), "previous edit\n").unwrap();
        let previous = build_snapshots(&checkout, &checkout, &spool).main.commit;
        fs::write(checkout.join("source.txt"), "current edit\n").unwrap();
        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        let held = [held(&snapshots.main.repository, &[&previous])];
        let id = Uuid::now_v7();
        assert_eq!(snapshots.bundle(id, &held).unwrap().len(), 1);
        let path = snapshots.spool.0.join("bundle-0");
        let path = text(&path).unwrap();
        git(
            &mirror,
            &[
                "fetch",
                text(&checkout).unwrap(),
                &format!("{previous}:refs/held"),
            ],
        )
        .unwrap();
        git(&mirror, &["bundle", "verify", path]).unwrap();
        git(&mirror, &["fetch", path, "refs/ck-motor/*:refs/ck-motor/*"]).unwrap();

        let delta_ref = format!("refs/ck-motor/{id}/delta");
        let anchor = git(&mirror, &["rev-parse", &delta_ref]).unwrap();
        let snapshot = &snapshots.main.commit;
        let listed = git(&mirror, &["bundle", "list-heads", path]).unwrap();
        assert_eq!(
            listed.lines().map(str::to_owned).collect::<BTreeSet<_>>(),
            BTreeSet::from([
                format!("{snapshot} refs/ck-motor/{id}/snapshot"),
                format!("{anchor} {delta_ref}"),
            ])
        );
        assert_eq!(
            git(&mirror, &["show", "-s", "--format=%T%n%P%n%s", &anchor]).unwrap(),
            format!(
                "{}\n{snapshot} {previous}\nck-motor transport reachability",
                snapshots.main.tree_hash,
            )
        );
        assert!(git(&checkout, &["cat-file", "-e", &anchor]).is_err());
    }

    #[test]
    fn offline_locked_git_dependency_is_fetched_and_reused() {
        let (_source_scratch, source, _, parent) = repository();
        fs::write(source.join("source.txt"), "second revision").unwrap();
        let commit = prepare_commit(&source, &parent);
        git(&source, &["update-ref", "refs/heads/fetched", &commit]).unwrap();
        let url = "https://example.invalid/dependency.git";

        let (scratch, checkout, spool, _) = repository();
        fs::write(
            checkout.join("Cargo.lock"),
            format!("version=4\n[[package]]\nname='dependency'\nversion='0.1.0'\nsource='git+{url}#{commit}'\n"),
        ).unwrap();
        let home = scratch.join("empty-cargo-home");
        let cache =
            crate::git_dependency_cache::Cache::new(&scratch).with_fixture_source(url, &source);
        let cache_repo = scratch.join("git-deps").join(format!(
            "{}.git",
            &format!("{:x}", Sha256::digest(url))[..16]
        ));
        for cold in [true, false] {
            let snapshots = build_snapshots(&checkout, &checkout, &spool);
            let declare = |upload: &mut Vec<BundleManifest>| {
                dependency_bundles(
                    &snapshots.git_dependencies,
                    Some(&[]),
                    false,
                    &home,
                    &cache,
                    &snapshots.spool.0,
                    upload,
                    Uuid::now_v7(),
                    false,
                )
            };
            let mut upload = Vec::new();
            if cold {
                let detail = declare(&mut upload).unwrap_err().to_string();
                assert!(
                    detail.starts_with(&format!("locked git dependency {url} at {commit}")),
                    "{detail}"
                );
                assert!(
                    detail.contains("commit is missing from both local Git caches"),
                    "{detail}"
                );
                assert!(
                    !cache_repo.exists(),
                    "transfer must not fetch a missing commit"
                );
                assert!(upload.is_empty());
            }
            fetch_locked_git_dependencies(&snapshots, &home, &cache).unwrap();
            let deps = declare(&mut upload).unwrap();
            assert_eq!(deps.len(), 1);
            assert_eq!(deps[0].url, url);
            assert_eq!(deps[0].commits, std::slice::from_ref(&commit));
            let bundle = deps[0].bundle.as_ref().expect("offline dependency bundle");
            assert_eq!(upload, std::slice::from_ref(bundle));
            assert_eq!(
                git(&cache_repo, &["rev-parse", "--is-bare-repository"]).unwrap(),
                "true"
            );
            assert_eq!(
                git(&cache_repo, &["cat-file", "-t", &commit]).unwrap(),
                "commit"
            );

            let empty = snapshots.spool.0.join("empty.git");
            fs::create_dir(&empty).unwrap();
            git(&empty, &["init", "--bare"]).unwrap();
            let path = snapshots.spool.0.join(format!("bundle-{}", bundle.index));
            git(&empty, &["bundle", "verify", text(&path).unwrap()]).unwrap();
            git(
                &empty,
                &[
                    "fetch",
                    text(&path).unwrap(),
                    &format!("refs/ck-motor/dep/{commit}"),
                ],
            )
            .unwrap();
            assert_eq!(git(&empty, &["rev-parse", "FETCH_HEAD^1"]).unwrap(), parent);
            assert!(!home.exists(), "fetch wrote into Cargo's home");
            if cold {
                // There is no runner-held commit, and the second build can no
                // longer fetch from the source. It must bundle the local copy.
                fs::remove_dir_all(&source).unwrap();
                crate::local_files::set_modified(&cache_repo, std::time::UNIX_EPOCH).unwrap();
            } else {
                assert!(
                    fs::metadata(&cache_repo).unwrap().modified().unwrap() > std::time::UNIX_EPOCH
                );
            }
        }
    }

    #[test]
    fn uncached_locked_git_dependency_is_left_to_network_jobs_cargo() {
        let (scratch, checkout, spool, commit) = repository();
        let url = "https://example.invalid/uncached.git";
        fs::write(
            checkout.join("Cargo.lock"),
            format!("version=4\n[[package]]\nname='dependency'\nversion='0.1.0'\nsource='git+{url}#{commit}'\n"),
        )
        .unwrap();
        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        let home = scratch.join("empty-cargo-home");
        let cache = crate::git_dependency_cache::Cache::new(&scratch);
        let id = Uuid::now_v7();
        let captured = crate::logging::Captured::default();
        let _guard = crate::logging::scoped(captured.clone());
        let declare = |held: &[GitDependencyCandidates], network| {
            let mut upload = Vec::new();
            let declarations = dependency_bundles(
                &snapshots.git_dependencies,
                Some(held),
                false,
                &home,
                &cache,
                &snapshots.spool.0,
                &mut upload,
                id,
                network,
            )
            .unwrap();
            assert!(upload.is_empty());
            declarations
        };

        assert!(
            declare(&[], true).is_empty(),
            "network job declared uncached locked history"
        );
        let held = [GitDependencyCandidates {
            url: url.into(),
            commits: vec![commit.clone()],
        }];
        let offline = declare(&held, false);
        assert_eq!(offline.len(), 1);
        assert_eq!(offline[0].url, url);
        assert_eq!(offline[0].commits, std::slice::from_ref(&commit));
        assert!(offline[0].bundle.is_none());
        let network = declare(&held, true);
        assert_eq!(network, offline, "runner-held history is still declared");
        assert!(
            !scratch.join("git-deps").exists(),
            "an ineligible dependency started a fetch"
        );

        let output = captured.text();
        let skips: Vec<_> = output
            .lines()
            .filter(|line| line.contains("the job's Cargo will fetch it"))
            .collect();
        assert_eq!(skips.len(), 1, "{output}");
        let skip = skips[0];
        assert!(skip.contains(" INFO "), "{skip}");
        assert!(skip.contains(&format!("job_id={id}")), "{skip}");
        assert!(skip.contains(&format!("url={url}")), "{skip}");
        assert!(skip.contains(&format!("commit={commit}")), "{skip}");
    }

    /// The Boat image's Git seed export and the runner must derive the same
    /// dependency URLs from a lockfile, or a seeded dependency is never found.
    #[test]
    fn lockfile_vectors_match_the_git_seed_export() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../script/boat-image/git-seed-vectors.json"
        ))
        .unwrap();
        let lines: Vec<&str> = vectors["lockfile"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap())
            .collect();
        let found: Vec<_> = parse_lockfile(&lines.join("\n"))
            .unwrap()
            .commits_by_url
            .into_iter()
            .flat_map(|(url, commits)| {
                commits
                    .into_iter()
                    .map(move |commit| serde_json::json!({"url": url, "commit": commit}))
            })
            .collect();
        assert_eq!(serde_json::Value::from(found), vectors["sources"]);
    }

    #[test]
    fn local_git_dependency_detail_bounds_paths_and_does_not_log_the_source() {
        let captured = crate::logging::Captured::default();
        let _guard = crate::logging::scoped(captured.clone());
        let url = "file://fixture:private-token@localhost/private-source/dep";
        let lockfile = Path::new("nested\n\u{1b}")
            .join("é".repeat(REFUSAL_DETAIL_MAX_BYTES))
            .join("Cargo.lock");
        let mut content = String::new();
        for source in [
            format!("{url}?token=private-query"),
            format!("{url}#invalid-private-commit"),
            "https://example.invalid/unlocked".into(),
        ] {
            content.push_str(&format!(
                "[[package]]\nname='dependency'\nversion='0.1.0'\nsource='git+{source}'\n"
            ));
        }
        let detail = parse_lockfile_at(&content, &lockfile)
            .unwrap()
            .local_source_refusal
            .unwrap()
            .detail(2, Path::new("hidden-parent").join("repo\tname").as_path());
        assert!(detail.len() <= REFUSAL_DETAIL_MAX_BYTES, "{detail}");
        assert!(
            detail.contains(r"sibling checkout #2 repo\tname"),
            "{detail}"
        );
        assert!(detail.contains(r"nested\n\u{1b}"), "{detail}");
        assert!(detail.contains("Cargo.lock"), "{detail}");
        assert!(
            detail.contains("Use an https:// or ssh:// Git URL or a path dependency."),
            "{detail}"
        );
        assert!(!detail.chars().any(char::is_control), "{detail:?}");
        let logs = captured.text();
        assert!(logs.contains("https://example.invalid/unlocked"), "{logs}");
        for forbidden in [
            "hidden-parent",
            "private-token",
            "/private-source/dep",
            "private-query",
            "invalid-private-commit",
        ] {
            assert!(!detail.contains(forbidden), "{detail}");
            assert!(!logs.contains(forbidden), "{logs}");
        }
    }

    // macOS refuses file names that are not UTF-8, and Windows has none.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn lockfile_discovery_preserves_non_utf8_tree_paths() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let (_scratch, checkout, spool, commit) = repository();
        fs::write(checkout.join(OsStr::from_bytes(b"input-\xff.txt")), "data").unwrap();
        let crate_dir = checkout.join(OsStr::from_bytes(b"crate-\xfe"));
        fs::create_dir(&crate_dir).unwrap();
        fs::write(crate_dir.join("Cargo.toml"), "[workspace]\n").unwrap();
        let url = "https://example.invalid/locked.git";
        fs::write(
            crate_dir.join("Cargo.lock"),
            format!("version=4\n[[package]]\nname='dependency'\nversion='0.1.0'\nsource='git+{url}#{commit}'\n"),
        )
        .unwrap();

        let snapshot = build_snapshots(&checkout, &checkout, &spool);
        assert_eq!(
            snapshot.git_dependencies,
            BTreeMap::from([(url.into(), vec![commit])])
        );
    }

    #[test]
    fn cargos_cache_is_asked_once_for_all_commits_of_a_dependency() {
        let (scratch, dependency, _, first) = repository();
        let commit = |name: &str, parent: &str| {
            fs::write(dependency.join(name), format!("# {name}\n")).unwrap();
            let commit = prepare_commit(&dependency, parent);
            git(&dependency, &["reset", "--hard", &commit]).unwrap();
            commit
        };
        let second = commit("source.txt", &first);
        let home = scratch.join("cargo");
        let clone = |name: &str| {
            let path = home.join("git/db").join(name);
            git(
                &dependency,
                &["clone", "-q", "--bare", ".", text(&path).unwrap()],
            )
            .unwrap();
            path
        };
        fs::create_dir_all(home.join("git/db/dep-0")).unwrap();
        let older = clone("dep-a");
        let third = commit(".gitmodules", &second);
        let newer = clone("dep-b");
        clone("other-a");
        let unknown = "a".repeat(40);
        let url = "https://example.invalid/dep.git";
        let sources = BTreeMap::from([(
            url.to_owned(),
            vec![
                first.clone(),
                second.clone(),
                third.clone(),
                unknown.clone(),
            ],
        )]);

        let before = GIT_COMMANDS.get();
        let found = cached_commits(&home, &sources);
        // One for each repository with the dependency's name, also for the
        // empty folder that an interrupted Cargo left.
        assert_eq!(GIT_COMMANDS.get() - before, 3);
        let found: Vec<_> = [&first, &second, &third, &unknown]
            .into_iter()
            .map(|commit| {
                found
                    .get(&(url, commit.as_str()))
                    .map(|cached| (&cached.repository, cached.submodules))
            })
            .collect();
        // The first repository by name wins.
        assert_eq!(
            found,
            [
                Some((&older, false)),
                Some((&older, false)),
                Some((&newer, true)),
                None
            ]
        );
    }

    #[test]
    fn network_job_skips_a_dependency_whose_bundle_fails_and_ships_the_next() {
        let (scratch, dependency, spool, commit) = repository();
        let home = scratch.join("cargo-home");
        let broken = home.join("git/db/broken-test");
        fs::create_dir_all(&broken).unwrap();
        git(&broken, &["init", "--bare", "-q"]).unwrap();
        // A cached commit object alone is insufficient: its tree/history may
        // have been lost. The failed bundle must not poison index 0.
        let object = Path::new(&commit[..2]).join(&commit[2..]);
        fs::create_dir_all(broken.join("objects").join(&commit[..2])).unwrap();
        fs::copy(
            dependency.join(".git/objects").join(&object),
            broken.join("objects").join(&object),
        )
        .unwrap();
        let good = home.join("git/db/good-test");
        git(&dependency, &["clone", "--bare", ".", text(&good).unwrap()]).unwrap();
        let broken = "https://example.invalid/broken.git".to_owned();
        let good = "https://example.invalid/good.git".to_owned();
        let sources = BTreeMap::from([
            (broken, vec![commit.clone()]),
            (good.clone(), vec![commit.clone()]),
        ]);
        let mut upload = Vec::new();
        let declarations = dependency_bundles(
            &sources,
            Some(&[]),
            false,
            &home,
            &crate::git_dependency_cache::Cache::new(&scratch),
            &spool,
            &mut upload,
            Uuid::now_v7(),
            true,
        )
        .unwrap();
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0].url, good);
        assert_eq!(declarations[0].commits, vec![commit.clone()]);
        assert_eq!(upload.len(), 1);
        assert_eq!(declarations[0].bundle.as_ref(), Some(&upload[0]));
        assert_eq!(upload[0].index, 0);
        assert_eq!(
            git(
                &dependency,
                &[
                    "bundle",
                    "list-heads",
                    text(&spool.join("bundle-0")).unwrap()
                ]
            )
            .unwrap(),
            format!("{commit} refs/ck-motor/dep/{commit}")
        );
    }

    /// Commits named as prerequisites in a bundle's header.
    fn prerequisites(bundle: &Path) -> Vec<String> {
        let bytes = fs::read(bundle).unwrap();
        bytes
            .split(|&byte| byte == b'\n')
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.strip_prefix(b"-"))
            .map(|line| String::from_utf8(line[..40].to_vec()).unwrap())
            .collect()
    }

    #[test]
    fn git_dependency_bundle_leaves_out_history_the_runner_holds() {
        let (scratch, dependency, _, first) = repository();
        // Hashes do not compress, so a bundle's size shows whether it has this file.
        let large: Vec<u8> = (0..8192u32)
            .flat_map(|block| Sha256::digest(block.to_le_bytes()))
            .collect();
        fs::write(dependency.join("large"), &large).unwrap();
        let base = prepare_commit(&dependency, &first);
        let change = |name: &str, parent: &str| {
            fs::write(dependency.join("source.txt"), name).unwrap();
            let commit = prepare_commit(&dependency, parent);
            let reference = format!("refs/heads/{name}");
            git(&dependency, &["update-ref", &reference, &commit]).unwrap();
            commit
        };
        let wanted = change("wanted", &base);
        let descendant = change("descendant", &wanted);
        let diverged = change("diverged", &base);
        let treeless = change("treeless", &base);
        let url = "https://example.invalid/held.git";
        let home = scratch.join("cargo-home");
        let cache = home.join("git/db/held-test");
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        git(
            &dependency,
            &["clone", "--bare", ".", text(&cache).unwrap()],
        )
        .unwrap();
        let tree = git(&cache, &["rev-parse", &format!("{treeless}^{{tree}}")]).unwrap();
        fs::remove_file(cache.join("objects").join(&tree[..2]).join(&tree[2..])).unwrap();

        let sources = BTreeMap::from([(url.to_owned(), vec![wanted.clone()])]);
        let bundle = |name: &str, deltas, held: Vec<&String>| {
            let spool = scratch.join(format!("spool-{name}"));
            fs::create_dir(&spool).unwrap();
            let held = [
                GitDependencyCandidates {
                    url: url.into(),
                    commits: held.into_iter().cloned().collect(),
                },
                // Another repository's mirror says nothing about this one.
                GitDependencyCandidates {
                    url: "https://example.invalid/other.git".into(),
                    commits: vec![descendant.clone()],
                },
            ];
            let mut upload = Vec::new();
            let mut declarations = dependency_bundles(
                &sources,
                Some(&held),
                deltas,
                &home,
                &crate::git_dependency_cache::Cache::new(&scratch),
                &spool,
                &mut upload,
                Uuid::now_v7(),
                false,
            )
            .unwrap();
            let declaration = declarations.pop().unwrap();
            assert!(declarations.is_empty(), "{name}");
            assert_eq!(declaration.url, url, "{name}");
            assert_eq!(declaration.commits, std::slice::from_ref(&wanted), "{name}");
            assert_eq!(declaration.bundle, upload.pop(), "{name}");
            assert!(upload.is_empty(), "{name}");
            declaration.bundle.map(|manifest| {
                let path = spool.join("bundle-0");
                let bytes = fs::read(&path).unwrap();
                assert_eq!(manifest.length, bytes.len() as u64, "{name}");
                assert_eq!(
                    manifest.sha256,
                    format!("{:x}", Sha256::digest(&bytes)),
                    "{name}"
                );
                assert_eq!(
                    git(&cache, &["bundle", "list-heads", text(&path).unwrap()]).unwrap(),
                    format!("{wanted} refs/ck-motor/dep/{wanted}"),
                    "{name}"
                );
                (prerequisites(&path), bytes.len())
            })
        };

        let absent = "a".repeat(40);
        for (name, held) in [
            ("ancestor", vec![&base]),
            ("diverged", vec![&diverged]),
            ("several", vec![&absent, &treeless, &diverged, &base]),
        ] {
            let (prerequisites, length) = bundle(name, true, held).unwrap();
            assert_eq!(prerequisites, std::slice::from_ref(&base), "{name}");
            assert!(length < large.len() / 20, "{name}: {length} bytes");
        }
        assert!(
            bundle("contained", true, vec![&descendant]).is_none(),
            "the runner already has the commit behind the one it holds"
        );
        for (name, deltas, held) in [
            ("nothing-held", true, vec![]),
            ("unknown-commit", true, vec![&absent]),
            ("tree-missing-here", true, vec![&treeless]),
            ("old-runner", false, vec![&base]),
            ("old-runner-contained", false, vec![&descendant]),
        ] {
            let (prerequisites, length) = bundle(name, deltas, held).unwrap();
            assert!(prerequisites.is_empty(), "{name}: {prerequisites:?}");
            assert!(length > large.len(), "{name}: {length} bytes");
        }
    }

    #[test]
    fn sibling_lockfile_git_dependency_arrives_as_bundle() {
        const CHILD: &str = "MOTOR_TEST_SIBLING_DEPENDENCY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Give the transfer its own Cargo cache without changing other tests' environment.
            let home = ScratchDir::new("motor-sibling-cargo-home");
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "snapshot::tests::sibling_lockfile_git_dependency_arrives_as_bundle",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("CARGO_HOME", home.as_ref())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "sibling transfer failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let (_dependency_scratch, dependency, _, commit) = repository();
        let cache = cargo_home().unwrap().join("git/db/sibling-dependency-test");
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        git(
            &dependency,
            &["clone", "--bare", ".", text(&cache).unwrap()],
        )
        .unwrap();
        let (_scratch, checkout, spool, _) = repository();
        let (_sibling_scratch, sibling, _, _) = repository();
        let url = "https://example.invalid/sibling-dependency.git";
        fs::write(
            sibling.join("Cargo.lock"),
            format!("version=4\n[[package]]\nname='dependency'\nversion='0.1.0'\nsource='git+{url}#{commit}'\n"),
        )
        .unwrap();
        assert!(!checkout.join("Cargo.lock").exists());
        let snapshots = Snapshots::build(
            &Config::default(),
            text(&checkout).unwrap(),
            text(&checkout).unwrap(),
            &[text(&sibling).unwrap().to_owned()],
            &spool,
            Uuid::now_v7(),
            None,
        )
        .unwrap_or_else(|failure| panic!("{}", failure.check));
        // Only the captured lockfile may select dependencies, not later caller edits.
        fs::write(sibling.join("Cargo.lock"), "invalid later lockfile").unwrap();
        let motor_cache = crate::git_dependency_cache::Cache::new(&spool);
        let (_, dependencies, upload) = snapshots
            .transfer_bundles(Uuid::now_v7(), &[], Some(&[]), false, &motor_cache, false)
            .unwrap();
        assert_eq!(dependencies.len(), 1, "sibling dependency was not declared");
        assert_eq!(dependencies[0].url, url);
        assert_eq!(dependencies[0].commits, vec![commit.clone()]);
        let manifest = dependencies[0]
            .bundle
            .as_ref()
            .expect("cold dependency bundle");
        assert!(upload.contains(manifest));
        let bundle = snapshots.spool.0.join(format!("bundle-{}", manifest.index));
        let heads = git(&checkout, &["bundle", "list-heads", text(&bundle).unwrap()]).unwrap();
        assert_eq!(heads, format!("{commit} refs/ck-motor/dep/{commit}"));
        let held = [GitDependencyCandidates {
            url: url.into(),
            commits: vec![commit],
        }];
        let (_, dependencies, _) = snapshots
            .transfer_bundles(Uuid::now_v7(), &[], Some(&held), false, &motor_cache, false)
            .unwrap();
        assert!(dependencies[0].bundle.is_none());
    }

    #[test]
    fn nested_lockfile_commits_are_shipped_from_main_and_siblings() {
        let (scratch, checkout, spool, _) = repository();
        let (_other, sibling, _, _) = repository();
        let (_dep, dependency, _, a) = repository();
        fs::write(dependency.join("source.txt"), "second commit").unwrap();
        let b = prepare_commit(&dependency, &a);
        git(&dependency, &["update-ref", "refs/heads/nested", &b]).unwrap();
        let home = scratch.join("cargo-home");
        let cache = home.join("git/db/nested-test");
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        git(
            &dependency,
            &["clone", "--bare", ".", text(&cache).unwrap()],
        )
        .unwrap();
        let url = "https://example.invalid/nested.git";
        for (root, commit) in [(&checkout, &a), (&sibling, &b)] {
            fs::create_dir(root.join("nested")).unwrap();
            fs::write(root.join("nested/Cargo.toml"), "[workspace]\n").unwrap();
            fs::write(root.join("nested/Cargo.lock"), format!("version=4\n[[package]]\nname='dependency'\nversion='0.1.0'\nsource='git+{url}#{commit}'\n")).unwrap();
            fs::create_dir(root.join("orphan")).unwrap();
            fs::write(
                root.join("orphan/Cargo.lock"),
                "invalid lock without manifest",
            )
            .unwrap();
        }
        let snapshots = Snapshots::build(
            &Config::default(),
            text(&checkout).unwrap(),
            text(&checkout).unwrap(),
            &[text(&sibling).unwrap().to_owned()],
            &spool,
            Uuid::now_v7(),
            None,
        )
        .unwrap_or_else(|e| panic!("{}", e.check));
        let mut expected = vec![a, b];
        expected.sort();
        assert_eq!(snapshots.git_dependencies.get(url), Some(&expected));
        let mut upload = Vec::new();
        let declarations = dependency_bundles(
            &snapshots.git_dependencies,
            Some(&[]),
            false,
            &home,
            &crate::git_dependency_cache::Cache::new(&scratch),
            &snapshots.spool.0,
            &mut upload,
            Uuid::now_v7(),
            false,
        )
        .unwrap();
        assert_eq!(
            declarations
                .iter()
                .flat_map(|d| d.commits.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(upload.len(), 2);
        for declaration in declarations {
            let manifest = declaration.bundle.expect("nested commit bundle");
            let bundle = snapshots.spool.0.join(format!("bundle-{}", manifest.index));
            assert_eq!(
                git(&checkout, &["bundle", "list-heads", text(&bundle).unwrap()]).unwrap(),
                format!(
                    "{} refs/ck-motor/dep/{}",
                    declaration.commits[0], declaration.commits[0]
                )
            );
        }
    }

    #[test]
    fn transfer_bundles_twice_with_git_dependency() {
        const CHILD: &str = "MOTOR_TEST_TRANSFER_BUNDLES_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Isolate Cargo's cache without changing the parent test process's environment.
            let home = ScratchDir::new("motor-transfer-cargo-home");
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "snapshot::tests::transfer_bundles_twice_with_git_dependency",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("CARGO_HOME", home.as_ref())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated transfer test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let (_dependency_scratch, dependency, _, commit) = repository();
        let cache = cargo_home()
            .unwrap()
            .join("git/db/transfer-dependency-test");
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        git(
            &dependency,
            &["clone", "--bare", ".", text(&cache).unwrap()],
        )
        .unwrap();
        let (scratch, checkout, spool, _) = repository();
        let url = "https://example.invalid/transfer-dependency.git";
        fs::write(
            checkout.join("Cargo.lock"),
            format!(
                "version = 3\n[[package]]\nname = \"dependency\"\nversion = \"0.1.0\"\nsource = \"git+{url}#{commit}\"\n"
            ),
        )
        .unwrap();
        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        let id = Uuid::now_v7();
        let motor_cache = crate::git_dependency_cache::Cache::new(&scratch);
        let (workspace, dependencies, upload) = snapshots
            .transfer_bundles(id, &[], Some(&[]), false, &motor_cache, false)
            .unwrap();
        assert_eq!(workspace.len(), 1);
        assert_eq!(dependencies.len(), 1);
        assert_eq!(upload.len(), 2);

        let spool = &snapshots.spool.0;
        let dependency_repository = fs::read_dir(spool)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .is_some_and(|name| name.starts_with("dependency-") && name.ends_with(".git"))
            })
            .unwrap();
        fs::write(dependency_repository.join("stale"), "old repository").unwrap();
        fs::write(spool.join("bundle-1.lock"), "abandoned lock").unwrap();
        fs::write(spool.join("bundle-99"), "old bundle").unwrap();
        fs::create_dir(spool.join("dependency-99.git")).unwrap();
        fs::write(spool.join("unrelated"), "keep").unwrap();
        let outside = scratch.join("outside-spool");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, spool.join("dependency-98.git")).unwrap();

        let (workspace, dependencies, upload) = snapshots
            .transfer_bundles(id, &[], Some(&[]), false, &motor_cache, false)
            .expect("a second transfer must regenerate the job's bundles");
        assert_eq!(workspace.len(), 1);
        assert_eq!(dependencies.len(), 1);
        assert_eq!(upload.len(), 2);
        assert_eq!(workspace[0], upload[0]);
        assert_eq!(dependencies[0].url, url);
        assert_eq!(dependencies[0].commits, vec![commit]);
        assert_eq!(dependencies[0].bundle.as_ref(), Some(&upload[1]));
        for manifest in &upload {
            let bytes = fs::read(spool.join(format!("bundle-{}", manifest.index))).unwrap();
            assert_eq!(manifest.length, bytes.len() as u64);
            assert_eq!(manifest.sha256, format!("{:x}", Sha256::digest(&bytes)));
        }
        assert!(!dependency_repository.exists(), "old dependency repository");
        for stale in [
            "bundle-1.lock",
            "bundle-99",
            "dependency-99.git",
            "dependency-98.git",
        ] {
            assert!(!spool.join(stale).exists(), "stale artifact: {stale}");
        }
        assert_eq!(fs::read_to_string(spool.join("unrelated")).unwrap(), "keep");
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "keep");
    }

    fn held(repository: &str, commits: &[&str]) -> RepositoryCandidates {
        RepositoryCandidates {
            repository: repository.into(),
            commits: commits.iter().map(|c| (*c).to_owned()).collect(),
        }
    }

    #[test]
    fn another_attempt_offers_the_same_history_without_walking_it_again() {
        let (_scratch, checkout, spool, first) = repository();
        fs::write(checkout.join("source.txt"), "second\n").unwrap();
        let second = prepare_commit(&checkout, &first);
        git(&checkout, &["reset", "--hard", &second]).unwrap();
        let mut snapshots = build_snapshots(&checkout, &checkout, &spool);
        let repository = snapshots.main.repository.clone();
        let offer = |snapshots: &Snapshots, previous: &str| {
            let before = GIT_COMMANDS.get();
            let previous = BTreeMap::from([(repository.clone(), previous.to_owned())]);
            let offered = snapshots.candidates(&previous).remove(0).commits;
            (offered, GIT_COMMANDS.get() - before)
        };
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        assert_eq!(
            offer(&snapshots, &old),
            (vec![second.clone(), old, first.clone()], 1)
        );
        // What the last job sent can change between two attempts.
        assert_eq!(
            offer(&snapshots, &new),
            (vec![second, new.clone(), first.clone()], 0)
        );
        snapshots.main.head = first.clone();
        snapshots.main.commit = first.clone();
        assert_eq!(offer(&snapshots, &new), (vec![first, new], 1));
    }

    #[test]
    fn many_held_commits_cost_no_more_git_processes_and_give_the_same_bundle() {
        let (scratch, checkout, spool, first) = repository();
        let mut chain = vec![first];
        for i in 0..5 {
            fs::write(checkout.join("source.txt"), format!("{i}\n")).unwrap();
            let next = prepare_commit(&checkout, chain.last().unwrap());
            git(&checkout, &["reset", "--hard", &next]).unwrap();
            chain.push(next);
        }
        // An earlier snapshot of uncommitted edits: beside today's one, not
        // behind it.
        // Too random to become small by packing.
        let large: Vec<u8> = (0..1000_u32)
            .flat_map(|i| Sha256::digest(i.to_le_bytes()))
            .collect();
        fs::write(checkout.join("large"), large).unwrap();
        let earlier = snapshot(&checkout, "test".into(), &spool, 7, false).unwrap();
        fs::write(checkout.join("source.txt"), "edited\n").unwrap();
        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        let mut answer = held(
            &snapshots.main.repository,
            &[chain[4].as_str(), earlier.commit.as_str()],
        );
        let bundle = |held: &RepositoryCandidates| {
            snapshots.spool.clear_bundles().unwrap();
            let before = GIT_COMMANDS.get();
            let bundles = snapshots
                .bundle(Uuid::now_v7(), std::slice::from_ref(held))
                .unwrap();
            assert_eq!(bundles.len(), 1);
            (
                GIT_COMMANDS.get() - before,
                prerequisites(&snapshots.spool.0.join("bundle-0")),
            )
        };
        let few = bundle(&answer);
        // Commits this checkout doesn't have, one that is no ID, and more history.
        answer
            .commits
            .extend((0..100).map(|i| format!("{i:040x}")).chain(["HEAD".into()]));
        answer.commits.extend(chain[..4].iter().cloned());
        let many = bundle(&answer);
        assert_eq!(many.0, few.0);
        assert!(few.1.contains(&earlier.commit), "{few:?}");
        assert!(many.1.contains(&earlier.commit), "{many:?}");

        let mirror = scratch.join("mirror");
        fs::create_dir_all(&mirror).unwrap();
        git(&mirror, &["init", "--bare", "-q"]).unwrap();
        for (i, commit) in [&chain[4], &earlier.commit].into_iter().enumerate() {
            let reference = format!("refs/heads/held-{i}");
            git(&checkout, &["update-ref", &reference, commit]).unwrap();
            let refspec = format!("{reference}:{reference}");
            git(&mirror, &["fetch", text(&checkout).unwrap(), &refspec]).unwrap();
        }
        let path = snapshots.spool.0.join("bundle-0");
        assert!(
            fs::metadata(&path).unwrap().len() < 5_000,
            "the large file is on the runner already"
        );
        git(
            &mirror,
            &[
                "fetch",
                text(&path).unwrap(),
                "refs/ck-motor/*:refs/ck-motor/*",
            ],
        )
        .unwrap();
        assert_eq!(
            git(
                &mirror,
                &["rev-parse", &format!("{}^{{tree}}", snapshots.main.commit)]
            )
            .unwrap(),
            snapshots.main.tree_hash
        );
    }

    #[test]
    fn no_bundle_when_runner_holds_the_snapshot_but_one_when_it_holds_only_head() {
        let (_scratch, checkout, spool, head) = repository();
        fs::write(checkout.join("source.txt"), "uncommitted edit\n").unwrap();
        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        assert_ne!(snapshots.main.commit, head);
        let repository = snapshots.main.repository.clone();
        for (commit, bundles) in [(&snapshots.main.commit, 0), (&head, 1)] {
            let held = [held(&repository, &[commit])];
            assert_eq!(
                snapshots.bundle(Uuid::now_v7(), &held).unwrap().len(),
                bundles
            );
        }
    }

    /// The runner holds a commit that descends from the snapshot, such as a
    /// later snapshot ref of the same branch, so it has every object already.
    /// `git bundle create` would refuse the empty bundle and fail the job.
    #[test]
    fn no_bundle_when_runner_holds_a_descendant_of_the_snapshot() {
        let (_scratch, checkout, spool, head) = repository();
        let snapshots = build_snapshots(&checkout, &checkout, &spool);
        assert_eq!(snapshots.main.commit, head);
        fs::write(checkout.join("source.txt"), "later\n").unwrap();
        let later = prepare_commit(&checkout, &head);
        let warm = [held(&snapshots.main.repository, &[&later])];
        assert!(snapshots.bundle(Uuid::now_v7(), &warm).unwrap().is_empty());
        assert_eq!(snapshots.bundle(Uuid::now_v7(), &[]).unwrap().len(), 1);
    }

    /// Each repository is decided on its own: a sibling the runner already
    /// covers gets no bundle while the main repository still gets one, and
    /// the other way round, with manifest indexes numbered from zero.
    #[test]
    fn sibling_and_main_bundles_are_skipped_independently() {
        let (scratch, checkout, spool, head) = repository();
        git(&checkout, &["branch", "-m", "feature"]).unwrap();
        git(
            &scratch,
            &["clone", "-q", text(&checkout).unwrap(), "sibling"],
        )
        .unwrap();
        let sibling = canonicalize(scratch.join("sibling")).unwrap();
        fs::write(sibling.join("source.txt"), "sibling edit\n").unwrap();
        let root = canonicalize(&checkout).unwrap();
        let snapshots = Snapshots::build(
            &Config::default(),
            text(&root).unwrap(),
            text(&root).unwrap(),
            &[text(&sibling).unwrap().to_string()],
            &spool,
            Uuid::now_v7(),
            None,
        )
        .unwrap_or_else(|failure| panic!("{}", failure.check));
        let main = snapshots.main.repository.clone();
        let sibling_snapshot = &snapshots.siblings[0];
        assert_ne!(sibling_snapshot.commit, head);
        // A later commit in the sibling, descending from its snapshot.
        fs::write(sibling.join("source.txt"), "sibling later\n").unwrap();
        let later = prepare_commit(&sibling, &sibling_snapshot.commit);
        let sibling_repository = sibling_snapshot.repository.clone();

        let covered_sibling = [held(&sibling_repository, &[&later])];
        let manifests = snapshots.bundle(Uuid::now_v7(), &covered_sibling).unwrap();
        assert_eq!(manifests.len(), 1);
        assert_eq!(
            (manifests[0].index, manifests[0].repository.as_str()),
            (0, main.as_str())
        );

        let covered_main = [held(&main, &[&head])];
        let manifests = snapshots.bundle(Uuid::now_v7(), &covered_main).unwrap();
        assert_eq!(manifests.len(), 1);
        assert_eq!(
            (manifests[0].index, manifests[0].repository.as_str()),
            (0, sibling_repository.as_str())
        );

        let both = [held(&main, &[&head]), held(&sibling_repository, &[&later])];
        assert!(snapshots.bundle(Uuid::now_v7(), &both).unwrap().is_empty());
    }

    #[test]
    fn waits_for_git_operation_before_capturing_head() {
        let (_scratch, checkout, spool, initial) = repository();
        fs::write(checkout.join("source.txt"), "after commit\n").unwrap();
        let next = prepare_commit(&checkout, &initial);
        let lock = index_lock_path(&checkout).unwrap();
        fs::write(&lock, b"held").unwrap();

        let commit_checkout = checkout.clone();
        let commit_lock = lock.clone();
        let next_head = next.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            git(&commit_checkout, &["update-ref", "HEAD", &next_head]).unwrap();
            fs::remove_file(commit_lock).unwrap();
        });

        let started = Instant::now();
        let snapshot =
            snapshot_with_hook(&checkout, "repo".into(), &spool, 0, false, |_| {}).unwrap();
        writer.join().unwrap();

        assert!(started.elapsed() >= Duration::from_millis(250));
        assert_eq!(snapshot.head, next);
        assert_ne!(snapshot.head, initial);
        assert!(!lock.exists());
    }

    #[test]
    fn refuses_when_git_operation_lock_does_not_clear() {
        let (_scratch, checkout, spool, _) = repository();
        let lock = index_lock_path(&checkout).unwrap();
        fs::write(&lock, b"held").unwrap();
        let timeout = Duration::from_millis(220);
        let started = Instant::now();

        let failure = snapshot_with_hook_and_timeout(
            &checkout,
            "repo".into(),
            &spool,
            0,
            false,
            timeout,
            &[],
            |_| {},
        )
        .err()
        .expect("a held Git lock must refuse the snapshot");

        let expected = format!(
            "a git operation is still running in {} ({} exists); retry when it finishes, or remove the lock if no git process is running",
            checkout.display(),
            lock.display()
        );
        assert_eq!(failure.check, expected);
        assert!(started.elapsed() >= timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(lock.exists(), "snapshot must not remove the caller's lock");
    }

    #[test]
    fn lock_appearing_during_capture_forces_a_retry() {
        let (_scratch, checkout, spool, initial) = repository();
        let lock = index_lock_path(&checkout).unwrap();
        let mut remover = None;
        let mut attempts = Vec::new();

        let snapshot = snapshot_with_hook(&checkout, "repo".into(), &spool, 0, false, |attempt| {
            attempts.push(attempt);
            if attempt == 0 {
                fs::write(&lock, b"held").unwrap();
                let lock = lock.clone();
                remover = Some(thread::spawn(move || {
                    thread::sleep(Duration::from_millis(150));
                    fs::remove_file(lock).unwrap();
                }));
            }
        })
        .unwrap();
        remover.unwrap().join().unwrap();

        assert_eq!(attempts, [0, 1]);
        assert_eq!(snapshot.head, initial);
        assert!(!lock.exists());
    }

    #[test]
    fn linked_worktree_uses_its_own_index_lock_path() {
        let (_scratch, checkout, spool, _) = repository();
        let linked = checkout.parent().unwrap().join("linked");
        git(
            &checkout,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        )
        .unwrap();
        let main_lock = index_lock_path(&checkout).unwrap();
        let linked_lock = index_lock_path(&linked).unwrap();
        assert_ne!(main_lock, linked_lock);
        fs::write(&linked_lock, b"held").unwrap();

        let failure = snapshot_with_hook_and_timeout(
            &linked,
            "repo".into(),
            &spool,
            0,
            false,
            Duration::from_millis(120),
            &[],
            |_| {},
        )
        .err()
        .expect("the linked worktree lock must refuse the snapshot");

        assert_eq!(
            failure.check,
            format!(
                "a git operation is still running in {} ({} exists); retry when it finishes, or remove the lock if no git process is running",
                linked.display(),
                linked_lock.display()
            )
        );
        assert!(linked_lock.exists());
    }
}
