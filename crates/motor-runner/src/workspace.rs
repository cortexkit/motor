use crate::caller_path as paths;
use crate::setup_control::output;
#[cfg(test)]
use crate::storage::atomic_json;
use crate::storage::{invalid, Catalog, Workspace};
use motor_protocol::*;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::path::Component;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex},
    time::Instant,
};

pub(crate) mod dependencies;
#[cfg(test)]
mod fetch_tests;
#[cfg(unix)]
mod guest_scan;
#[cfg(unix)]
mod scan_path;
#[cfg(unix)]
use scan_path::matches_snapshots;
mod reset;
#[cfg(all(test, unix))]
pub(crate) mod source_env_tests;
mod transfer;
pub(crate) use dependencies::validate_dependencies;
pub(crate) use transfer::bounded_fetch_detail;

/// A file in each JavaScript install and manager cache entry naming the
/// mirror (`name` of the repository root) whose installs created it, so the
/// entry can be retired with that repository.
pub(crate) const JAVASCRIPT_CACHE_OWNER: &str = "motor-repository";

pub(crate) fn name(path: &str) -> String {
    format!("{:x}", Sha256::digest(path.as_bytes()))
}

pub(crate) fn mirror_identity(mirror: &Path) -> (Option<String>, Option<String>) {
    let config = mirror.join("config");
    let Some(config) = config.to_str() else {
        return (None, None);
    };
    let read = |key| {
        git(
            mirror,
            &["config", "--no-includes", "--file", config, "--get", key],
        )
        .ok()
    };
    let repository = read("motor.repository");
    let dependency = read("motor.dependency-url");
    let key_matches = |identity: &str| {
        mirror
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.trim_end_matches(".git") == name(identity))
    };
    match (repository, dependency) {
        (Some(repository), None)
            if repository.starts_with('/')
                && !repository.chars().any(char::is_control)
                && key_matches(&repository) =>
        {
            (Some(repository), None)
        }
        (None, Some(dependency))
            if dependencies::valid_url(&dependency) && key_matches(&dependency) =>
        {
            (None, Some(dependency))
        }
        _ => (None, None),
    }
}

pub(crate) fn write_mirror_identity(mirror: &Path, key: &str, value: &str) -> io::Result<()> {
    let config = mirror.join("config");
    git(
        mirror,
        &[
            "config",
            "--file",
            config
                .to_str()
                .ok_or_else(|| invalid("mirror config path"))?,
            key,
            value,
        ],
    )
    .map(|_| ())
}

fn git_command(path: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(path)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_VALUE_0");
    command
}

/// Runs `command` with `input` on its standard input.
fn git_input(mut command: Command, input: &[u8]) -> io::Result<Output> {
    crate::setup_control::output_with_input(&mut command, input)
}

pub(crate) fn git(path: &Path, args: &[&str]) -> io::Result<String> {
    let output = output(git_command(path).args(args))?;
    if !output.status.success() {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string())
}

/// `git` with its standard output returned byte for byte, for output that
/// carries paths: a path need not be valid UTF-8.
pub(crate) fn git_bytes(path: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = output(git_command(path).args(args))?;
    if !output.status.success() {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(output.stdout)
}

pub(crate) fn delete_refs(path: &Path, references: &[String]) -> io::Result<()> {
    if references.is_empty() {
        return Ok(());
    }
    let mut input = String::from("start\n");
    for reference in references {
        input.push_str(&format!("delete {reference}\n"));
    }
    input.push_str("prepare\ncommit\n");
    let mut command = git_command(path);
    command.args(["update-ref", "--stdin"]);
    let output = git_input(command, input.as_bytes())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(invalid(String::from_utf8_lossy(&output.stderr)))
    }
}

/// Point each named ref at its commit in one transaction. Git refuses a target
/// object the repository does not have, so a successful call proves every
/// commit is present and now a ref target.
pub(crate) fn update_refs(path: &Path, references: &[(String, String)]) -> io::Result<()> {
    if references.is_empty() {
        return Ok(());
    }
    let mut input = String::from("start\n");
    for (reference, commit) in references {
        input.push_str(&format!("update {reference} {commit}\n"));
    }
    input.push_str("prepare\ncommit\n");
    let mut command = git_command(path);
    command.args(["update-ref", "--stdin"]);
    let output = git_input(command, input.as_bytes())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(invalid(String::from_utf8_lossy(&output.stderr)))
    }
}

/// Copies the objects a checkout borrows from the mirror into the checkout, so
/// that Git works in a job, which can't read the mirror. A checkout that borrows
/// nothing is left alone: `git repack` goes through its whole history.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn dissociate_checkout(path: &Path) -> io::Result<()> {
    let alternates = path.join(".git/objects/info/alternates");
    if !alternates.is_file() {
        return Ok(());
    }
    #[cfg(test)]
    crate::test_cleanup::record_checkout_work("repack", path);
    crate::setup_log::phase("dissociate checkout", || git(path, &["repack", "-a", "-d"]))?;
    fs::remove_file(alternates)
}

/// Preserve force-added ignored inputs as staged additions when HEAD is restored
/// to the caller's commit. Otherwise verification and jobs see them as untracked
/// ignored files, even though they were included in the snapshot tree.
fn stage_snapshot_ignored(path: &Path, tree_hash: &str) -> io::Result<()> {
    let added = output(git_command(path).args([
        "diff-tree",
        "--no-renames",
        "-r",
        "-z",
        "--name-only",
        "--diff-filter=A",
        "HEAD",
        tree_hash,
    ]))?;
    if !added.status.success() {
        return Err(invalid(String::from_utf8_lossy(&added.stderr)));
    }
    if added.stdout.is_empty() {
        return Ok(());
    }
    let mut check_paths = Vec::with_capacity(added.stdout.len());
    for name in added.stdout.split_inclusive(|&byte| byte == 0) {
        check_paths.extend_from_slice(b"./");
        check_paths.extend_from_slice(name);
    }
    let mut check = git_command(path);
    // check-ignore refuses literal-pathspec mode; ./ keeps a leading colon literal.
    check.args(["check-ignore", "-z", "--stdin", "--no-index"]);
    let ignored = git_input(check, &check_paths)?;
    // check-ignore returns 1 when none of the additions match an ignore rule.
    if !ignored.status.success() && ignored.status.code() != Some(1) {
        return Err(invalid(String::from_utf8_lossy(&ignored.stderr)));
    }
    if ignored.stdout.is_empty() {
        return Ok(());
    }
    let mut paths = Vec::with_capacity(ignored.stdout.len());
    for name in ignored.stdout.split_inclusive(|&byte| byte == 0) {
        paths.extend_from_slice(
            name.strip_prefix(b"./")
                .ok_or_else(|| invalid("Git returned an unprefixed ignored path"))?,
        );
    }
    let mut add = git_command(path);
    // update-index consumes literal, NUL-framed names, not wildcard pathspecs.
    add.args(["update-index", "--add", "-z", "--stdin"]);
    let updated = git_input(add, &paths)?;
    if !updated.status.success() {
        return Err(invalid(String::from_utf8_lossy(&updated.stderr)));
    }
    Ok(())
}

fn change_scan_command(path: &Path) -> Command {
    // Isolated workspaces belong to the job account, but their Git metadata
    // remains runner-owned and read-only to jobs. Trust only this checkout,
    // and never run a configured filesystem monitor while scanning it.
    let mut command = git_command(path);
    command.args([
        "-c",
        &format!("safe.directory={}", path.display()),
        "-c",
        "core.fsmonitor=false",
    ]);
    command
}

fn change_scan_git(path: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = output(change_scan_command(path).args(args))?;
    if !output.status.success() {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(output.stdout)
}

struct ChangeScan<'a> {
    path: &'a Path,
    #[cfg(unix)]
    guest: Option<&'a guest_scan::Repository>,
}

