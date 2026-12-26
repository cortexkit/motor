//! Opening and binding files that only root may control.
use crate::{Error, Result};
use std::{
    ffi::CString,
    fs::{File, Metadata},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};

pub const RESOLVE: u64 = 0x08 | 0x04 | 0x01; // BENEATH | NO_SYMLINKS | NO_XDEV
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}
fn cstr(bytes: &[u8]) -> Result<CString> {
    CString::new(bytes).map_err(|_| Error("NUL in filesystem path".into()))
}
pub fn beneath(dir: RawFd, name: &str, flags: i32, mode: u32) -> Result<File> {
    let name = cstr(name.as_bytes())?;
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64,
        mode: mode as u64,
        resolve: RESOLVE,
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir,
            name.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}
pub fn reflink(source: &File, dest: &File) -> Result<()> {
    // There is deliberately no byte-copy fallback: images and disks are on
    // the configured XFS volume and the performance contract depends on CoW.
    if unsafe {
        libc::ioctl(
            dest.as_raw_fd(),
            0x40049409 as libc::c_ulong,
            source.as_raw_fd(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
pub fn trusted_file(path: &Path) -> Result<File> {
    // Config paths are root-controlled, but reject writable ancestors as well:
    // ownership of a final inode does not prevent replacing its directory entry.
    let mut current = std::path::PathBuf::from("/");
    for component in path.components() {
        if let std::path::Component::Normal(name) = component {
            current.push(name);
            let meta = std::fs::symlink_metadata(&current).map_err(|error| {
                Error(format!(
                    "cannot inspect helper input {}: {error}",
                    current.display()
                ))
            })?;
            trusted(&current, &meta)?;
        } else if !matches!(component, std::path::Component::RootDir) {
            return Err(Error(format!(
                "trusted path must be absolute without traversal: {}",
                path.display()
            )));
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            Error(format!(
                "cannot open trusted helper input {}: {error}",
                path.display()
            ))
        })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(Error(format!(
            "trusted input is not a regular file: path={} uid={} gid={} mode={:04o}",
            path.display(),
            metadata.uid(),
            metadata.gid(),
            metadata.mode() & 0o7777
        )));
    }
    Ok(file)
}
pub fn trusted(path: &Path, meta: &Metadata) -> Result<()> {
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 || meta.file_type().is_symlink() {
        return Err(Error(format!(
            "helper input or directory must be root-owned, non-writable and not a symlink: path={} uid={} gid={} mode={:04o} symlink={}",
            path.display(), meta.uid(), meta.gid(), meta.mode() & 0o7777, meta.file_type().is_symlink()
        )));
    }
    Ok(())
}
pub fn chown(file: &File, uid: u32) -> Result<()> {
    if unsafe { libc::fchown(file.as_raw_fd(), uid, uid) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
pub fn bind_readonly(source: &File, target: &Path) -> Result<()> {
    let source = cstr(format!("/proc/self/fd/{}", source.as_raw_fd()).as_bytes())?;
    let target = cstr(target.as_os_str().as_bytes())?;
    if unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    if unsafe {
        libc::mount(
            std::ptr::null(),
            target.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND
                | libc::MS_REMOUNT
                | libc::MS_RDONLY
                | libc::MS_NOSUID
                | libc::MS_NODEV
                | libc::MS_NOEXEC,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
pub fn unmount(path: &Path) -> Result<()> {
    let path = cstr(path.as_os_str().as_bytes())?;
    if unsafe { libc::umount2(path.as_ptr(), 0) } != 0 {
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOENT)) {
            return Err(err.into());
        }
    }
    Ok(())
}
