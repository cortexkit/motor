use std::path::Path;

pub(crate) fn value(cargo_home: &Path) -> &'static str {
    if std::fs::symlink_metadata(cargo_home.join("go-proxy")).is_ok_and(|meta| meta.is_dir()) {
        // The fixed guest mount and directory name contain only URL-safe bytes.
        "file:///opt/motor/job/cargo-home/go-proxy"
    } else {
        "off"
    }
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) use ownership::claim;

#[cfg(any(test, target_os = "macos"))]
mod ownership {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, openat, statat};
    use rustix::io::Errno;
    use std::{ffi::CStr, fs::File, io, os::fd::AsRawFd};

    pub(crate) fn claim(cargo_home: &File, uid: libc::uid_t, gid: libc::gid_t) -> io::Result<()> {
        let name = c"go-proxy";
        match statat(cargo_home, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {}
            Ok(_) | Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        // The share is already verified and no job code has started. The
        // proxy was published with a private root, not as shared Cargo data.
        claim_entry(cargo_home, name, fstat(cargo_home)?.st_dev, uid, gid)
    }

    fn claim_entry(
        parent: &File,
        name: &CStr,
        device: rustix::fs::Dev,
        uid: libc::uid_t,
        gid: libc::gid_t,
    ) -> io::Result<()> {
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = FileType::from_raw_mode(stat.st_mode);
        let (extra, mode) = match kind {
            FileType::Directory => (OFlags::DIRECTORY, Mode::RUSR | Mode::XUSR),
            FileType::RegularFile if stat.st_nlink == 1 => (OFlags::NONBLOCK, Mode::RUSR),
            _ => return Err(unsafe_proxy()),
        };
        if stat.st_dev != device || !Mode::from_bits_truncate(stat.st_mode).contains(mode) {
            return Err(unsafe_proxy());
        }
        let file = File::from(openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | extra,
            Mode::empty(),
        )?);
        let opened = fstat(&file)?;
        if opened.st_dev != stat.st_dev
            || opened.st_ino != stat.st_ino
            || opened.st_mode != stat.st_mode
            || (kind == FileType::RegularFile && opened.st_nlink != 1)
        {
            return Err(unsafe_proxy());
        }
        if kind == FileType::Directory {
            for entry in Dir::read_from(&file)? {
                let entry = entry?;
                let name = entry.file_name();
                if name != c"." && name != c".." {
                    claim_entry(&file, name, device, uid, gid)?;
                }
            }
        }
        if opened.st_uid != uid && unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn unsafe_proxy() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, "unsafe staged Go proxy")
    }
}

#[cfg(test)]
mod tests;