impl<'a> ChangeScan<'a> {
    fn trusted(path: &'a Path) -> Self {
        Self {
            path,
            #[cfg(unix)]
            guest: None,
        }
    }
    fn command(&self) -> Command {
        #[cfg(unix)]
        if let Some(repository) = self.guest {
            return repository.command(self.path);
        }
        change_scan_command(self.path)
    }
    fn git(&self, args: &[&str]) -> io::Result<Vec<u8>> {
        let output = output(self.command().args(args))?;
        if !output.status.success() {
            return Err(invalid(String::from_utf8_lossy(&output.stderr)));
        }
        Ok(output.stdout)
    }
    fn untrusted(&self) -> bool {
        #[cfg(unix)]
        {
            self.guest.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

struct SnapshotEntry {
    mode: String,
    blob: String,
}

/// Only paths changed by the caller need a content comparison at job end.
/// The snapshot a job was given, for telling the job's own edits apart from
/// the caller's uncommitted ones in [`Trees::changes`].
#[derive(Clone, Copy)]
pub struct ChangeBaseline<'a> {
    /// A repository holding both objects. Isolated workspaces are dissociated
    /// from the repository mirror before the job and may lack the snapshot
    /// tree, so production passes the mirror here.
    pub objects: &'a Path,
    pub caller_commit: &'a str,
    pub tree_hash: &'a str,
}

fn snapshot_entries(
    path: &Path,
    caller_commit: &str,
    tree_hash: &str,
) -> io::Result<BTreeMap<Vec<u8>, SnapshotEntry>> {
    let diff = change_scan_git(
        path,
        &[
            "diff",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "-z",
            caller_commit,
            tree_hash,
            "--",
        ],
    )?;
    let mut records = diff.split(|b| *b == 0).filter(|s| !s.is_empty());
    let mut entries = BTreeMap::new();
    while let Some(header) = records.next() {
        let header = String::from_utf8_lossy(header);
        let fields: Vec<_> = header.split_whitespace().collect();
        let name = records
            .next()
            .ok_or_else(|| invalid("missing snapshot diff path"))?;
        if fields.len() != 5 || !fields[0].starts_with(':') {
            return Err(invalid("invalid snapshot diff entry"));
        }
        entries.insert(
            name.to_vec(),
            SnapshotEntry {
                mode: fields[1].to_string(),
                blob: fields[3].to_string(),
            },
        );
    }
    Ok(entries)
}

thread_local! {
    static TREE_LISTINGS: std::cell::RefCell<Option<BTreeMap<String, Arc<Vec<u8>>>>> =
        const { std::cell::RefCell::new(None) };
    #[cfg(test)]
    pub(crate) static TREES_LISTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Keeps every tree that `work` lists until it ends. The steps of a job's
/// preparation run on one thread, and most of them need the names in the same
/// snapshot.
pub(crate) fn sharing_tree_listings<T>(work: impl FnOnce() -> T) -> T {
    struct Reset(Option<BTreeMap<String, Arc<Vec<u8>>>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TREE_LISTINGS.replace(self.0.take());
        }
    }
    let _reset = Reset(TREE_LISTINGS.replace(Some(BTreeMap::new())));
    work()
}

/// Every file and directory in `tree` as `git ls-tree -r -t -z` prints them. A
/// tree's ID determines what it contains, so it doesn't matter which repository
/// a kept listing came from. A name such as `HEAD` is always looked up.
pub(crate) fn tree_entries(objects: &Path, tree: &str) -> io::Result<Arc<Vec<u8>>> {
    if let Some(entries) = kept_tree_entries(tree) {
        return Ok(entries);
    }
    #[cfg(test)]
    TREES_LISTED.set(TREES_LISTED.get() + 1);
    let entries = Arc::new(change_scan_git(
        objects,
        &["ls-tree", "-r", "-t", "-z", "--full-tree", tree],
    )?);
    if matches!(tree.len(), 40 | 64) && tree.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        TREE_LISTINGS.with_borrow_mut(|kept| {
            if let Some(kept) = kept {
                kept.insert(tree.to_owned(), entries.clone());
            }
        });
    }
    Ok(entries)
}

/// A setup-thread listing already paid for by another step. A miss does no I/O.
pub(crate) fn kept_tree_entries(tree: &str) -> Option<Arc<Vec<u8>>> {
    TREE_LISTINGS.with_borrow(|kept| kept.as_ref()?.get(tree).cloned())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TreeEntry {
    pub(crate) mode: String,
    pub(crate) kind: String,
    pub(crate) oid: String,
}

impl TreeEntry {
    pub(crate) fn is_regular(&self) -> bool {
        matches!(self.mode.as_str(), "100644" | "100755") && self.kind == "blob"
    }
}

/// Query one exact Git path, without descending into a matched tree or using
/// pathspec magic. Git walks only the directories above the candidate.
pub(crate) fn snapshot_path_entry(
    objects: paths::HostPath<'_>,
    tree: &str,
    path: &str,
    deadline: Instant,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Option<TreeEntry>> {
    if !valid_snapshot_oid(tree) || path.is_empty() || path.starts_with('/') {
        return Err(invalid("invalid snapshot query"));
    }
    let listing = snapshot_output(
        objects,
        &["ls-tree", "-z", "--full-tree", tree, "--", path],
        deadline,
        // One exact name plus space for its mode, kind and full object ID.
        path.len().saturating_add(100),
        check,
    )?;
    snapshot_listing_entry(&listing, path, check)
}

/// Look for the exact path in either kind of listing. Do not select arbitrarily
/// if a malformed tree has more than one entry with the same name.
pub(crate) fn snapshot_listing_entry(
    listing: &[u8],
    path: &str,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Option<TreeEntry>> {
    let mut found = None;
    for (index, record) in listing.split(|&byte| byte == 0).enumerate() {
        if index % 256 == 0 {
            check()?;
        }
        let Some(tab) = record.iter().position(|&byte| byte == b'\t') else {
            continue;
        };
        if &record[tab + 1..] != path.as_bytes() {
            continue;
        }
        let header =
            std::str::from_utf8(&record[..tab]).map_err(|_| invalid("invalid snapshot entry"))?;
        let mut fields = header.split(' ');
        match (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            &found,
        ) {
            (Some(mode), Some(kind), Some(oid), None, None) if valid_snapshot_oid(oid) => {
                found = Some(TreeEntry {
                    mode: mode.into(),
                    kind: kind.into(),
                    oid: oid.into(),
                });
            }
            _ => return Err(invalid("invalid or duplicate snapshot entry")),
        }
    }
    Ok(found)
}

/// Read raw blob contents only after checking type and size. The subprocess
/// output reader independently enforces the checked size.
pub(crate) fn snapshot_blob_bounded(
    objects: paths::HostPath<'_>,
    oid: &str,
    max_bytes: usize,
    deadline: Instant,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    if !valid_snapshot_oid(oid) {
        return Err(invalid("invalid snapshot blob id"));
    }
    let read =
        |option, max| snapshot_output(objects, &["cat-file", option, oid], deadline, max, check);
    if read("-t", 8)? != b"blob\n" {
        return Err(invalid("snapshot entry is not a blob"));
    }
    let size = read("-s", 32)?;
    let size = std::str::from_utf8(&size)
        .ok()
        .and_then(|size| size.trim().parse::<u64>().ok())
        .ok_or_else(|| invalid("invalid snapshot blob size"))?;
    if size > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "snapshot blob exceeds its byte limit",
        ));
    }
    let bytes = read("blob", size as usize)?;
    if bytes.len() as u64 != size {
        return Err(invalid("snapshot blob has an unexpected size"));
    }
    Ok(bytes)
}

fn valid_snapshot_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn snapshot_output(
    objects: paths::HostPath<'_>,
    args: &[&str],
    deadline: Instant,
    max_bytes: usize,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    let mut command = change_scan_command(objects.as_path());
    command
        .env_clear()
        .envs(std::env::vars_os().filter(|(key, _)| {
            key.eq_ignore_ascii_case("PATH") || key.eq_ignore_ascii_case("SYSTEMROOT")
        }))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("--git-dir=.")
        .arg("--literal-pathspecs")
        .args(args);
    let output = crate::setup_control::output_bounded(&mut command, deadline, max_bytes, check)?;
    if !output.status.success() {
        return Err(invalid("snapshot object is unavailable"));
    }
    Ok(output.stdout)
}

/// Enumerate the files of the entire snapshot from the trusted object
/// repository, never from Git configuration or an index in a job-owned checkout.
#[cfg(unix)]
pub(crate) fn snapshot_tree(objects: &Path, tree: &str) -> io::Result<Vec<u8>> {
    Ok(tree_entries(objects, tree)?
        .split_inclusive(|byte| *byte == 0)
        .filter(|entry| !entry.starts_with(b"040000 tree "))
        .collect::<Vec<_>>()
        .concat())
}

#[cfg(target_os = "linux")]
pub(crate) fn snapshot_blob(objects: &Path, oid: &str) -> io::Result<Vec<u8>> {
    if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("invalid snapshot blob id"));
    }
    change_scan_git(objects, &["cat-file", "blob", oid])
}

/// The blob ID of each `Cargo.lock` in a snapshot, by its path. An entry that
/// isn't a regular file is an error.
#[cfg(target_os = "linux")]
pub(crate) fn snapshot_lockfiles(
    mirror: &Path,
    commit: &str,
) -> io::Result<BTreeMap<Vec<u8>, String>> {
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("invalid snapshot commit id"));
    }
    let mut found = BTreeMap::new();
    for entry in snapshot_tree(mirror, commit)?.split(|byte| *byte == 0) {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let (header, path) = (&entry[..tab], &entry[tab + 1..]);
        if path != b"Cargo.lock" && !path.ends_with(b"/Cargo.lock") {
            continue;
        }
        let mut fields = header.split(|byte| *byte == b' ');
        if !matches!(fields.next(), Some(b"100644" | b"100755")) || fields.next() != Some(b"blob") {
            return Err(invalid("a Cargo.lock of the snapshot is no regular file"));
        }
        let oid = fields
            .next()
            .and_then(|oid| std::str::from_utf8(oid).ok())
            .ok_or_else(|| invalid("invalid snapshot Cargo.lock blob id"))?;
        found.insert(path.to_vec(), oid.to_owned());
    }
    Ok(found)
}

#[cfg(target_os = "linux")]
pub(crate) fn snapshot_lockfile(mirror: &Path, oid: &str) -> io::Result<Vec<u8>> {
    if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("invalid snapshot Cargo.lock blob id"));
    }
    let read = |args: &[&str]| -> io::Result<Vec<u8>> {
        let output = output(
            change_scan_command(mirror)
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_NO_REPLACE_OBJECTS", "1")
                .env("GIT_NO_LAZY_FETCH", "1")
                .arg("--git-dir=.")
                .args(args),
        )?;
        if !output.status.success() {
            return Err(invalid("snapshot Cargo.lock is not available"));
        }
        Ok(output.stdout)
    };
    // The uploaded snapshot is job-controlled. Bound the raw read before Git
    // allocates memory for a blob masquerading as a lockfile.
    let size = std::str::from_utf8(&read(&["cat-file", "-s", oid])?)
        .ok()
        .and_then(|size| size.trim().parse::<u64>().ok());
    if size.is_none_or(|size| size > 16 * 1024 * 1024) {
        return Err(invalid(
            "snapshot Cargo.lock size is unavailable or exceeds 16 MiB",
        ));
    }
    // Raw cat-file reads the blob without a checkout, attributes, or filters.
    read(&["cat-file", "blob", oid])
}

