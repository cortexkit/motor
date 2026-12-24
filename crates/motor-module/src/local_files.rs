//! The few places where files, folders and paths need other calls on Windows
//! than elsewhere. Each function promises the same on every system, so the code
//! that uses it needs no variants of its own.
use std::{
    borrow::Cow,
    ffi::OsStr,
    fs::{self, File, FileTimes, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// A path from Git's `-z` output. Git writes a path's own bytes on Unix, and
/// UTF-8 with `/` between folders on Windows. The path keeps the `/`, which
/// Windows accepts and which reads the same in messages on every system.
pub(crate) fn from_git(name: &[u8]) -> Cow<'_, Path> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Cow::Borrowed(Path::new(OsStr::from_bytes(name)))
    }
    #[cfg(windows)]
    match String::from_utf8_lossy(name) {
        Cow::Borrowed(name) => Cow::Borrowed(Path::new(name)),
        Cow::Owned(name) => Cow::Owned(PathBuf::from(name)),
    }
}

/// The name Git uses for a path inside a repository: the opposite of
/// [`from_git`]. `as_encoded_bytes` gives the bytes for Git's `-z` input.
pub(crate) fn to_git(path: &Path) -> Cow<'_, OsStr> {
    #[cfg(windows)]
    if path.as_os_str().as_encoded_bytes().contains(&b'\\') {
        return Cow::Owned(path.to_string_lossy().replace('\\', "/").into());
    }
    Cow::Borrowed(path.as_os_str())
}

/// The path with links resolved, as people and Git write it. On Windows
/// `fs::canonicalize` returns `\\?\C:\...`, which Git and many other programs
/// don't understand, so the plain `C:\...` form is used.
pub(crate) fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        fs::canonicalize(path)
    }
    #[cfg(windows)]
    {
        use cortexkit_paths::{IdentityError, ProjectRootId};
        ProjectRootId::from_path(path)
            .map(ProjectRootId::into_path_buf)
            .map_err(|error| match error {
                IdentityError::NonExistentPath { .. } => io::ErrorKind::NotFound.into(),
                IdentityError::CanonicalizePath { source, .. } => source,
            })
    }
}

/// Creates a file that only this user can read, from its first moment on. An
/// existing file, or a link in its place, is an error and stays as it is.
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_private_file(path)
    }
}

/// Makes sure that `path` is a folder only this user can enter: creates it, or
/// takes away what others may do in an existing one. A link is refused.
pub(crate) fn private_folder(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        match subc_os::create_private_directory_exclusive(path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        // Open without following a link, then set the mode through the folder's
        // handle, so that a link in its place cannot redirect the change.
        let folder = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        if folder.metadata()?.permissions().mode() & 0o777 != 0o700 {
            folder.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use subc_os::windows_acl::{create_private_dir, verify_private_dir};
        // Narrowing an existing folder rewrites the access lists of all files in
        // it, so do that only when it is needed.
        verify_private_dir(path).or_else(|_| create_private_dir(path))
    }
}

/// Sets when a file or folder was last changed, without following a link.
pub(crate) fn set_modified(path: &Path, time: SystemTime) -> io::Result<()> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.read(true).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_ATTRIBUTES,
        };
        // Windows opens a folder only with "backup semantics".
        options
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
        .open(path)?
        .set_times(FileTimes::new().set_modified(time))
}

/// Puts a finished, flushed file in the place of `to` in one step that survives
/// a power cut. Both must be in the same folder.
pub(crate) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    for delay in [5, 10, 20, 40, 80] {
        // A virus scanner or a search indexer can hold a new file open for a
        // moment, which refuses the move.
        match subc_os::durable_replace(from, to) {
            Err(error) if !error.renamed() => {
                tracing::debug!(%error, "retrying to replace a file");
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            result => return result.map_err(io::Error::from),
        }
    }
    subc_os::durable_replace(from, to).map_err(io::Error::from)
}

