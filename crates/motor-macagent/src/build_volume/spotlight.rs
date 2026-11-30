use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, openat, statat, unlinkat};
use rustix::io::Errno;
use std::{ffi::CStr, fs::File, io, os::fd::AsFd};

const STORE: &CStr = c".Spotlight-V100";

/// Remove index data left on the volume before the job takes ownership. An
/// earlier job could have put a link here, so inspect it without following it.
pub(super) fn remove_index(root: &File) -> io::Result<()> {
    match statat(root, STORE, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => remove_tree(root, STORE, 0),
            FileType::Symlink => Err(super::invalid(
                "the build volume held a .Spotlight-V100 link",
            )),
            _ => Err(super::invalid(".Spotlight-V100 is not a directory")),
        },
    }
}

fn remove_tree(parent: impl AsFd, name: &CStr, depth: usize) -> io::Result<()> {
    // A job can construct a deeper tree than the agent can safely recurse into.
    // An unusable cache can be reformatted instead.
    if depth >= 64 {
        return Err(super::invalid(".Spotlight-V100 is nested too deeply"));
    }
    let dir = openat(
        &parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if fstat(&dir)?.st_dev != fstat(&parent)?.st_dev {
        return Err(super::invalid(
            "another filesystem is mounted inside .Spotlight-V100",
        ));
    }
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let stat = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            remove_tree(&dir, name, depth + 1)?;
        } else {
            // This unlinks nested symlinks themselves, never their targets.
            unlinkat(&dir, name, AtFlags::empty())?;
        }
    }
    unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}