fn change_path(name: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(name))
    }
    #[cfg(not(unix))]
    PathBuf::from(String::from_utf8_lossy(name).into_owned())
}

#[cfg(not(unix))]
fn matches_snapshots(
    scan: &ChangeScan<'_>,
    _objects: &Path,
    entries: &[(PathBuf, SnapshotEntry)],
) -> io::Result<Vec<bool>> {
    entries
        .iter()
        .map(|(name, entry)| matches_snapshot(scan, name, entry))
        .collect()
}

#[cfg(not(unix))]
fn matches_snapshot(scan: &ChangeScan<'_>, name: &Path, entry: &SnapshotEntry) -> io::Result<bool> {
    let path = scan.path;
    let full = path.join(name);
    let metadata = match fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(entry.mode == "000000");
        }
        Err(error) => return Err(error),
    };
    let blob = match entry.mode.as_str() {
        "120000" if metadata.is_symlink() => {
            let target = fs::read_link(&full)?;
            let mut command = scan.command();
            command.args(["hash-object", "--stdin"]);
            let output = git_input(command, target.as_os_str().as_encoded_bytes())?;
            if !output.status.success() {
                return Err(invalid(String::from_utf8_lossy(&output.stderr)));
            }
            output.stdout
        }
        "100644" | "100755" if metadata.is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let executable = metadata.permissions().mode() & 0o100 != 0;
                if executable != (entry.mode == "100755") {
                    return Ok(false);
                }
            }
            // --path selects the same clean filters and attributes as Git status.
            let output = scan
                .command()
                .args(["hash-object", "--path"])
                .arg(name)
                .arg("--")
                .arg(name)
                .output()?;
            if !output.status.success() {
                return Err(invalid(String::from_utf8_lossy(&output.stderr)));
            }
            output.stdout
        }
        "160000" if metadata.is_dir() => {
            // Snapshots carry gitlinks, not submodule contents. An unpopulated
            // submodule has no checkout to compare; populated ones must be clean.
            if !full.join(".git").exists() {
                return Ok(true);
            }
            if scan.untrusted() {
                // Inspecting a populated guest submodule would load its Git
                // metadata. Report it changed rather than executing its config.
                return Ok(false);
            }
            if !change_scan_git(&full, &["status", "--porcelain", "--untracked-files=all"])?
                .is_empty()
            {
                return Ok(false);
            }
            change_scan_git(&full, &["rev-parse", "HEAD"])?
        }
        _ => return Ok(false),
    };
    Ok(String::from_utf8_lossy(&blob).trim_end() == entry.blob)
}

pub(crate) fn absolute(path: &str) -> bool {
    #[cfg(windows)]
    {
        // These are caller checkout identifiers, not paths on the Windows host.
        // A POSIX root is intentionally not Path::is_absolute on Windows.
        path.starts_with('/')
            && !path.contains(['\\', '\0'])
            && !path.split('/').any(|part| matches!(part, "." | ".."))
    }
    #[cfg(unix)]
    {
        Path::new(path).is_absolute()
            && !Path::new(path)
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    }
}

#[cfg(test)]
pub(crate) fn validate(
    workspace: &str,
    repository: &str,
    siblings: &[SiblingSnapshot],
    snapshot_paths: bool,
) -> io::Result<()> {
    validate_names(workspace, repository, siblings, snapshot_paths)?;
    validate_host_overlap(
        paths::host_str(workspace),
        paths::host_str(repository),
        siblings,
        snapshot_paths,
    )
}

pub(crate) fn validate_request(
    plan: paths::RequestPlan<'_>,
    siblings: &[SiblingSnapshot],
    snapshot_paths: bool,
) -> io::Result<()> {
    validate_names(
        plan.caller_workspace_key.text(),
        plan.caller_repository_root.text(),
        siblings,
        snapshot_paths,
    )
    .and_then(|()| {
        validate_host_overlap(
            plan.host_workspace,
            plan.host_repository_root,
            siblings,
            snapshot_paths,
        )
    })
    .map_err(|error| {
        crate::workspace_access::Unreadable::wrap(
            plan.host_workspace.as_path(),
            "validate workspace paths",
            error,
        )
    })
}

pub(crate) fn validate_names(
    workspace: &str,
    repository: &str,
    siblings: &[SiblingSnapshot],
    snapshot_paths: bool,
) -> io::Result<()> {
    if !absolute(workspace)
        || !absolute(repository)
        || (workspace != repository && Path::new(repository).starts_with(workspace))
    {
        return Err(invalid("invalid workspace path"));
    }
    for s in siblings {
        if !absolute(paths::sibling(s).caller.text())
            || (!snapshot_paths
                && Path::new(paths::sibling(s).caller.text()).parent()
                    != Path::new(repository).parent())
            || paths::sibling(s).caller.text() == repository
            || Path::new(workspace).starts_with(paths::sibling(s).caller.text())
        {
            return Err(invalid("invalid sibling path"));
        }
    }
    Ok(())
}

fn validate_host_overlap(
    workspace: paths::HostPath<'_>,
    repository: paths::HostPath<'_>,
    siblings: &[SiblingSnapshot],
    snapshot_paths: bool,
) -> io::Result<()> {
    if snapshot_paths {
        let mut paths = vec![
            destination(workspace.as_path())?,
            destination(repository.as_path())?,
        ];
        for (sibling, alias) in siblings.iter().zip(sibling_aliases(workspace, siblings)?) {
            let path = destination(paths::sibling(sibling).host.as_path())?;
            let alias = alias.canonical;
            for mount in [&path, &alias] {
                if paths
                    .iter()
                    .any(|other| mount.starts_with(other) || other.starts_with(mount))
                {
                    return Err(invalid(
                        "sibling or its worktree alias overlaps workspace, repository or another sibling",
                    ));
                }
            }
            paths.push(path);
            paths.push(alias);
        }
    }
    Ok(())
}

/// Resolve existing ancestors as well as future destinations. A missing suffix
/// must not hide an existing symlink pointing outside an authorized root.
pub(crate) fn destination(path: &Path) -> io::Result<PathBuf> {
    resolve_destination(path).map_err(|error| {
        crate::workspace_access::Unreadable::wrap(path, "resolve destination", error)
    })
}

fn resolve_destination(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                // Created after canonicalize looked, by a setup running
                // alongside (two first workspaces both create
                // the shared parent folder): look once more.
                Ok(metadata) if !metadata.file_type().is_symlink() => {
                    return fs::canonicalize(path);
                }
                Ok(_) => return Err(error),
                Err(_) => {}
            }
            let parent = path
                .parent()
                .ok_or_else(|| invalid("destination has no parent"))?;
            Ok(resolve_destination(parent)?.join(
                path.file_name()
                    .ok_or_else(|| invalid("destination has no name"))?,
            ))
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn validate_destinations(
    roots: &[PathBuf],
    key: paths::HostPath<'_>,
    cwd: Option<paths::HostPath<'_>>,
    siblings: &[SiblingSnapshot],
) -> io::Result<()> {
    let allowed = allowed_roots(roots)?;
    let resolve = |path: paths::HostPath<'_>| {
        authorize_destination(
            roots,
            &allowed,
            &path.as_path().to_string_lossy(),
            destination(path.as_path()),
        )
    };
    let workspace = resolve(key)?;
    if let Some(cwd) = cwd {
        if !resolve(cwd)?.starts_with(&workspace) {
            return Err(invalid(format!(
                "cwd outside workspace: {}",
                cwd.as_path().display()
            )));
        }
    }
    for sibling in siblings {
        resolve(paths::sibling(sibling).host)?;
    }
    Ok(())
}

fn allowed_roots(roots: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    roots
        .iter()
        .map(|root| {
            destination(root).map_err(|error| {
                invalid(format!(
                    "cannot resolve owned root: path={} allowed_roots={roots:?}: {error}",
                    root.display()
                ))
            })
        })
        .collect()
}

fn authorize_destination(
    roots: &[PathBuf],
    allowed: &[PathBuf],
    path: &str,
    canonical: io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    if absolute(path) {
        let canonical = canonical.map_err(|error| {
            if error.kind() == io::ErrorKind::PermissionDenied {
                return crate::workspace_access::Unreadable::wrap(
                    Path::new(path),
                    "resolving the path inside the runner-owned roots",
                    error,
                );
            }
            invalid(format!(
                "cannot resolve destination: path={path} allowed_roots={roots:?}: {error}"
            ))
        })?;
        // Compare resolved paths only: a root or a request path may reach the
        // same directory through a symlinked prefix (macOS /var is
        // /private/var), and what matters is where the files actually land.
        if allowed
            .iter()
            .any(|resolved| canonical.starts_with(resolved) && canonical != *resolved)
        {
            return Ok(canonical);
        }
    }
    Err(invalid(format!(
        "destination outside runner-owned roots: path={path} allowed_roots={roots:?}; \
             move the checkout under one of the allowed roots"
    )))
}

