use super::NOT_REGULAR;
use std::{ffi::OsStr, fs::File, io, path::Path};
use subc_os::{
    open_directory_nofollow_at, open_regular_nofollow_all, open_single_link_file_nofollow_at,
    retained_directory_path, OpenRegularError, OpenRetainedError,
};

/// An open folder. Everything in it is looked up relative to this handle and
/// never through a link or junction.
pub(super) struct Folder(File);

impl Folder {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        crate::local_files::open_folder(path).map(Self)
    }

    pub(super) fn folder(&self, name: &str) -> io::Result<Self> {
        open_directory_nofollow_at(&self.0, OsStr::new(name))
            .map_err(io::Error::other)?
            .map(Self)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    pub(super) fn contains(&self, name: &str) -> io::Result<bool> {
        match open_directory_nofollow_at(&self.0, OsStr::new(name)) {
            Ok(folder) => Ok(folder.is_some()),
            Err(OpenRetainedError::Io(error)) => Err(error),
            // Something other than a folder has this name.
            Err(_) => Ok(true),
        }
    }

    /// Opens a regular file. Windows has no executable bit to report.
    pub(super) fn file(&self, name: &str) -> Result<(File, bool), &'static str> {
        const REFUSED: &str = "cannot open the file without following symlinks";
        match open_single_link_file_nofollow_at(&self.0, OsStr::new(name)) {
            Ok(Some(file)) => Ok((file, false)),
            Ok(None) => Err("cannot inspect the file"),
            Err(OpenRetainedError::Symlink | OpenRetainedError::NotRegular) => Err(NOT_REGULAR),
            // Package managers give one file several names. The call above
            // refuses those, so open it by the path of this same folder.
            Err(OpenRetainedError::Hardlinked) => {
                let folder = retained_directory_path(&self.0).map_err(|_| REFUSED)?;
                match open_regular_nofollow_all(&folder.join(name)) {
                    Ok(file) => Ok((file, false)),
                    Err(OpenRegularError::Io(_)) => Err(REFUSED),
                    Err(_) => Err(NOT_REGULAR),
                }
            }
            Err(OpenRetainedError::Io(_)) => Err(REFUSED),
        }
    }
}
