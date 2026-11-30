use super::{Identity, target_tail, verify_identity};
use crate::{
    invalid, is_reparse,
    returned::{Failure, identity, open, validate_relative},
    source_directory,
};
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io,
    mem::{MaybeUninit, size_of},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FileAttributeTagInfo,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, VOLUME_NAME_GUID,
};

/// Identity of the cache root as mounted by the service, before job execution.
pub struct CacheRoot {
    path: PathBuf,
    id: Identity,
}

/// Once bound, only the original checkout junction may reach that cache root.
pub struct CacheTarget {
    cache: CacheRoot,
    junction: Identity,
}

fn open_directory(path: &Path, flags: u32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | flags)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

fn open_junction(path: &Path) -> io::Result<File> {
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa0000003;
    let file = open_directory(path, FILE_FLAG_OPEN_REPARSE_POINT)?;
    let mut tag = MaybeUninit::<FILE_ATTRIBUTE_TAG_INFO>::uninit();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            tag.as_mut_ptr().cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let tag = unsafe { tag.assume_init() };
    if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
        || tag.ReparseTag != IO_REPARSE_TAG_MOUNT_POINT
    {
        return Err(invalid("target is not a directory junction"));
    }
    Ok(file)
}

fn volume_path(file: &File) -> io::Result<PathBuf> {
    let mut path = vec![0u16; 260];
    loop {
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                path.len() as u32,
                VOLUME_NAME_GUID,
            )
        } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < path.len() {
            return Ok(PathBuf::from(OsString::from_wide(&path[..len])));
        }
        path.resize(len + 1, 0);
    }
}

impl CacheRoot {
    pub fn capture(mount: &Path) -> io::Result<Self> {
        let root = open_directory(mount, 0)?;
        let metadata = root.metadata()?;
        if !metadata.is_dir() || is_reparse(&metadata) {
            return Err(invalid("cache root is not a physical directory"));
        }
        Ok(Self {
            path: volume_path(&root)?,
            id: identity(&root)?,
        })
    }

    pub fn bind(self, junction: &Path) -> io::Result<CacheTarget> {
        let junction = open_junction(junction)?;
        Ok(CacheTarget {
            cache: self,
            junction: identity(&junction)?,
        })
    }
}

impl CacheTarget {
    pub(in crate::returned) fn open(
        &self,
        workspace: &Path,
        relative: &str,
    ) -> Result<(File, Vec<File>), Failure> {
        validate_relative(relative)?;
        let Some(rest) = target_tail(relative) else {
            return open(workspace, relative);
        };
        let path = workspace.join("target");
        let junction = open_junction(&path).map_err(|_| Failure::Escape)?;
        verify_identity(
            self.junction,
            identity(&junction).map_err(|_| Failure::Escape)?,
        )?;
        let resolved = open_directory(&path, 0).map_err(|_| Failure::Escape)?;
        verify_identity(
            self.cache.id,
            identity(&resolved).map_err(|_| Failure::Escape)?,
        )?;
        let root = source_directory(&self.cache.path).map_err(|_| Failure::Escape)?;
        verify_identity(self.cache.id, identity(&root).map_err(|_| Failure::Escape)?)?;

        // Walk from the recorded volume path, not through the job-writable
        // junction or its mount path. The identity-checked root stays pinned.
        let (file, mut ancestors) = open(&self.cache.path, rest)?;
        ancestors.extend([junction, root]);
        Ok((file, ancestors))
    }
}

#[cfg(test)]
mod tests;