/// A snapshot sibling's worktree alias and its resolved mount destination.
/// A dangling host alias is accepted only if its target resolves to the sibling's
/// authorized path. The sandbox hides that link with a snapshot mount.
pub(crate) struct SiblingAlias {
    pub path: PathBuf,
    pub canonical: PathBuf,
}

pub(crate) fn validate_alias_destinations(
    roots: &[PathBuf],
    aliases: &[SiblingAlias],
) -> io::Result<()> {
    let allowed = allowed_roots(roots)?;
    for alias in aliases {
        authorize_destination(
            roots,
            &allowed,
            alias
                .path
                .to_str()
                .ok_or_else(|| invalid("non-UTF8 sibling alias"))?,
            Ok(alias.canonical.clone()),
        )?;
    }
    Ok(())
}

pub(crate) fn sibling_aliases(
    key: paths::HostPath<'_>,
    siblings: &[SiblingSnapshot],
) -> io::Result<Vec<SiblingAlias>> {
    siblings
        .iter()
        .map(|sibling| {
            let path = key
                .as_path()
                .parent()
                .ok_or_else(|| invalid("workspace has no parent"))?
                .join(
                    paths::sibling(sibling)
                        .host
                        .as_path()
                        .file_name()
                        .ok_or_else(|| invalid("sibling path has no name"))?,
                );
            let sibling_path = paths::sibling(sibling).host.as_path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => Some(metadata),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(crate::workspace_access::Unreadable::wrap(
                        &path,
                        "inspect sibling alias",
                        error,
                    ));
                }
            };
            let link = metadata
                .as_ref()
                .filter(|metadata| metadata.is_symlink())
                .map(|_| {
                    fs::read_link(&path).map_err(|error| {
                        crate::workspace_access::Unreadable::wrap(
                            &path,
                            "read sibling alias",
                            error,
                        )
                    })
                })
                .transpose()?;
            let conflict = || {
                let target = match &link {
                    Some(target) => format!("symlink {}", target.display()),
                    None if metadata.as_ref().is_some_and(|metadata| metadata.is_dir()) => {
                        "a real directory".into()
                    }
                    None => "a real non-directory node".into(),
                };
                invalid(format!(
                    "validate sibling alias {}: points to {target}; requested sibling={}; \
                     the alias must name the requested sibling",
                    path.display(),
                    sibling_path.display(),
                ))
            };
            let canonical = match destination(&path) {
                Ok(canonical) => {
                    if metadata.is_some() && canonical != destination(sibling_path)? {
                        return Err(conflict());
                    }
                    canonical
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound && link.is_some() => {
                    let parent = path
                        .parent()
                        .ok_or_else(|| invalid("alias has no parent"))?;
                    let target = parent.join(link.as_ref().unwrap());
                    if destination(&target)? != destination(sibling_path)? {
                        return Err(conflict());
                    }
                    // Retiring an in-place sibling leaves its worktree alias dangling.
                    // Snapshot mounts hide that host link: validate the virtual mount
                    // node, but only for a link to this sibling's authorized path.
                    destination(parent)?.join(
                        path.file_name()
                            .ok_or_else(|| invalid("alias has no name"))?,
                    )
                }
                Err(error) => return Err(error),
            };
            Ok(SiblingAlias { path, canonical })
        })
        .collect::<io::Result<Vec<_>>>()
        .map_err(|error| {
            crate::workspace_access::Unreadable::wrap(
                key.as_path(),
                "resolve sibling aliases",
                error,
            )
        })
}

pub(crate) struct Trees {
    pub mirrors: PathBuf,
    pub state: PathBuf,
    /// Mirrors with a compaction in flight.
    pub compacting: Arc<Mutex<BTreeSet<PathBuf>>>,
    pub mirror_locks: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>,
}

/// At most this many of a mirror's pinned commits are reported back in a
/// have reply, newest integration tips first. The sender checks each one
/// locally, so the bound keeps a long-lived runner's reply cheap to use.
const HELD_REPORT_LIMIT: usize = 32;

/// Namespace of the refs a have reply leaves behind: one per reported commit,
/// named `refs/held/<commit>`. The sender builds its bundle with the
/// reported commits as prerequisites, and git accepts a prerequisite only when
/// it is reachable from a ref or its whole unreferenced history is still
/// intact. The records that keep snapshot and tip refs alive can expire
/// between the reply and the bundle's arrival, so the reply pins its own refs.
/// The runner prunes them once the offer's lifetime has passed.
pub(crate) const HELD_REFS: &str = "refs/held/";

/// Namespace of the ref an image build's Git seed leaves in a mirror, named
/// `refs/seeds/<commit>`. No job, workspace or catalog record mentions a seeded
/// repository, so a snapshot or tip ref would be pruned at the first startup;
/// ref pruning does not look at this namespace. Only `Trees::have` reads it. It
/// is not a default-branch tip, and it goes away
/// when the unused mirror itself is retired.
#[cfg(unix)]
pub(crate) const SEED_REFS: &str = "refs/seeds/";

/// Prerequisite commits a bundle file declares: the `-<oid>` lines of its
/// header, which ends at the first empty line, before the pack data.
pub(crate) fn bundle_prerequisites(path: &Path) -> io::Result<Vec<String>> {
    use std::io::{BufRead, Read};
    // A header lists every ref and prerequisite; a megabyte is far more than
    // any real bundle needs, and the bound keeps a corrupt file from being
    // read whole.
    // Name the file: this runs before git sees the bundle, so a missing or
    // unreadable upload would otherwise be refused with a bare OS error.
    let file = fs::File::open(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("could not open bundle {}: {e}", path.display()),
        )
    })?;
    let mut reader = io::BufReader::new(file).take(1 << 20);
    let mut prerequisites = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 || line == b"\n" {
            return Ok(prerequisites);
        }
        if let Some(rest) = line.strip_prefix(b"-") {
            let oid: String = String::from_utf8_lossy(rest)
                .chars()
                .take_while(char::is_ascii_hexdigit)
                .collect();
            if !oid.is_empty() {
                prerequisites.push(oid);
            }
        }
    }
}

/// A loose ref file holds an object id or a `ref: ` symbolic target. After an
/// unclean stop a ref file can be empty or partly written; git then fails
/// every fetch's connectivity check while `for-each-ref` only warns about it.
fn valid_loose_ref(content: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(content) else {
        return false;
    };
    let text = text.trim_end_matches('\n');
    text.starts_with("ref: ")
        || (matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The directories directly under `path`. Links are not followed.
fn directories(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

/// The lock files in a bare mirror: `config.lock`, `HEAD.lock`, `shallow.lock`
/// and `packed-refs.lock` beside the files they protect, and one beside each
/// ref being written. Git lets no ref name end in `.lock`. `packed-refs.new`
/// holds the new content while `packed-refs` is replaced, and Git refuses to
/// overwrite it too.
fn interrupted_writes(mirror: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut refs = vec![mirror.join("refs")];
    let mut next = Some(mirror.to_path_buf());
    while let Some(directory) = next {
        for entry in fs::read_dir(&directory).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_file())
                && (path
                    .extension()
                    .is_some_and(|extension| extension == "lock")
                    || path == mirror.join("packed-refs.new"))
            {
                found.push(path);
            }
        }
        next = refs.pop();
        if let Some(directory) = &next {
            refs.extend(directories(directory));
        }
    }
    found
}

/// Remove the refs of a mirror that git cannot use, and return each removed
/// ref with the reason. A ref is unusable when its file is unreadable, its
/// commit or that commit's root tree is missing, or it points at one of
/// `commits` (a failed bundle's prerequisites) whose root tree is missing.
/// One such ref makes every later bundle fetch into the mirror fail, and a
/// have reply would keep reporting what it points at. Objects are never
/// deleted: checkouts borrow them through alternates. The check reads only
/// the ref files, one `for-each-ref` and one `cat-file --batch-check`, so it
/// does not walk history. Callers hold the runner's ref mutation lock.
/// A bare repository always has its HEAD file; a folder without one is a
/// mirror whose creation, or the disk writes behind it, never finished.
pub(crate) fn mirror_has_repository(mirror: &Path) -> bool {
    mirror.join("HEAD").is_file()
}

pub(crate) fn repair_mirror(mirror: &Path, commits: &[String]) -> io::Result<Vec<String>> {
    let mut removed = Vec::new();
    let mut pending = vec![mirror.join("refs")];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else if path.extension().is_none_or(|e| e != "lock")
                && !valid_loose_ref(&fs::read(&path).unwrap_or_default())
            {
                fs::remove_file(&path)?;
                let name = path.strip_prefix(mirror).unwrap_or(&path);
                removed.push(format!("{} (unreadable ref file)", name.display()));
            }
        }
    }
    let listed = git(
        mirror,
        &["for-each-ref", "--format=%(objectname) %(refname)"],
    )?;
    let refs: Vec<(&str, &str)> = listed.lines().filter_map(|l| l.split_once(' ')).collect();
    let mut input = String::new();
    for (oid, _) in &refs {
        input.push_str(&format!("{oid}\n{oid}^{{tree}}\n"));
    }
    for commit in commits {
        input.push_str(&format!("{commit}^{{tree}}\n"));
    }
    let mut command = git_command(mirror);
    command.args(["cat-file", "--batch-check=%(objecttype)"]);
    let output = git_input(command, input.as_bytes())?;
    if !output.status.success() {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    let types = String::from_utf8_lossy(&output.stdout);
    let types: Vec<&str> = types.lines().collect();
    if types.len() != refs.len() * 2 + commits.len() {
        return Err(invalid("cat-file --batch-check answered a different count"));
    }
    let broken_commits: BTreeSet<&str> = commits
        .iter()
        .zip(&types[refs.len() * 2..])
        .filter(|(_, kind)| **kind != "tree")
        .map(|(commit, _)| commit.as_str())
        .collect();
    let mut stale = Vec::new();
    for (i, (oid, name)) in refs.iter().enumerate() {
        let reason = if types[2 * i] != "commit" {
            "commit missing"
        } else if types[2 * i + 1] != "tree" {
            "tree missing"
        } else if broken_commits.contains(oid) {
            "prerequisite tree missing"
        } else {
            continue;
        };
        stale.push((name.to_string(), reason));
    }
    let names: Vec<String> = stale.iter().map(|(name, _)| name.clone()).collect();
    if delete_refs(mirror, &names).is_err() {
        // One ref the transaction cannot lock must not keep the others.
        stale.retain(|(name, _)| git(mirror, &["update-ref", "-d", name]).is_ok());
    }
    removed.extend(
        stale
            .into_iter()
            .map(|(name, reason)| format!("{name} ({reason})")),
    );
    Ok(removed)
}

