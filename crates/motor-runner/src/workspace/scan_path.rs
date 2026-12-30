//! Descriptor-relative inspection of a job-written tree without following symlinked ancestors.
use super::*;
use aws_lc_rs::digest;
use std::{
    ffi::{CStr, CString, OsString},
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{ffi::OsStringExt, fs::PermissionsExt},
    },
};

// Git can buffer its entire input while applying clean conversions. For
// larger files, compare the raw blob ID instead, with a separate scan budget.
const MAX_HASH_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LARGE_SCAN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// How many regular files make it worth starting the Git processes that a
/// comparison of many files at once needs.
const MIN_BATCH_FILES: usize = 4;
/// How many bytes of snapshot content one Git process returns at most.
const MAX_BATCH_BYTES: u64 = 16 * 1024 * 1024;

pub(super) enum Lookup {
    Missing,
    Blocked,
    Entry(Entry),
}

pub(super) struct Entry {
    parent: File,
    leaf: CString,
    stat: libc::stat,
}

fn open_at(parent: RawFd, name: &CStr, flags: i32) -> io::Result<File> {
    // Below the trusted worktree root, names are single validated components.
    // O_NOFOLLOW therefore protects every guest-controlled path component.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn unavailable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    )
}

pub(super) fn lookup(root: &Path, name: &Path) -> io::Result<Lookup> {
    let mut components = Vec::new();
    for component in name.components() {
        let Component::Normal(name) = component else {
            return Err(invalid("invalid change-scan path component"));
        };
        components.push(CString::new(name.as_encoded_bytes()).map_err(invalid)?);
    }
    let leaf = components
        .pop()
        .ok_or_else(|| invalid("empty change-scan path"))?;
    let root = CString::new(root.as_os_str().as_encoded_bytes()).map_err(invalid)?;
    let mut parent = open_at(libc::AT_FDCWD, &root, libc::O_RDONLY | libc::O_DIRECTORY)?;
    for component in components {
        parent = match open_at(
            parent.as_raw_fd(),
            &component,
            libc::O_RDONLY | libc::O_DIRECTORY,
        ) {
            Ok(directory) => directory,
            // A missing ancestor means the path doesn't exist either, as when
            // the caller deleted a whole folder. A symlinked or non-directory
            // ancestor is never followed, so its path stays unknown (Blocked).
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(Lookup::Missing),
            Err(error) if unavailable(&error) => return Ok(Lookup::Blocked),
            Err(error) => return Err(error),
        };
    }
    let mut stat = std::mem::MaybeUninit::uninit();
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            leaf.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(Lookup::Missing)
        } else {
            Err(error)
        };
    }
    Ok(Lookup::Entry(Entry {
        parent,
        leaf,
        stat: unsafe { stat.assume_init() },
    }))
}

impl Entry {
    fn kind(&self) -> libc::mode_t {
        self.stat.st_mode & libc::S_IFMT
    }

