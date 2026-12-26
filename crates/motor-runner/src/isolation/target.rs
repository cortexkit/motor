//! Final directory permissions for an ordinary job's private build output.

use super::checked;
use std::{
    collections::BTreeMap,
    ffi::CString,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::Instant,
};

const BATCH: usize = 128;

/// What one walk over a target found.
#[derive(Default)]
struct Tree {
    directories: Vec<(PathBuf, fs::Metadata)>,
    /// Files the job account doesn't own, such as ones the runner wrote.
    foreign: Vec<PathBuf>,
    /// Directories that pass an access list on to new files in them.
    inheriting: Vec<PathBuf>,
}

/// Gives the job account its target and nobody else write access to its
/// directories. After an earlier job nearly everything is as it should be, so
/// the tree is only read and the rest changed. The job owns its files; an owner's
/// access doesn't depend on access lists, so these need no grant.
pub(super) fn restrict_directories(
    root: &Path,
    uid: u32,
    ownership_repaired: bool,
) -> io::Result<()> {
    let started = Instant::now();
    let runner = unsafe { libc::geteuid() };
    let tree = walk(root, uid, ownership_repaired)?;
    let mut ownership = Vec::new();
    let mut masks: BTreeMap<String, Vec<&Path>> = BTreeMap::new();
    for (path, metadata) in &tree.directories {
        let owner = if ownership_repaired || metadata.uid() == uid {
            // An already-job-owned directory may deliberately be read-only.
            // A named job ACL never overrides its owner bits; keep that limit.
            if !ownership_repaired && is_restricted(metadata.mode()) {
                continue;
            }
            (metadata.mode() >> 6) & 7
        } else {
            if metadata.mode() & 0o1000 != 0 {
                // Owning a sticky directory grants unlink rights beyond its
                // named rwx ACL. Refuse rather than expanding the job's access.
                return Err(io::Error::other(format!(
                    "cannot transfer non-job-owned sticky target directory: {}",
                    path.display()
                )));
            }
            ownership.push(path.as_path());
            // The job builds in here, so its new owner may do everything.
            7
        };
        let mut acl = directory_acl(owner, metadata.mode());
        if !ownership_repaired && metadata.uid() != uid && metadata.uid() == runner {
            // The runner could traverse its private directory as owner during
            // the walk. Preserve that access after chown; the explicit mask
            // keeps its named write ineffective until post-job reclamation.
            acl.push_str(&format!(",u:{runner}:rwx"));
        }
        masks.entry(acl).or_default().push(path);
    }
    let foreign: Vec<_> = tree.foreign.iter().map(PathBuf::as_path).collect();
    in_batches(&foreign, super::grant_paths)?;
    in_batches(&ownership, |paths| {
        checked(
            crate::privilege::command("/usr/bin/chown")
                .args(["-h", "motor-job:motor-job", "--"])
                .args(paths),
        )
    })?;
    for (acl, paths) in &masks {
        // Keep every named entry, including runner cleanup access. Only
        // directories lose effective non-owner write; regular files keep
        // the job write ACL needed for runner-owned cached build outputs.
        in_batches(paths, |paths| {
            checked(
                crate::privilege::command("/usr/bin/setfacl")
                    .args(["-P", "-m", acl, "--"])
                    .args(paths),
            )
        })?;
    }
    let inheriting: Vec<_> = tree.inheriting.iter().map(PathBuf::as_path).collect();
    in_batches(&inheriting, |paths| {
        checked(
            crate::privilege::command("/usr/bin/setfacl")
                .args(["-P", "-k", "--"])
                .args(paths),
        )
    })?;
    tracing::debug!(
        path = %root.display(),
        directories = tree.directories.len(),
        ownership_repairs = ownership.len(),
        mask_repairs = masks.values().map(Vec::len).sum::<usize>(),
        granted_files = foreign.len(),
        elapsed_ms = started.elapsed().as_millis(),
        "restricted job target directory masks"
    );
    Ok(())
}

fn in_batches(paths: &[&Path], work: impl FnMut(&[&Path]) -> io::Result<()>) -> io::Result<()> {
    paths.chunks(BATCH).try_for_each(work)
}

/// Whether a directory's mode already is what `directory_acl` would make it:
/// others can't write, and the group bits, which are the mask if the directory
/// has an access list, are read and search.
fn is_restricted(mode: u32) -> bool {
    mode & 0o072 == 0o050
}

fn directory_acl(owner: u32, mode: u32) -> String {
    let permissions = |bits| {
        format!(
            "{}{}{}",
            if bits & 4 != 0 { 'r' } else { '-' },
            if bits & 2 != 0 { 'w' } else { '-' },
            if bits & 1 != 0 { 'x' } else { '-' },
        )
    };
    // Preserve other-class read/search restrictions rather than granting r-x
    // to directories that used to be private.
    format!(
        "u::{},m::r-x,o::{}",
        permissions(owner),
        permissions(mode & 5)
    )
}