/// A mirror is compacted once it holds more than this many ordinary packs.
const MAX_MIRROR_PACKS: usize = 3;

/// Ordinary (non-cruft) packs in a bare mirror.
pub(crate) fn packs(mirror: &Path) -> usize {
    let Ok(entries) = fs::read_dir(mirror.join("objects/pack")) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|e| e == "pack") && !p.with_extension("mtimes").exists()
        })
        .count()
}

/// Record a populated workspace, and the sibling commits it checked out.
pub(crate) fn record_workspace(
    catalog: &mut Catalog,
    key: &str,
    root: &str,
    commit: &str,
    siblings: &[SiblingSnapshot],
    now: u64,
) {
    record_siblings(catalog, siblings);
    record_workspace_entry(catalog, key, root, commit, siblings, now);
}

/// Record a populated workspace without recording sibling checkouts, for a
/// setup that mounted its siblings from snapshots and so checked none out at
/// its host path. The entry's sibling freshness record is kept: it describes
/// the workspace's `target/`, which a new setup keeps.
pub(crate) fn record_workspace_entry(
    catalog: &mut Catalog,
    key: &str,
    root: &str,
    commit: &str,
    siblings: &[SiblingSnapshot],
    now: u64,
) {
    let previous = catalog.workspaces.remove(key).unwrap_or_default();
    catalog.workspaces.insert(
        key.to_string(),
        Workspace {
            kind: WorkspaceKind::Task,
            repository: root.to_string(),
            snapshot: commit.to_string(),
            siblings: siblings.to_vec(),
            used_ms: now,
            last_job_id: None,
            sibling_freshness: previous.sibling_freshness,
            // A stopped or failed preparation runs no job, so the build
            // results still belong to the path recorded before it.
            fixed_path: previous.fixed_path,
            build_swept_ms: previous.build_swept_ms,
        },
    );
}

pub(crate) fn record_siblings(catalog: &mut Catalog, siblings: &[SiblingSnapshot]) {
    for s in siblings {
        catalog
            .sibling_commits
            .insert(paths::sibling(s).caller.text().clone(), s.commit.clone());
    }
}

fn caller_commit_in_mirror(mirror: &Path, commit: &str) -> io::Result<String> {
    let info = git(mirror, &["log", "-1", "--format=%an%x00%s", commit])?;
    if info.split_once('\0') == Some(("ck-motor", "ck-motor snapshot")) {
        git(mirror, &["rev-parse", "--verify", &format!("{commit}^")])
    } else {
        Ok(commit.to_string())
    }
}

pub(crate) fn resolve_caller_commit(mirror: &Path, commit: &str) -> String {
    caller_commit_in_mirror(mirror, commit).unwrap_or_else(|_| commit.to_string())
}

pub(crate) const SOURCE_CLEAN_ENV: &str = "CK_REMOTE_SOURCE_CLEAN";

pub(crate) fn caller_job_env_allowed(key: &str) -> bool {
    !key.eq_ignore_ascii_case(SOURCE_CLEAN_ENV) && crate::allowed_env(key)
}

/// Ask a guest agent to report the exit code of each part of `command`'s
/// pipeline. See [`motor_winagent::pipestatus::REQUEST_ENV`]; callers cannot send
/// this name, because `allowed_env` drops it.
pub(crate) fn request_pipestatus(command: &str, env: &mut BTreeMap<String, String>) {
    use motor_winagent::pipestatus::{wanted, REQUEST_ENV, REQUEST_VALUE};
    if wanted(command) {
        env.insert(REQUEST_ENV.into(), REQUEST_VALUE.into());
    }
}

pub(crate) struct JobSource {
    pub caller_commit: String,
    pub clean: Option<&'static str>,
}

impl Trees {
    pub(crate) fn job_source(&self, request: &Run) -> JobSource {
        let mirror = self.mirror(paths::request(request).caller_repository_root.text());
        let caller_commit = request
            .base_commit
            .clone()
            .or_else(|| caller_commit_in_mirror(&mirror, &request.snapshot_commit).ok());
        let clean = caller_commit.as_ref().and_then(|commit| {
            let revision = format!("{commit}^{{commit}}^{{tree}}");
            let tree = git(
                &mirror,
                &["rev-parse", "--verify", "--end-of-options", &revision],
            )
            .ok()?;
            Some(if tree == request.tree_hash { "1" } else { "0" })
        });
        JobSource {
            // Preserve the legacy commit value when the caller cannot be resolved,
            // but never use that fallback to assert that the snapshot is clean.
            caller_commit: caller_commit.unwrap_or_else(|| request.snapshot_commit.clone()),
            clean,
        }
    }

    pub fn mirror_lock(&self, mirror: &Path) -> Arc<Mutex<()>> {
        self.mirror_locks
            .lock()
            .unwrap()
            .entry(mirror.to_path_buf())
            .or_default()
            .clone()
    }

    /// Remove the files that keep others from writing, which a Git killed in the
    /// middle of a write leaves in a mirror. Git never removes them itself, and
    /// every later write of the same file fails on them: a leftover
    /// `config.lock` refuses each upload into that mirror for good.
    ///
    /// Call this only at startup, with the instance lock held and before this
    /// runner starts any Git in a mirror. The mirrors belong to the runner
    /// alone, and the service manager ends an earlier run with everything it
    /// started, so no writer can be left. Checkouts are never looked at.
    pub(crate) fn clear_interrupted_writes(&self) {
        for store in [self.mirrors.clone(), self.state.join("git-deps")] {
            for mirror in directories(&store) {
                for file in interrupted_writes(&mirror) {
                    match fs::remove_file(&file) {
                        Ok(()) => {
                            tracing::warn!(file = %file.display(), "removed the lock file of an interrupted Git write")
                        }
                        Err(error) => {
                            tracing::error!(file = %file.display(), %error, "cannot remove the lock file of an interrupted Git write")
                        }
                    }
                }
            }
        }
    }

    pub fn mirror(&self, repository: &str) -> PathBuf {
        self.mirrors.join(name(repository))
    }
    pub fn ensure_mirror(&self, repository: &str) -> io::Result<PathBuf> {
        let path = self.mirror(repository);
        if !mirror_has_repository(&path) {
            // A crash between creating the folder and `git init` finishing,
            // or a VM stopped before its writes reached the disk, can leave
            // the folder without a repository; `git init` adds what is
            // missing and keeps whatever objects survived.
            fs::create_dir_all(&path)?;
            git(&path, &["init", "--bare"])?;
            write_mirror_identity(&path, "motor.repository", repository)?;
        } else if mirror_identity(&path).0.is_none() {
            // Startup re-initialises such a folder without knowing its
            // repository; the first job for it records the identity.
            write_mirror_identity(&path, "motor.repository", repository)?;
        }
        Ok(path)
    }
    pub fn fetch(
        &self,
        directory: &Path,
        bundles: &[BundleManifest],
        root: &str,
        commit: &str,
        tip: &str,
        siblings: &[SiblingSnapshot],
    ) -> io::Result<()> {
        self.fetch_with(
            directory,
            bundles,
            (root, commit, tip, siblings),
            |_| Ok(()),
        )
    }