    fn read_link(&self) -> io::Result<OsString> {
        let mut bytes = vec![0; 256];
        loop {
            let size = unsafe {
                libc::readlinkat(
                    self.parent.as_raw_fd(),
                    self.leaf.as_ptr(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                )
            };
            if size < 0 {
                return Err(io::Error::last_os_error());
            }
            if (size as usize) < bytes.len() {
                bytes.truncate(size as usize);
                return Ok(OsString::from_vec(bytes));
            }
            if bytes.len() >= 65536 {
                return Err(invalid("change-scan symlink is too long"));
            }
            bytes.resize(bytes.len() * 2, 0);
        }
    }
}

/// Whether each entry's path still has the snapshot's content, type and mode.
///
/// Git stores a file as it is unless the path's attributes name a conversion or
/// its line endings are converted. Files for which neither can happen are
/// compared with the snapshot's content, read for many files at once. Every
/// other small file is hashed by a Git process of its own, which applies the
/// conversions. Large files are compared by their raw Git blob IDs.
pub(super) fn matches_snapshots(
    scan: &ChangeScan<'_>,
    objects: &Path,
    entries: &[(PathBuf, SnapshotEntry)],
) -> io::Result<Vec<bool>> {
    matches_snapshots_with_budget(scan, objects, entries, MAX_LARGE_SCAN_BYTES)
}

fn matches_snapshots_with_budget(
    scan: &ChangeScan<'_>,
    objects: &Path,
    entries: &[(PathBuf, SnapshotEntry)],
    mut large_bytes_left: u64,
) -> io::Result<Vec<bool>> {
    let mut compared: Vec<Option<bool>> = vec![None; entries.len()];
    let unconverted = unconverted_files(scan, objects, entries)?;
    let mut rest = &unconverted[..];
    while !rest.is_empty() {
        let mut bytes = 0u64;
        let count = rest
            .iter()
            .take_while(|(_, size)| {
                bytes += size;
                bytes <= MAX_BATCH_BYTES
            })
            .count();
        let (batch, later) = rest.split_at(count);
        rest = later;
        let blobs: Vec<_> = batch
            .iter()
            .map(|&(index, size)| (entries[index].1.blob.as_str(), size))
            .collect();
        let contents = snapshot_contents(objects, &blobs)?;
        let mut contents = contents.as_slice();
        for (&(index, _), (blob, size)) in batch.iter().zip(blobs) {
            let content = take_content(&mut contents, blob, size)
                .ok_or_else(|| invalid("cat-file --batch answered another object"))?;
            let (name, entry) = &entries[index];
            compared[index] = Some(matches_snapshot(
                scan,
                name,
                entry,
                Some(content),
                &mut large_bytes_left,
            )?);
        }
    }
    entries
        .iter()
        .zip(compared)
        .map(|((name, entry), compared)| match compared {
            Some(matches) => Ok(matches),
            None => matches_snapshot(scan, name, entry, None, &mut large_bytes_left),
        })
        .collect()
}

/// The entries that are regular files without an attribute that makes Git
/// convert their content, each with the size of its snapshot content. Line
/// endings are not judged here: only a file with a carriage return can be
/// affected by them. An empty answer means every entry is compared by itself.
pub(super) fn unconverted_files(
    scan: &ChangeScan<'_>,
    objects: &Path,
    entries: &[(PathBuf, SnapshotEntry)],
) -> io::Result<Vec<(usize, u64)>> {
    const ATTRIBUTES: [&str; 3] = ["filter", "ident", "working-tree-encoding"];
    let mut files = Vec::new();
    for (index, (name, entry)) in entries.iter().enumerate() {
        // Git opens attribute files by name and would follow a link among a
        // file's parent folders, so it is given only names without one.
        if matches!(entry.mode.as_str(), "100644" | "100755")
            && matches!(lookup(scan.path, name)?, Lookup::Entry(found) if found.kind() == libc::S_IFREG)
        {
            files.push(index);
        }
    }
    if files.len() < MIN_BATCH_FILES {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    let mut blobs = Vec::new();
    for &index in &files {
        let (name, entry) = &entries[index];
        names.extend_from_slice(name.as_os_str().as_encoded_bytes());
        names.push(0);
        blobs.extend_from_slice(entry.blob.as_bytes());
        blobs.push(b'\n');
    }
    // The same command settings as for hashing one file, so that Git reads the
    // same attribute files.
    let mut command = scan.command();
    command
        .args(["check-attr", "-z", "--stdin"])
        .args(ATTRIBUTES);
    let attributes = git_input(command, &names)?;
    let mut command = change_scan_command(objects);
    command.args(["cat-file", "--batch-check=%(objecttype) %(objectsize)"]);
    let sizes = git_input(command, &blobs)?;
    if !attributes.status.success() || !sizes.status.success() {
        return Ok(Vec::new());
    }
    // One name, attribute and value for each attribute of each file.
    let fields: Vec<&[u8]> = attributes.stdout.split(|byte| *byte == 0).collect();
    let sizes = String::from_utf8_lossy(&sizes.stdout);
    let sizes: Vec<&str> = sizes.lines().collect();
    if fields.len() != files.len() * ATTRIBUTES.len() * 3 + 1 || sizes.len() != files.len() {
        return Ok(Vec::new());
    }
    Ok(files
        .into_iter()
        .zip(fields.as_chunks::<{ ATTRIBUTES.len() * 3 }>().0)
        .zip(sizes)
        .filter(|((index, fields), _)| {
            fields.as_chunks::<3>().0.iter().all(|field| {
                field[0] == entries[*index].0.as_os_str().as_encoded_bytes()
                    && matches!(field[2], b"unspecified" | b"unset")
            })
        })
        .filter_map(|((index, _), size)| {
            // A missing object is answered with its name instead.
            let size: u64 = size.strip_prefix("blob ")?.parse().ok()?;
            (size <= MAX_BATCH_BYTES).then_some((index, size))
        })
        .collect())
}

/// Each blob's name and size on one line, followed by its content and a newline.
fn snapshot_contents(objects: &Path, blobs: &[(&str, u64)]) -> io::Result<Vec<u8>> {
    let mut input = String::new();
    for (blob, _) in blobs {
        input.push_str(blob);
        input.push('\n');
    }
    let mut command = change_scan_command(objects);
    command.args(["cat-file", "--batch=%(objectname) %(objectsize)"]);
    let output = git_input(command, input.as_bytes())?;
    if !output.status.success() {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(output.stdout)
}

/// Take the first blob off the output of [`snapshot_contents`], if it is `blob`.
fn take_content<'a>(contents: &mut &'a [u8], blob: &str, size: u64) -> Option<&'a [u8]> {
    let size = usize::try_from(size).ok()?;
    let all: &'a [u8] = contents;
    let rest = all.strip_prefix(format!("{blob} {size}\n").as_bytes())?;
    let content = rest.get(..size)?;
    *contents = rest[size..].strip_prefix(b"\n")?;
    Some(content)
}

fn large_file_matches(mut file: impl Read, size: u64, oid: &str) -> io::Result<bool> {
    let algorithm = match oid.len() {
        40 => &digest::SHA1_FOR_LEGACY_USE_ONLY,
        64 => &digest::SHA256,
        _ => return Ok(false),
    };
    // Hash the Git blob header as well as the raw content. Streaming the
    // snapshot from Git instead could buffer a whole packed delta object.
    let mut context = digest::Context::new(algorithm);
    context.update(format!("blob {size}\0").as_bytes());
    let mut block = [0; 32 * 1024];
    let mut remaining = size;
    while remaining > 0 {
        let count = remaining.min(block.len() as u64) as usize;
        file.read_exact(&mut block[..count])?;
        context.update(&block[..count]);
        remaining -= count as u64;
    }
    if file.read(&mut block[..1])? != 0 {
        return Ok(false);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    Ok(context
        .finish()
        .as_ref()
        .iter()
        .flat_map(|&byte| [HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]])
        .eq(oid.bytes()))
}

/// `unconverted` is the snapshot's content for a file that no attribute makes
/// Git convert.
fn matches_snapshot(
    scan: &ChangeScan<'_>,
    name: &Path,
    snapshot: &SnapshotEntry,
    unconverted: Option<&[u8]>,
    large_bytes_left: &mut u64,
) -> io::Result<bool> {
    let entry = match lookup(scan.path, name)? {
        Lookup::Entry(entry) => entry,
        Lookup::Missing => return Ok(snapshot.mode == "000000"),
        Lookup::Blocked => return Ok(false),
    };
    let mut command = scan.command();
    command.args(["hash-object", "--stdin"]);
    let output = match snapshot.mode.as_str() {
        "120000" if entry.kind() == libc::S_IFLNK => {
            git_input(command, entry.read_link()?.as_encoded_bytes())?
        }
        "100644" | "100755" if entry.kind() == libc::S_IFREG => {
            let observed_large = entry.stat.st_size > MAX_HASH_BYTES as i64;
            // O_NONBLOCK prevents a replaced FIFO from blocking the scanner.
            let file = match open_at(
                entry.parent.as_raw_fd(),
                &entry.leaf,
                libc::O_RDONLY | libc::O_NONBLOCK,
            ) {
                Ok(file) => file,
                Err(error) if observed_large || unavailable(&error) => return Ok(false),
                Err(error) => return Err(error),
            };
            let metadata = match file.metadata() {
                Ok(metadata) => metadata,
                Err(_) if observed_large => return Ok(false),
                Err(error) => return Err(error),
            };
            if !metadata.is_file()
                || (metadata.permissions().mode() & 0o100 != 0) != (snapshot.mode == "100755")
            {
                return Ok(false);
            }
            let size = metadata.len();
            if size > MAX_HASH_BYTES {
                // Batched snapshot blobs are small, so their raw bytes cannot
                // match a large file and no large read is needed.
                if unconverted.is_some() {
                    return Ok(false);
                }
                let Some(remaining) = large_bytes_left.checked_sub(size) else {
                    *large_bytes_left = 0;
                    return Ok(false);
                };
                *large_bytes_left = remaining;
                return Ok(large_file_matches(file, size, &snapshot.blob).unwrap_or(false));
            }
            // Bound the read as well as the initial size check: the descriptor
            // could grow, and virtual files can report a length of zero.
            let mut bytes = Vec::new();
            file.take(MAX_HASH_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_HASH_BYTES {
                return Ok(false);
            }
            // Line ending conversion, whichever setting asks for it, only
            // removes carriage returns.
            if let Some(content) = unconverted.filter(|_| !bytes.contains(&b'\r')) {
                return Ok(bytes == content);
            }
            // --stdin supplies only confined bytes; --path still selects Git's
            // clean filters and attributes for the original repository name.
            command.arg("--path").arg(name);
            git_input(command, &bytes)?
        }
        "160000" if entry.kind() == libc::S_IFDIR => {
            match lookup(scan.path, &name.join(".git"))? {
                Lookup::Missing => return Ok(true),
                Lookup::Blocked => return Ok(false),
                Lookup::Entry(_) => {}
            }
            if scan.untrusted() {
                return Ok(false);
            }
            let full = scan.path.join(name);
            if !change_scan_git(&full, &["status", "--porcelain", "--untracked-files=all"])?
                .is_empty()
            {
                return Ok(false);
            }
            return Ok(
                String::from_utf8_lossy(&change_scan_git(&full, &["rev-parse", "HEAD"])?)
                    .trim_end()
                    == snapshot.blob,
            );
        }
        _ => return Ok(false),
    };
    if !output.status.success() {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end() == snapshot.blob)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn large_file_budget_allows_exact_fit_and_stops_after_first_nonfit() {
        let repo = ScratchDir::new("motor-large-scan-budget");
        git(&repo, &["init", "--quiet"]).unwrap();
        let size = MAX_HASH_BYTES + 1;
        let entries = [
            ("fits", size),
            ("too-big", size + 1),
            ("would-fit", size),
            ("small", 1),
        ]
        .map(|(name, size)| {
            let file = File::create(repo.join(name)).unwrap();
            file.set_len(size).unwrap();
            let blob = git(
                &repo,
                &["-c", "core.bigFileThreshold=1", "hash-object", "-w", name],
            )
            .unwrap();
            (
                PathBuf::from(name),
                SnapshotEntry {
                    mode: "100644".into(),
                    blob,
                },
            )
        });
        let scan = ChangeScan::trusted(&repo);
        assert_eq!(
            matches_snapshots_with_budget(&scan, &repo, &entries[..1], size).unwrap(),
            [true]
        );
        assert_eq!(
            matches_snapshots_with_budget(&scan, &repo, &entries, 2 * size).unwrap(),
            [true, false, false, true]
        );
    }

    #[test]
    fn large_comparison_matches_git_sha256_and_requires_declared_length_and_eof() {
        let repo = ScratchDir::new("motor-large-scan-sha256");
        git(&repo, &["init", "--quiet", "--object-format=sha256"]).unwrap();
        fs::write(repo.join("input"), b"content").unwrap();
        let oid = git(&repo, &["hash-object", "-w", "input"]).unwrap();
        assert_eq!(oid.len(), 64);
        assert!(large_file_matches(&b"content"[..], 7, &oid).unwrap());
        let error = large_file_matches(&b"conten"[..], 7, &oid).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        let mut growing = &b"contentxx"[..];
        assert!(!large_file_matches(&mut growing, 7, &oid).unwrap());
        assert_eq!(
            growing, b"x",
            "only one byte past the declared length is read"
        );
    }
}