/// Creates an empty file whose name survives a power cut, and returns it open
/// for reading and for writing at its end. An existing file is an error.
///
/// On Unix a flush of the folder keeps the new name. Windows can't flush a
/// folder; it keeps a name that a write-through move gave to a flushed file.
pub(crate) fn create_durable(folder: &Path, name: &str) -> io::Result<File> {
    let path = folder.join(name);
    #[cfg(unix)]
    {
        let file = append_options().create_new(true).open(path)?;
        file.sync_all()?;
        sync_folder(folder)?;
        Ok(file)
    }
    #[cfg(windows)]
    {
        // A crash can leave this name behind. Only the process that holds the
        // store's lock creates files here, so nobody else is using it.
        let new = folder.join("new-file.tmp");
        match fs::remove_file(&new) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let file = append_options().create_new(true).open(&new)?;
        let result = file
            .sync_all()
            .and_then(|()| subc_os::durable_move_to_new_name(&new, &path));
        if let Err(error) = result {
            let _ = fs::remove_file(&new);
            return Err(error);
        }
        Ok(file)
    }
}

/// Whether an attempt to lock a file failed because another program holds the
/// lock. The standard library has a name for that error only on Unix.
pub(crate) fn is_locked(error: &io::Error) -> bool {
    error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// Opens an existing file for reading and for writing at its end.
pub(crate) fn open_to_append(path: &Path) -> io::Result<File> {
    #[allow(unused_mut)]
    let mut file = append_options().open(path)?;
    #[cfg(windows)]
    io::Seek::seek(&mut file, io::SeekFrom::End(0))?;
    Ok(file)
}

fn append_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.append(true);
    // A file opened for appending can't be shortened again on Windows, and the
    // journal has to take back a write that failed half-way. It has one writer,
    // so an ordinary position at the end does the same.
    #[cfg(windows)]
    options.write(true);
    options
}

/// Makes removals from a folder survive a power cut where the system can.
/// Windows can't flush a folder, so there a removed file may come back after a
/// power cut: the caller must be able to live with that.
pub(crate) fn sync_folder(folder: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(folder)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = folder;
        Ok(())
    }
}

/// Folders held open so that nobody can rename, delete or replace them, each
/// opened without following a link or junction. While they are held, a path
/// through them stays where it was checked.
///
/// Unix opens every step relative to the folder before it instead. The standard
/// library has no such calls for Windows.
#[cfg(windows)]
pub(crate) struct HeldFolders(Vec<File>);

#[cfg(windows)]
impl HeldFolders {
    /// Holds `folder` and every folder above it, up to the drive.
    pub(crate) fn new(folder: &Path) -> io::Result<Self> {
        let mut held = Self(Vec::new());
        let above: Vec<_> = folder.ancestors().filter(|p| p.is_absolute()).collect();
        for folder in above.into_iter().rev() {
            held.add(folder)?;
        }
        if held.0.is_empty() {
            return Err(io::Error::other("an absolute folder is needed"));
        }
        Ok(held)
    }

    /// Also holds `folder`, which must be inside the last one.
    pub(crate) fn add(&mut self, folder: &Path) -> io::Result<()> {
        self.0.push(open_folder(folder)?);
        Ok(())
    }

    pub(crate) fn last(&self) -> &File {
        self.0.last().expect("at least one folder is held")
    }
}

/// Opens a folder and refuses a link or junction anywhere in its path.
#[cfg(windows)]
pub(crate) fn open_folder(folder: &Path) -> io::Result<File> {
    use subc_os::OpenRegularError;
    subc_os::open_directory_nofollow_all(folder).map_err(|error| match error {
        OpenRegularError::Io(error) => error,
        OpenRegularError::Symlink => {
            io::Error::other(format!("{} is a link or junction", folder.display()))
        }
        OpenRegularError::NotRegularFile => io::ErrorKind::NotADirectory.into(),
    })
}