    fn fetch_with(
        &self,
        directory: &Path,
        bundles: &[BundleManifest],
        snapshot: (&str, &str, &str, &[SiblingSnapshot]),
        before_fetch: impl Fn(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let (root, commit, tip, siblings) = snapshot;
        for b in bundles {
            if b.repository != root
                && !siblings
                    .iter()
                    .any(|s| paths::sibling(s).caller.text() == &b.repository)
            {
                return Err(invalid("undeclared bundle repository"));
            }
        }
        for b in bundles {
            // Initialization and import share one per-mirror guard. Holding it
            // outside the runner's state lock leaves other repositories free.
            let mirror = self.mirror(&b.repository);
            let lock = self.mirror_lock(&mirror);
            let _fetch_guard = lock.lock().unwrap();
            let mirror = self.ensure_mirror(&b.repository)?;
            // No destination ref: a later failed fetch leaves only unreachable
            // objects, not a held snapshot that have_reply would advertise.
            let spool = directory.join(b.index.to_string());
            let prerequisites = bundle_prerequisites(&spool)?;
            for prerequisite in prerequisites {
                git(
                    &mirror,
                    &["cat-file", "-e", &format!("{prerequisite}^{{commit}}")],
                )
                .map_err(|_| {
                    crate::engine::missing_history(format!(
                        "{} prerequisite {prerequisite}",
                        b.repository
                    ))
                })?;
            }
            let spool = spool.to_str().ok_or_else(|| invalid("spool path"))?;
            let heads = git(&mirror, &["bundle", "list-heads", spool])?;
            let refs: Vec<_> = heads
                .lines()
                .filter_map(|line| line.split_once(' ').map(|(_, r)| r))
                .collect();
            if refs.is_empty()
                || refs.iter().any(|r| {
                    !r.starts_with("refs/ck-motor/")
                        || r.contains([':', '*'])
                        || git(&mirror, &["check-ref-format", r]).is_err()
                })
            {
                return Err(invalid("invalid bundle refs"));
            }
            // Fetch's own automatic maintenance would start a detached gc
            // racing the compaction below; the runner compacts explicitly.
            let mut args = vec![
                "-c",
                "maintenance.auto=false",
                "fetch",
                "--progress",
                "--no-tags",
                "--no-write-fetch-head",
                spool,
            ];
            args.extend(refs);
            before_fetch(&mirror)?;
            transfer::fetch(&mirror, &args)?;
        }
        for b in bundles {
            self.compact(&self.mirror(&b.repository));
        }
        for (repository, snapshot) in std::iter::once((root, commit)).chain(
            siblings
                .iter()
                .map(|s| (paths::sibling(s).caller.text().as_str(), s.commit.as_str())),
        ) {
            git(
                &self.ensure_mirror(repository)?,
                &["cat-file", "-e", &format!("{snapshot}^{{commit}}")],
            )
            .map_err(|_| {
                crate::engine::missing_history(format!("{repository} snapshot {snapshot}"))
            })?;
        }
        if !tip.is_empty() {
            git(
                &self.ensure_mirror(root)?,
                &["cat-file", "-e", &format!("{tip}^{{commit}}")],
            )
            .map_err(|_| crate::engine::missing_history(format!("{root} tip {tip}")))?;
        }
        Ok(())
    }
    pub fn pin(
        &self,
        root: &str,
        commit: &str,
        tip: &str,
        siblings: &[SiblingSnapshot],
    ) -> io::Result<()> {
        for (repository, snapshot) in std::iter::once((root, commit)).chain(
            siblings
                .iter()
                .map(|s| (paths::sibling(s).caller.text().as_str(), s.commit.as_str())),
        ) {
            git(
                &self.mirror(repository),
                &[
                    "update-ref",
                    &format!("refs/snapshots/{snapshot}"),
                    snapshot,
                ],
            )?;
            write_mirror_identity(&self.mirror(repository), "motor.repository", repository)?;
        }
        if !tip.is_empty() {
            git(
                &self.mirror(root),
                &["update-ref", &format!("refs/tips/{tip}"), tip],
            )?;
        }
        Ok(())
    }
    /// Point the mirror's one seed ref at `commit`, replacing the ref an
    /// earlier seed left there.
    #[cfg(unix)]
    pub(crate) fn pin_seed(&self, repository: &str, commit: &str) -> io::Result<()> {
        let mirror = self.mirror(repository);
        let reference = format!("{SEED_REFS}{commit}");
        update_refs(&mirror, &[(reference.clone(), commit.to_owned())])?;
        let listed = git(&mirror, &["for-each-ref", "--format=%(refname)", SEED_REFS])?;
        let older: Vec<_> = listed
            .lines()
            .filter(|name| *name != reference)
            .map(str::to_owned)
            .collect();
        delete_refs(&mirror, &older)
    }
    /// Report the newest offered commits reachable from pinned history, then
    /// up to 32 pinned ref targets as hints for older clients. Offered ancestry
    /// is not capped: a common older branch must remain a bundle prerequisite
    /// even when newer refs belong to snapshots the sender does not possess.
    /// The answer is only valid while those refs exist; `Runner::have` pins
    /// it with `HELD_REFS` before replying.
    pub fn have(&self, repositories: Vec<RepositoryCandidates>) -> Vec<RepositoryCandidates> {
        repositories
            .into_iter()
            .map(|mut r| {
                let path = self.mirror(&r.repository);
                // Integration tips carry real dates and sort first; snapshot
                // commits all share one fixed date and follow them.
                let listed = git(
                    &path,
                    &[
                        "for-each-ref",
                        "--sort=-committerdate",
                        "--format=%(objectname)",
                        "refs/tips",
                        "refs/snapshots",
                        "refs/seeds",
                    ],
                )
                .unwrap_or_default();
                let mut refs: Vec<String> = Vec::new();
                for commit in listed.lines() {
                    if !refs.iter().any(|r| r == commit) {
                        refs.push(commit.to_string());
                    }
                }
                // Walk pinned history once, rather than spawning merge-base for
                // every candidate/ref pair. Report the newest common frontier
                // independently of the fallback ref cap: recent dirty snapshots
                // can crowd out the old branch tip the sender actually knows.
                // Held refs (see HELD_REFS) are deliberately not walked:
                // they exist only to keep an earlier reply valid, and counting
                // them would let every reply renew the previous one forever.
                let history = git(
                    &path,
                    &[
                        "rev-list",
                        "--parents",
                        "--glob=refs/tips/*",
                        "--glob=refs/snapshots/*",
                        "--glob=refs/seeds/*",
                    ],
                )
                .unwrap_or_default();
                let edges: Vec<Vec<&str>> = history
                    .lines()
                    .map(|l| l.split_whitespace().collect())
                    .collect();
                let reachable: BTreeSet<&str> =
                    edges.iter().filter_map(|e| e.first().copied()).collect();
                let common: BTreeSet<&str> = r
                    .commits
                    .iter()
                    .map(String::as_str)
                    .filter(|c| reachable.contains(c))
                    .collect();
                let mut frontier = common.clone();
                for edge in &edges {
                    if common.contains(edge[0]) {
                        for parent in &edge[1..] {
                            frontier.remove(parent);
                        }
                    }
                }
                let frontier: BTreeSet<String> = frontier.into_iter().map(str::to_owned).collect();
                r.commits.retain(|c| frontier.contains(c));
                for held in refs.into_iter().take(HELD_REPORT_LIMIT) {
                    if !r.commits.contains(&held) {
                        r.commits.push(held);
                    }
                }
                r
            })
            .collect()
    }
    /// Fold a mirror's packs into one once transfers have added several. Each
    /// bundle fetch writes its own pack even when the mirror already has every
    /// object in it, so without this a mirror grows by one copy of whatever
    /// each transfer carried. Unreachable objects (failed or not yet pinned
    /// transfers, retired snapshots) go to a cruft pack and are only dropped
    /// after the same two-week grace git gc uses, so a transfer fetched but not
    /// yet pinned keeps its objects. The repack runs on its own thread so it
    /// never delays the job whose transfer triggered it, and at most one runs
    /// per mirror at a time.
    pub fn compact(&self, mirror: &Path) {
        if packs(mirror) <= MAX_MIRROR_PACKS
            || !self.compacting.lock().unwrap().insert(mirror.to_path_buf())
        {
            return;
        }
        let mirror = mirror.to_path_buf();
        let fetch_lock = self.mirror_lock(&mirror);
        let compacting = self.compacting.clone();
        std::thread::spawn(move || {
            // Repacking must not rewrite the object store during an import.
            let _fetch_guard = fetch_lock.lock().unwrap();
            let started = std::time::Instant::now();
            let before = packs(&mirror);
            match git(
                &mirror,
                &[
                    "repack",
                    "-d",
                    "-q",
                    "--cruft",
                    "--cruft-expiration=2.weeks.ago",
                ],
            ) {
                Ok(_) => tracing::info!(
                    mirror = %mirror.display(),
                    packs_before = before,
                    packs_after = packs(&mirror),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "mirror compacted"
                ),
                Err(error) => {
                    tracing::error!(mirror = %mirror.display(), %error, "mirror compaction failed")
                }
            }
            compacting.lock().unwrap().remove(&mirror);
        });
    }
    pub(crate) fn sync_workspace(
        &self,
        repository: &str,
        path: paths::HostPath<'_>,
        snapshot_commit: &str,
        tree_hash: &str,
        caller_commit: &str,
    ) -> io::Result<()> {
        let path = path.as_path();
        #[cfg(test)]
        crate::test_cleanup::record_checkout_work("sync_workspace", path);
        let mirror = self.mirror(repository);
        if !path.join(".git").exists() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            reset::clone_checkout(&mirror, path)?;
            git(path, &["checkout", "--force", "--detach", snapshot_commit])?;
            if git(path, &["read-tree", tree_hash]).is_ok() {
                git(path, &["clean", "-ffdx", "-e", "/target"])?;
            }
            if caller_commit != snapshot_commit {
                git(path, &["update-ref", "--no-deref", "HEAD", caller_commit])?;
                git(path, &["read-tree", "HEAD"])?;
                stage_snapshot_ignored(path, tree_hash)?;
            }
            return Ok(());
        }

        // A checkout that a job has used owns every object of its HEAD: a job
        // can't read the mirror, so `dissociate_checkout` copied them. Computing
        // the tree writes the objects of every other file too. If both already
        // are what this job needs, only the last job's leftovers have to go.
        let alternates = path.join(".git/objects/info/alternates");
        let self_contained = !alternates.is_file();
        let own_tree = if self_contained {
            let tree = self.tree_hash(path).ok();
            if tree.as_deref() == Some(tree_hash)
                && git(path, &["rev-parse", "HEAD"]).ok().as_deref() == Some(caller_commit)
            {
                return self.clean_leftovers(path, tree_hash);
            }
            crate::setup_control::check()?;
            tree
        } else {
            None
        };
        // Objects fetched into the mirror since then are missing from such a
        // checkout, so it borrows the mirror's while files are checked out.
        if self_contained {
            let objects = git(
                &mirror,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "objects",
                ],
            )?;
            fs::write(&alternates, format!("{}\n", objects.trim()))?;
        }

