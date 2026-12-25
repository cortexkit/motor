use super::NOT_REGULAR;
use std::{
    ffi::{CStr, CString},
    fs::{File, OpenOptions},
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::Path,
};

/// An open folder. Everything in it is looked up relative to this handle and
/// never through a symlink.
pub(super) struct Folder(File);

impl Folder {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .map(Self)
    }

    pub(super) fn folder(&self, name: &str) -> io::Result<Self> {
        open_at(&self.0, &c_name(name), libc::O_DIRECTORY).map(Self)
    }

    pub(super) fn contains(&self, name: &str) -> io::Result<bool> {
        match stat_at(&self.0, &c_name(name)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Opens a regular file, and says whether its owner may run it.
    pub(super) fn file(&self, name: &str) -> Result<(File, bool), &'static str> {
        let name = c_name(name);
        if stat_at(&self.0, &name)
            .map_err(|_| "cannot inspect the file")?
            .st_mode
            & libc::S_IFMT
            != libc::S_IFREG
        {
            return Err(NOT_REGULAR);
        }
        // Nonblocking also avoids waiting if a FIFO replaces the file
        // between the metadata check and open.
        let file = open_at(&self.0, &name, libc::O_NONBLOCK)
            .map_err(|_| "cannot open the file without following symlinks")?;
        let metadata = file
            .metadata()
            .map_err(|_| "cannot inspect the opened file")?;
        if !metadata.is_file() {
            return Err(NOT_REGULAR);
        }
        Ok((file, metadata.permissions().mode() & 0o100 != 0))
    }
}

fn c_name(name: &str) -> CString {
    CString::new(name).expect("path components were checked for NUL")
}

fn open_at(dir: &File, part: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: dir remains open, part is NUL-terminated, and O_CREAT is not set.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            part.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that File now owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn stat_at(dir: &File, part: &CStr) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::uninit();
    // SAFETY: dir and part are live and stat points to storage of the correct size.
    let status = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            part.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatat initialized stat on success.
    Ok(unsafe { stat.assume_init() })
}