/// The same helpers for tests on every system.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn write_private(path: &Path, bytes: &[u8]) {
        io::Write::write_all(&mut create_private(path).unwrap(), bytes).unwrap();
    }

    /// Makes `link` lead to `target`, a file or folder. On Windows it is a
    /// junction, which needs no special rights but leads only to a folder, so
    /// there it leads to the folder of a target that is a file.
    pub(crate) fn link(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let target = if target.is_file() {
                target.parent().unwrap()
            } else {
                target
            };
            let made = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .args([link, target])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    /// Checks that only this user can read a file or enter a folder.
    pub(crate) fn assert_private(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = fs::metadata(path).unwrap();
            let expected = if metadata.is_dir() { 0o700 } else { 0o600 };
            assert_eq!(metadata.permissions().mode() & 0o777, expected);
        }
        #[cfg(windows)]
        if path.is_dir() {
            subc_os::windows_acl::verify_private_dir(path).unwrap();
        } else {
            subc_os::windows_acl::verify_owner_only(&File::open(path).unwrap()).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use std::io::{Read, Seek, Write};

    #[test]
    fn git_names_become_paths_and_the_same_names_again() {
        for name in ["a", "source/ä b/file.txt", ".cargo/config.toml"] {
            let path = from_git(name.as_bytes());
            assert_eq!(path.components().count(), name.split('/').count());
            assert_eq!(to_git(&path).as_encoded_bytes(), name.as_bytes());
        }
        // Built from parts, a path has the system's own separator.
        let built: PathBuf = ["target", "debug"].iter().collect();
        assert_eq!(&*to_git(&built), "target/debug");
        assert_eq!(built, from_git(b"target/debug"));
    }

    #[test]
    fn canonical_paths_are_spelled_as_other_programs_expect() {
        let scratch = ScratchDir::new("motor-canonical");
        let path = canonicalize(&*scratch).unwrap();
        assert!(path.is_absolute());
        assert!(!path.to_str().unwrap().starts_with(r"\\?\"));
        assert_eq!(
            fs::canonicalize(&path).unwrap(),
            fs::canonicalize(&*scratch).unwrap()
        );
        assert_eq!(
            canonicalize(scratch.join("missing")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn a_durable_file_is_new_and_can_take_back_a_failed_write() {
        let scratch = ScratchDir::new("motor-durable-file");
        let mut file = create_durable(&scratch, "journal").unwrap();
        file.write_all(b"one\n").unwrap();
        assert!(create_durable(&scratch, "journal").is_err());
        drop(file);

        let mut file = open_to_append(&scratch.join("journal")).unwrap();
        file.write_all(b"half").unwrap();
        file.set_len(4).unwrap();
        file.seek(io::SeekFrom::Start(4)).unwrap();
        file.write_all(b"two\n").unwrap();
        file.sync_all().unwrap();
        assert_eq!(
            fs::read_to_string(scratch.join("journal")).unwrap(),
            "one\ntwo\n"
        );
        assert_eq!(fs::read_dir(&*scratch).unwrap().count(), 1);
    }

    #[test]
    fn a_private_file_is_new_and_a_private_folder_is_narrowed() {
        let scratch = ScratchDir::new("motor-private");
        let folder = scratch.join("folder");
        fs::create_dir(&folder).unwrap();
        for _ in 0..2 {
            private_folder(&folder).unwrap();
        }
        let path = folder.join("secret");
        create_private(&path).unwrap().write_all(b"secret").unwrap();
        assert!(create_private(&path).is_err());
        let mut text = String::new();
        File::open(&path)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "secret");
        test_support::assert_private(&folder);
        test_support::assert_private(&path);

        let link = scratch.join("link");
        test_support::link(&folder, &link);
        assert!(private_folder(&link).is_err());
        assert!(create_private(&link).is_err());
    }

    #[test]
    fn the_time_of_a_file_and_of_a_folder_can_be_set() {
        let scratch = ScratchDir::new("motor-times");
        let file = scratch.join("file");
        fs::write(&file, "").unwrap();
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for path in [file.as_path(), &scratch] {
            set_modified(path, time).unwrap();
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), time);
        }
    }
}