        let current_tree = own_tree.map_or_else(|| self.tree_hash(path), Ok);
        let needs_repair = !current_tree.as_ref().is_ok_and(|tree| tree == tree_hash);
        let expected_available = needs_repair
            && git(
                &mirror,
                &["cat-file", "-e", &format!("{tree_hash}^{{tree}}")],
            )
            .is_ok();
        // A job can turn untracked snapshot source into a repository. Checking
        // out its files and cleaning with the snapshot in the index leaves its
        // .git behind, so restoring caller HEAD hides those files again. Repair
        // that metadata and retry once before diffing or discarding warm outputs.
        let current_tree = if expected_available
            && reset::remove_nested_git_metadata(&mirror, path, tree_hash)?
        {
            tracing::info!(workspace = %path.display(), "removed job-created nested Git metadata; retrying workspace tree computation");
            self.tree_hash(path)?
        } else {
            current_tree?
        };
        if current_tree != tree_hash && expected_available {
            let diff = git(
                path,
                &[
                    "diff-tree",
                    "--no-renames",
                    "--name-status",
                    "-r",
                    "-z",
                    &current_tree,
                    tree_hash,
                ],
            )?;
            let items: Vec<&str> = diff.split('\0').filter(|s| !s.is_empty()).collect();
            let mut to_checkout = Vec::new();
            let mut to_delete = Vec::new();
            let mut i = 0;
            while i + 1 < items.len() {
                let status = items[i];
                let file_path = items[i + 1];
                i += 2;
                if status.starts_with('D') {
                    to_delete.push(file_path);
                } else {
                    to_checkout.push(file_path);
                }
            }
            for file_path in to_delete {
                let full = path.join(file_path);
                if full.is_file() || full.is_symlink() {
                    let _ = fs::remove_file(&full);
                } else if full.is_dir() {
                    let _ = fs::remove_dir_all(&full);
                }
            }
            for chunk in to_checkout.chunks(100) {
                let mut args = vec!["--literal-pathspecs", "checkout", tree_hash, "--"];
                args.extend_from_slice(chunk);
                git(path, &args)?;
            }
        }
        if current_tree == tree_hash || expected_available {
            self.clean_leftovers(path, tree_hash)?;
        }

        let current_head = git(path, &["rev-parse", "HEAD"]).ok();
        let head_moved = current_head.as_deref() != Some(caller_commit);
        if head_moved {
            git(path, &["update-ref", "--no-deref", "HEAD", caller_commit])?;
        }
        if head_moved || current_tree != tree_hash {
            git(path, &["read-tree", "HEAD"])?;
            stage_snapshot_ignored(path, tree_hash)?;
        }
        if self_contained && !head_moved {
            // The checkout still owns everything HEAD names. The objects of the
            // files checked out above are written by the tree computation that
            // every caller verifies the result with. So it needs no repack.
            fs::remove_file(&alternates)?;
        }

