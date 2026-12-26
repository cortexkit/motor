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

/// What has to change in a target before the job gets it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Repairs<'a> {
    /// Files that need an access entry for the job account.
    grant: Vec<&'a Path>,
    /// Directories that go to the job account.
    ownership: Vec<&'a Path>,
    /// Directories by the access list they get.
    masks: BTreeMap<String, Vec<&'a Path>>,
    /// Directories whose default access list goes.
    inheriting: Vec<&'a Path>,
}

impl Tree {
    /// The job owns its files; an owner's access doesn't depend on access lists,
    /// so these need no grant.
    fn repairs(&self, uid: u32, runner: u32, ownership_repaired: bool) -> io::Result<Repairs<'_>> {
        let mut repairs = Repairs {
            grant: self.foreign.iter().map(PathBuf::as_path).collect(),
            inheriting: self.inheriting.iter().map(PathBuf::as_path).collect(),
            ..Repairs::default()
        };
        for (path, metadata) in &self.directories {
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
                repairs.ownership.push(path);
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
            repairs.masks.entry(acl).or_default().push(path);
        }
        Ok(repairs)
    }
}

/// Gives the job account its target and nobody else write access to its
/// directories. After an earlier job nearly everything is as it should be, so
/// the tree is only read and the rest changed.
pub(super) fn restrict_directories(
    root: &Path,
    uid: u32,
    ownership_repaired: bool,
) -> io::Result<()> {
    let started = Instant::now();
    let tree = walk(root, uid, ownership_repaired)?;
    let repairs = tree.repairs(uid, unsafe { libc::geteuid() }, ownership_repaired)?;
    in_batches(&repairs.grant, super::grant_paths)?;
    in_batches(&repairs.ownership, |paths| {
        checked(
            crate::privilege::command("/usr/bin/chown")
                .args(["-h", "motor-job:motor-job", "--"])
                .args(paths),
        )
    })?;
    for (acl, paths) in &repairs.masks {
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
    in_batches(&repairs.inheriting, |paths| {
        checked(
            crate::privilege::command("/usr/bin/setfacl")
                .args(["-P", "-k", "--"])
                .args(paths),
        )
    })?;
    tracing::debug!(
        path = %root.display(),
        directories = tree.directories.len(),
        ownership_repairs = repairs.ownership.len(),
        mask_repairs = repairs.masks.values().map(Vec::len).sum::<usize>(),
        granted_files = repairs.grant.len(),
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

    /// A target with one file, directories of mode 0755 and no access lists. The
    /// fixture's account owns it.
    fn warm_target(name: &str) -> (cortexkit_test_support::ScratchDir, PathBuf) {
        let scratch = cortexkit_test_support::ScratchDir::new(name);
        let root = scratch.join("target");
        fs::create_dir_all(root.join("debug/deps")).unwrap();
        fs::write(root.join("debug/deps/artifact"), "built").unwrap();
        // New directories can take over an access list from the scratch folder.
        setfacl(&["-R", "-b", "-k"], &root);
        for path in ["", "debug", "debug/deps"] {
            set_mode(&root.join(path), 0o755);
        }
        (scratch, root)
    }

    fn setfacl(args: &[&str], path: &Path) {
        let output = std::process::Command::new("/usr/bin/setfacl")
            .args(args)
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_target_the_job_owns_is_read_once_and_only_what_differs_is_changed() {
        let (_scratch, root) = warm_target("target-directory-warm");
        let deps = root.join("debug/deps");
        // The fixture's account stands in for the job's.
        let job = unsafe { libc::geteuid() };
        let runner = job + 1;
        let tree = walk(&root, job, false).unwrap();
        assert_eq!(tree.directories.len(), 3);
        assert_eq!(
            tree.repairs(job, runner, false).unwrap(),
            Repairs::default()
        );
        // Nothing to change needs neither root nor the job account.
        restrict_directories(&root, job, false).unwrap();

        // One directory others can write, one private, one that passes on access.
        set_mode(&deps, 0o775);
        set_mode(&root.join("debug"), 0o700);
        setfacl(&["-d", "-m", "u::rwx,g::rwx,o::---"], &root);
        let tree = walk(&root, job, false).unwrap();
        assert_eq!(
            tree.repairs(job, runner, false).unwrap(),
            Repairs {
                masks: BTreeMap::from([
                    ("u::rwx,m::r-x,o::r-x".into(), vec![deps.as_path()]),
                    (
                        "u::rwx,m::r-x,o::---".into(),
                        vec![root.join("debug").as_path()]
                    ),
                ]),
                inheriting: vec![root.as_path()],
                ..Repairs::default()
            }
        );
    }

    #[test]
    fn what_the_runner_wrote_into_a_target_goes_to_the_job() {
        let (_scratch, root) = warm_target("target-directory-foreign");
        // Here the fixture's account stands in for the runner.
        let runner = unsafe { libc::geteuid() };
        let job = runner + 1;
        let tree = walk(&root, job, false).unwrap();
        let mut repairs = tree.repairs(job, runner, false).unwrap();
        repairs.ownership.sort();
        for paths in repairs.masks.values_mut() {
            paths.sort();
        }
        let (debug, deps, artifact) = (
            root.join("debug"),
            root.join("debug/deps"),
            root.join("debug/deps/artifact"),
        );
        let directories = vec![root.as_path(), debug.as_path(), deps.as_path()];
        assert_eq!(
            repairs,
            Repairs {
                grant: vec![artifact.as_path()],
                ownership: directories.clone(),
                masks: BTreeMap::from([(
                    format!("u::rwx,m::r-x,o::r-x,u:{runner}:rwx"),
                    directories
                )]),
                inheriting: Vec::new(),
            }
        );
        // Whoever owns a sticky directory may delete what others put there.
        set_mode(&debug, 0o1777);
        let tree = walk(&root, job, false).unwrap();
        let error = tree.repairs(job, runner, false).unwrap_err();
        assert!(error.to_string().contains("sticky"), "{error}");
    }

    #[test]
    fn only_directories_that_others_can_use_too_freely_or_not_at_all_are_changed() {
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
    #[ignore = "requires trusted operator, motor-job, ACLs and sudo"]
    fn isolated_a_target_with_runner_files_is_repaired_and_then_left_alone() {
        let (scratch, root) = warm_target("target-directory-isolated");
        let deps = root.join("debug/deps");
        let artifact = deps.join("artifact");
        set_mode(&artifact, 0o600);
        set_mode(&deps, 0o777);
        setfacl(&["-d", "-m", "u::rwx,g::rwx,o::---"], &root);
        let id = std::process::Command::new("/usr/bin/id")
            .args(["-u", super::super::USER])
            .output()
            .unwrap();
        let job: u32 = String::from_utf8(id.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let acl = |path: &Path| {
            let output = std::process::Command::new("/usr/bin/getfacl")
                .args(["--absolute-names", "--omit-header", "--numeric"])
                .arg(path)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };
        restrict_directories(&root, job, false).unwrap();
        let granted = acl(&artifact);
        assert!(granted.contains(&format!("user:{job}:rw-")), "{granted}");
        assert!(granted.contains("mask::rw-"), "{granted}");
        for path in [&root, &root.join("debug"), &deps] {
            assert_eq!(fs::metadata(path).unwrap().uid(), job);
            let acl = acl(path);
            assert!(acl.contains("mask::r-x"), "{acl}");
            assert!(acl.contains("other::r-x"), "{acl}");
            assert!(!acl.contains("default:"), "{acl}");
        }
        // A grant doesn't change who owns the file, so it is given again.
        let runner = unsafe { libc::geteuid() };
        let tree = walk(&root, job, false).unwrap();
        assert_eq!(
            tree.repairs(job, runner, false).unwrap(),
            Repairs {
                grant: vec![artifact.as_path()],
                ..Repairs::default()
            }
        );
        super::super::restore_runner_access(&scratch).unwrap();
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