fn walk(root: &Path, uid: u32, ownership_repaired: bool) -> io::Result<Tree> {
    let mut pending = vec![root.to_path_buf()];
    let mut tree = Tree::default();
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("job target directory is not physical"));
        }
        ensure_runner_search(&path, &metadata)?;
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if !ownership_repaired && !kind.is_symlink() && entry.metadata()?.uid() != uid {
                tree.foreign.push(entry.path());
            }
        }
        if !ownership_repaired && has_default_acl(&path)? {
            tree.inheriting.push(path.clone());
        }
        tree.directories.push((path, metadata));
    }
    Ok(tree)
}

fn has_default_acl(path: &Path) -> io::Result<bool> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: both names are live NUL-terminated strings, and a size of zero
    // asks for the length without writing to the null buffer.
    let length = unsafe {
        libc::lgetxattr(
            name.as_ptr(),
            c"system.posix_acl_default".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    if length >= 0 {
        return Ok(length > 0);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENODATA) | Some(libc::EOPNOTSUPP) => Ok(false),
        _ => Err(error),
    }
}

fn ensure_runner_search(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    let runner = unsafe { libc::geteuid() };
    if runner == 0 {
        return Ok(());
    }
    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: name is a live NUL-terminated pathname; faccessat borrows it.
    if unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            name.as_ptr(),
            libc::R_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    } == 0
    {
        return Ok(());
    }
    // Initial chown can leave private directories unreadable to an
    // unprivileged runner. Grant traversal only where the walk needs it;
    // avoid another recursive ACL pass over all cached regular files.
    let acl = if metadata.uid() == runner {
        "u::rwx".to_owned()
    } else {
        format!("u:{runner}:rwx")
    };
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-P", "-m", &acl, "--"])
            .arg(path),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_acl_preserves_owner_and_other_limits_without_mask_write() {
        for owner in 0..8 {
            for other in 0..8 {
                let acl = directory_acl(owner, 0o770 | other);
                assert!(acl.contains("m::r-x"), "{acl}");
                let entries: Vec<_> = acl.split(',').collect();
                let other_permissions = entries[2].strip_prefix("o::").unwrap();
                assert_eq!(other_permissions.as_bytes()[0] == b'r', other & 4 != 0);
                assert_eq!(other_permissions.as_bytes()[1], b'-');
                assert_eq!(other_permissions.as_bytes()[2] == b'x', other & 1 != 0);
                let owner_permissions = entries[0].strip_prefix("u::").unwrap();
                for (index, bit) in [4, 2, 1].into_iter().enumerate() {
                    assert_eq!(
                        owner_permissions.as_bytes()[index] != b'-',
                        owner & bit != 0
                    );
                }
            }
        }
    }

    #[test]
    fn a_target_the_job_owns_is_read_once_and_only_what_differs_is_changed() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = cortexkit_test_support::ScratchDir::new("target-directory-warm");
        let root = scratch.join("target");
        fs::create_dir_all(root.join("debug/deps")).unwrap();
        fs::write(root.join("debug/deps/artifact"), "built").unwrap();
        // New directories can take over an access list from the scratch folder.
        match std::process::Command::new("setfacl")
            .args(["-R", "-b", "-k"])
            .arg(&root)
            .status()
        {
            Ok(status) => assert!(status.success()),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
        }
        for path in ["", "debug", "debug/deps"] {
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The fixture's account stands in for the job's: it owns the whole tree.
        // Nothing needs a change, so this needs neither root nor the account.
        let uid = unsafe { libc::geteuid() };
        restrict_directories(&root, uid, false).unwrap();
        let tree = walk(&root, uid, false).unwrap();
        assert!(tree.foreign.is_empty());
        assert!(tree
            .directories
            .iter()
            .all(|(_, metadata)| is_restricted(metadata.mode())));
        // To another account the same file is one the runner wrote.
        let tree = walk(&root, uid + 1, false).unwrap();
        assert_eq!(tree.foreign, [root.join("debug/deps/artifact")]);
        for (mode, restricted) in [
            (0o755, true),
            (0o555, true),
            (0o750, true),
            (0o700, false),
            (0o775, false),
            (0o757, false),
            (0o1777, false),
        ] {
            assert_eq!(is_restricted(mode), restricted, "{mode:o}");
        }
    }

    #[test]
    fn directory_walk_excludes_files_and_does_not_follow_symlinks() {
        let scratch = cortexkit_test_support::ScratchDir::new("target-directory-walk");
        let root = scratch.join("target");
        let outside = scratch.join("outside");
        fs::create_dir_all(root.join("bd/hash/out")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(root.join("cached-output"), "retained").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let directories = walk(&root, unsafe { libc::geteuid() }, true)
            .unwrap()
            .directories;
        assert_eq!(directories.len(), 4);
        assert!(directories.iter().all(|(path, _)| path.starts_with(&root)));
        assert_eq!(
            fs::read_to_string(root.join("cached-output")).unwrap(),
            "retained"
        );
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }
}