        Ok(())
    }
    /// Removes everything the snapshot `tree` doesn't hold, except for `/target`.
    /// The tree hash of a checkout can't tell whether there is something, because
    /// it leaves out ignored files, and a job can hide any new file with a
    /// `.gitignore` beside it. Without this the next build of the same commit
    /// could pass or fail because of what the last one left.
    fn clean_leftovers(&self, path: &Path, tree: &str) -> io::Result<()> {
        // The checkout's own index lists the caller's commit, not the files the
        // caller hadn't committed yet, and Git would remove those.
        let index = self.state.join(format!("index-{}", Uuid::now_v7()));
        let run = |args: &[&str]| -> io::Result<()> {
            let done = output(git_command(path).args(args).env("GIT_INDEX_FILE", &index))?;
            if done.status.success() {
                return Ok(());
            }
            Err(invalid(String::from_utf8_lossy(&done.stderr)))
        };
        let cleaned = run(&["read-tree", tree])
            .and_then(|()| run(&["clean", "-ffdxq", "-e", "/target"]))
            .and_then(|()| reset::clear_hidden_folders(path, tree));
        let _ = fs::remove_file(&index);
        let _ = fs::remove_file(index.with_extension("lock"));
        cleaned
    }
    /// Check out each sibling at its snapshot unless `recorded` (the catalog's
    /// sibling commits) and the checkout itself both already show it. Callers
    /// record the siblings in the catalog after this succeeds.
    pub fn siblings(
        &self,
        workspace: &Path,
        siblings: &[SiblingSnapshot],
        recorded: &BTreeMap<String, String>,
    ) -> io::Result<()> {
        fs::create_dir_all(
            workspace
                .parent()
                .ok_or_else(|| invalid("workspace parent"))?,
        )?;
        for s in siblings {
            let path = paths::sibling(s).host.as_path();
            let caller_commit = s.base_commit.clone().unwrap_or_else(|| {
                resolve_caller_commit(&self.mirror(paths::sibling(s).caller.text()), &s.commit)
            });
            // Catalog entries survive harness teardown and external deletion.
            // A recorded commit is not proof that its checkout still exists or
            // that another process has not moved its HEAD since materialization.
            let checkout_matches = !self.is_interrupted(path)
                && path.is_dir()
                && path.join(".git").exists()
                && git(path, &["rev-parse", "HEAD"]).ok().as_deref() == Some(&caller_commit)
                && self.tree_hash(path).ok().as_deref() == Some(s.tree_hash.as_str());
            if recorded.get(paths::sibling(s).caller.text()) != Some(&s.commit) || !checkout_matches
            {
                // Only a checkout this job has to change can be left half
                // done. A matching one may be in use by another job.
                let mut changes = self.change_checkout(path)?;
                self.sync_workspace(
                    paths::sibling(s).caller.text(),
                    crate::caller_path::host(path),
                    &s.commit,
                    &s.tree_hash,
                    &caller_commit,
                )?;
                changes.usable = true;
                if self.tree_hash(path)? != s.tree_hash {
                    return Err(invalid("sibling tree hash mismatch"));
                }
            }
            let link = workspace
                .parent()
                .ok_or_else(|| invalid("workspace parent"))?
                .join(path.file_name().ok_or_else(|| invalid("sibling name"))?);
            if link != path {
                if link.symlink_metadata().is_ok() {
                    if !link.is_symlink() || fs::read_link(&link)? != path {
                        return Err(invalid("sibling link conflicts"));
                    }
                } else {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(path, link)?;
                    #[cfg(windows)]
                    return Err(invalid(
                        "native Windows hosts do not materialize host workspaces",
                    ));
                }
            }
        }
        Ok(())
    }
    /// Check out source and siblings, preserving an existing target directory.
    /// The caller keeps the returned value until its own last change to the
    /// checkout.
    /// New workspaces start with an empty target. Checkout runs without the
    /// engine state lock and the engine records the result afterwards.
    // The source repository, snapshot tree and caller commit have different
    // checkout roles; keep those inputs explicit beside the sibling snapshots.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn populate(
        &self,
        key: paths::HostPath<'_>,
        root: &str,
        commit: &str,
        siblings: &[SiblingSnapshot],
        recorded: &BTreeMap<String, String>,
        tree_hash: &str,
        caller_commit: &str,
    ) -> io::Result<reset::Changes<'_>> {
        self.siblings(key.as_path(), siblings, recorded)?;
        self.populate_main(key, root, commit, tree_hash, caller_commit)
    }
    /// The main-workspace part of `populate`: check out the source,
    /// preserving an existing target directory. A setup that mounts its
    /// siblings from snapshots calls this alone, so it never touches a
    /// sibling's host path.
    pub(crate) fn populate_main(
        &self,
        key: paths::HostPath<'_>,
        root: &str,
        commit: &str,
        tree_hash: &str,
        caller_commit: &str,
    ) -> io::Result<reset::Changes<'_>> {
        let path = key.as_path();
        let mut changes = self.change_checkout(path)?;
        self.sync_workspace(
            root,
            crate::caller_path::host(path),
            commit,
            tree_hash,
            caller_commit,
        )?;
        let target = path.join("target");
        if !target.exists() {
            fs::create_dir_all(&target)?;
        }
        changes.usable = true;
        Ok(changes)
    }
    /// Populate a workspace and record it in `catalog` in one step, for tests
    /// that exercise materialization directly.
    #[cfg(test)]
    pub fn materialize(
        &self,
        key: &str,
        root: &str,
        commit: &str,
        siblings: &[SiblingSnapshot],
        now: u64,
        catalog: &mut Catalog,
    ) -> io::Result<()> {
        let tree_hash = git(
            &self.ensure_mirror(root)?,
            &["rev-parse", &format!("{commit}^{{tree}}")],
        )?;
        self.populate(
            crate::caller_path::host_str(key),
            root,
            commit,
            siblings,
            &catalog.sibling_commits,
            &tree_hash,
            commit,
        )?;
        record_workspace(catalog, key, root, commit, siblings, now);
        atomic_json(&self.state.join("catalog.json"), catalog)
    }
    // These parameters are distinct checkout inputs; grouping them would hide
    // rather than clarify which repository, snapshot, and commit each step uses.
    pub fn tree_hash(&self, path: &Path) -> io::Result<String> {
        let index = self.state.join(format!("index-{}", Uuid::now_v7()));
        let run = |args: &[&str]| -> io::Result<String> {
            let out = output(
                Command::new("git")
                    .arg("--no-optional-locks")
                    .arg("-C")
                    .arg(path)
                    .args(args)
                    .env("GIT_INDEX_FILE", &index)
                    .env_remove("GIT_CONFIG_COUNT")
                    .env_remove("GIT_CONFIG_KEY_0")
                    .env_remove("GIT_CONFIG_VALUE_0"),
            )?;
            if !out.status.success() {
                return Err(invalid(String::from_utf8_lossy(&out.stderr)));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        // Exclude the root target entry and all its descendants regardless of Git
        // tracking or ignore status; nested directories such as src/target are source.
        let result = (|| {
            run(&["read-tree", "HEAD"])?;
            // git add reports an ignored target as an error even when a
            // negative pathspec excludes it. Enumerate source paths instead;
            // NUL framing also preserves filenames containing newlines.
            let listed = output(
                Command::new("git")
                    .arg("--no-optional-locks")
                    .arg("-C")
                    .arg(path)
                    .args([
                        "ls-files",
                        "-z",
                        "--cached",
                        "--others",
                        "--exclude-standard",
                    ])
                    .env("GIT_INDEX_FILE", &index)
                    .env_remove("GIT_CONFIG_COUNT")
                    .env_remove("GIT_CONFIG_KEY_0")
                    .env_remove("GIT_CONFIG_VALUE_0"),
            )?;
            if !listed.status.success() {
                return Err(invalid(String::from_utf8_lossy(&listed.stderr)));
            }
            // Read the real index, not the temporary HEAD index, to recover
            // ignored inputs that were force-added but never committed.
            let ignored = output(git_command(path).args([
                "ls-files",
                "-z",
                "--cached",
                "--ignored",
                "--exclude-standard",
            ]))?;
            if !ignored.status.success() {
                return Err(invalid(String::from_utf8_lossy(&ignored.stderr)));
            }
            let mut paths = Vec::new();
            let mut remove_paths = Vec::new();
            for name in listed
                .stdout
                .split(|b| *b == 0)
                .chain(ignored.stdout.split(|b| *b == 0))
                .filter(|s| !s.is_empty())
            {
                if name != b"target" && !name.starts_with(b"target/") {
                    paths.extend_from_slice(name);
                    paths.push(0);
                } else {
                    remove_paths.extend_from_slice(name);
                    remove_paths.push(0);
                }
            }
            // Skipping updates alone would retain committed target entries from
            // read-tree HEAD. Remove them from the temporary index as well.
            if !remove_paths.is_empty() {
                let mut remove = git_command(path);
                remove.env("GIT_INDEX_FILE", &index).args([
                    "update-index",
                    "--force-remove",
                    "-z",
                    "--stdin",
                ]);
                let removed = git_input(remove, &remove_paths)?;
                if !removed.status.success() {
                    return Err(invalid(String::from_utf8_lossy(&removed.stderr)));
                }
            }
            // --remove records tracked deletions and omits force-added ignored
            // paths that no longer exist on disk, matching snapshot capture.
            let mut update = git_command(path);
            update.env("GIT_INDEX_FILE", &index).args([
                "update-index",
                "--add",
                "--remove",
                "-z",
                "--stdin",
            ]);
            let updated = git_input(update, &paths)?;
            if !updated.status.success() {
                return Err(invalid(String::from_utf8_lossy(&updated.stderr)));
            }
            run(&["write-tree"])
        })();
        let _ = fs::remove_file(index);
        result
    }

    pub(crate) fn tree_hash_mismatch(path: &Path, expected: &str, computed: &str) -> io::Error {
        let diff = output(git_command(path).args([
            "diff-tree",
            "--no-renames",
            "--no-commit-id",
            "--name-only",
            "-r",
            "-z",
            "--end-of-options",
            expected,
            computed,
            "--",
        ]));
        let paths = match diff {
            Ok(diff) if diff.status.success() => {
                let names: Vec<_> = diff
                    .stdout
                    .split(|b| *b == 0)
                    .filter(|n| !n.is_empty())
                    .collect();
                // Keep complete path text until refusal redaction runs; cutting
                // a path here could expose a prefix of an environment secret.
                let mut shown = names
                    .iter()
                    .take(5)
                    .map(|name| String::from_utf8_lossy(name).into_owned())
                    .collect::<Vec<_>>()
                    .join(", ");
                if names.len() > 5 {
                    // Keep the count visible even if long paths reach the detail limit.
                    shown = format!("({} more) {shown}", names.len() - 5);
                }
                shown
            }
            _ => "unavailable (caller tree cannot be compared)".into(),
        };
        invalid(format!(
            "tree_hash_mismatch: computed_tree={computed}; differing paths: {paths}"
        ))
    }

    /// Use the durable request's snapshot even when the job checkout no longer
    /// contains its objects. Both host and VM checkouts read them from the mirror.
    pub(crate) fn changes_for_request(
        &self,
        path: &Path,
        prepared_javascript_directories: &[PathBuf],
        request: Option<&Run>,
    ) -> io::Result<Vec<String>> {
        let baseline = request.map(|request| {
            let mirror = self.mirror(paths::request(request).caller_repository_root.text());
            let caller_commit = request
                .base_commit
                .clone()
                .unwrap_or_else(|| resolve_caller_commit(&mirror, &request.snapshot_commit));
            (mirror, caller_commit, request.tree_hash.as_str())
        });
        self.changes(
            path,
            prepared_javascript_directories,
            baseline
                .as_ref()
                .map(|(mirror, commit, tree)| ChangeBaseline {
                    objects: mirror,
                    caller_commit: commit,
                    tree_hash: tree,
                }),
        )
    }

    #[cfg(unix)]
    pub(crate) fn changes_for_guest(
        &self,
        path: &Path,
        prepared_javascript_directories: &[PathBuf],
        request: &Run,
    ) -> io::Result<Vec<String>> {
        guest_scan::changes(self, path, prepared_javascript_directories, request)
    }

    /// Paths the job changed in its workspace: modified, deleted, staged and
    /// new untracked files, relative to the supplied snapshot when available.
    /// Writes under ignored paths such as target/ are not
    /// listed, nor are node_modules trees the runner prepared in the supplied
    /// workspace-relative package directories. A failed scan is an error, never
    /// an empty list, because callers read an empty list as "no changes".
    pub fn changes(
        &self,
        path: &Path,
        prepared_javascript_directories: &[PathBuf],
        baseline: Option<ChangeBaseline<'_>>,
    ) -> io::Result<Vec<String>> {
        self.changes_with_scan(
            ChangeScan::trusted(path),
            prepared_javascript_directories,
            baseline,
        )
    }

    fn changes_with_scan(
        &self,
        scan: ChangeScan<'_>,
        prepared_javascript_directories: &[PathBuf],
        baseline: Option<ChangeBaseline<'_>>,
    ) -> io::Result<Vec<String>> {
        let mut args = vec!["status", "--porcelain", "-z", "--untracked-files=all"];
        if scan.untrusted() {
            args.push("--ignore-submodules=all");
        }
        let status = scan.git(&args)?;
        let mut records = status.split(|b| *b == 0);
        let prepared_modules: Vec<_> = prepared_javascript_directories
            .iter()
            .map(|directory| directory.join("node_modules"))
            .collect();
        let snapshot = match baseline {
            Some(baseline) => {
                snapshot_entries(baseline.objects, baseline.caller_commit, baseline.tree_hash)?
            }
            None => BTreeMap::new(),
        };
        let excluded = |name: &Path| {
            prepared_modules
                .iter()
                .any(|modules| name.starts_with(modules))
        };
        let mut changes = Vec::new();
        while let Some(record) = records.next() {
            let Some(path) = record.get(3..) else {
                continue;
            };
            let prefix = &record[..3];
            if prefix[2] != b' ' {
                continue;
            }
            if !excluded(&change_path(path)) && !snapshot.contains_key(path) {
                changes.push(String::from_utf8_lossy(path).into_owned());
            }
            // Porcelain -z emits the destination first, then an unprefixed
            // source path for renames and copies. The source is not a status.
            if prefix[..2].iter().any(|b| matches!(b, b'R' | b'C')) {
                records.next();
            }
        }
        // A deleted snapshot-only file, or a caller edit reverted to HEAD, has
        // no status record. Compare every caller-dirty path, not just the ones
        // still returned by status, without hashing the rest of the workspace.
        let Some(baseline) = baseline else {
            return Ok(changes);
        };
        let mut names = Vec::new();
        let mut entries = Vec::new();
        for (name, entry) in snapshot {
            let relative = change_path(&name);
            if !excluded(&relative) {
                names.push(name);
                entries.push((relative, entry));
            }
        }
        let matches = matches_snapshots(&scan, baseline.objects, &entries)?;
        for (name, _) in names.iter().zip(matches).filter(|(_, matches)| !matches) {
            changes.push(String::from_utf8_lossy(name).into_owned());
        }
        Ok(changes)
    }
}
