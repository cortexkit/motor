use std::{
    ffi::CString,
    fs::{File, Metadata},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::PermissionsExt},
    },
    path::{Component, Path},
};

/// A file for data that is still arriving. It has no name, so it disappears
/// however this process ends.
pub(super) fn stage(root: &Path) -> io::Result<File> {
    let directory = open_root(root)?;
    let temporary = CString::new(format!(
        ".ck-motor-stage-{}",
        motor_protocol::Uuid::now_v7()
    ))
    .unwrap();
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            temporary.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    // Unlink while the descriptor is open: disconnect, reset and process death
    // discard staging automatically, without ever exposing an incomplete target.
    if unsafe { libc::unlinkat(directory.as_raw_fd(), temporary.as_ptr(), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

fn name(path: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(path.as_bytes()).map_err(io::Error::other)
}

fn open_directory(parent: &File, name: &CString) -> io::Result<File> {
    // Each step is relative to an already-open directory; no path lookup may
    // follow a symlink, including a concurrently substituted parent.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            // O_NOFOLLOW with O_DIRECTORY can report ENOTDIR for a symlink.
            Some(libc::ELOOP | libc::ENOTDIR) => io::Error::other(format!(
                "destination folders must be directories, not symlinks: {error}"
            )),
            _ => error,
        });
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_root(root: &Path) -> io::Result<File> {
    let mut directory = File::open("/")?;
    for component in root.components() {
        if let Component::Normal(component) = component {
            directory = open_directory(&directory, &name(component)?)?;
        }
    }
    Ok(directory)
}

/// The file at `relative` below `root`, or nothing if there is none. Like
/// [`install`] it follows no link.
pub(super) fn open(root: &Path, relative: &Path) -> io::Result<Option<File>> {
    let opened = (|| {
        let mut directory = open_root(root)?;
        for component in relative.parent().unwrap().components() {
            if let Component::Normal(component) = component {
                directory = open_directory(&directory, &name(component)?)?;
            }
        }
        let file = name(relative.file_name().unwrap())?;
        // Without O_NONBLOCK, opening a pipe would wait for a writer.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                file.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            return Err(match error.raw_os_error() {
                Some(libc::ELOOP) => io::Error::other(super::NOT_REGULAR),
                _ => error,
            });
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    })();
    match opened {
        Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
        Ok(_) => Err(io::Error::other(super::NOT_REGULAR)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether a file is as executable as the job reported. The other permissions
/// come from this computer.
pub(super) fn has_mode(file: &Metadata, reported: Option<u32>) -> bool {
    reported.is_none_or(|mode| (file.permissions().mode() ^ mode) & 0o100 == 0)
}

/// Puts `data` at `relative` below `root` in one step, and creates missing
/// folders. Nothing outside `root` is touched, whatever happens to the folders
/// meanwhile. Without a `reported_mode` an existing file keeps its permissions.
/// With `create_only`, publication fails if the name is already in use.
pub(super) fn install(
    root: &Path,
    relative: &Path,
    data: &mut dyn io::Read,
    reported_mode: Option<u32>,
    create_only: bool,
) -> io::Result<()> {
    let mut directory = open_root(root)?;
    for component in relative.parent().unwrap().components() {
        let Component::Normal(component) = component else {
            continue;
        };
        let component = name(component)?;
        match open_directory(&directory, &component) {
            Ok(child) => directory = child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let result =
                    unsafe { libc::mkdirat(directory.as_raw_fd(), component.as_ptr(), 0o755) };
                if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::last_os_error());
                }
                directory = open_directory(&directory, &component)?;
            }
            Err(error) => return Err(error),
        }
    }
    let destination = name(relative.file_name().unwrap())?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            destination.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    // If the file didn't report an executable bit, keep existing permissions.
    let mut existing_mode = None;
    if result == 0 {
        let stat = unsafe { stat.assume_init() };
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(io::Error::other(super::NOT_REGULAR));
        }
        if create_only {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if reported_mode.is_none() {
            existing_mode = Some(stat.st_mode & 0o7777);
        }
    } else if io::Error::last_os_error().kind() != io::ErrorKind::NotFound {
        return Err(io::Error::last_os_error());
    }
    let temporary = CString::new(format!(
        ".ck-motor-return-{}",
        motor_protocol::Uuid::now_v7()
    ))
    .unwrap();
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            temporary.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            reported_mode.unwrap_or(0o666),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = (|| {
        if let Some(mode) = existing_mode {
            if unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        io::copy(data, &mut file)?;
        file.sync_all()?;
        let parent = directory.as_raw_fd();
        let from = temporary.as_ptr();
        let to = destination.as_ptr();
        let published = if create_only {
            // linkat will not overwrite a file created while we were copying.
            unsafe { libc::linkat(parent, from, parent, to, 0) }
        } else {
            // The rename replaces the entry, never the target of a link at it.
            unsafe { libc::renameat(parent, from, parent, to) }
        };
        if published < 0 {
            return Err(io::Error::last_os_error());
        }
        if create_only && unsafe { libc::unlinkat(parent, from, 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        directory.sync_all()
    })();
    if result.is_err() {
        unsafe {
            libc::unlinkat(directory.as_raw_fd(), temporary.as_ptr(), 0);
        }
    }
    result
}
