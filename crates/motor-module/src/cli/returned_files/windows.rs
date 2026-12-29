use crate::local_files::{self, open_folder, HeldFolders};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Component, Path},
};
use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE, MOVEFILE_WRITE_THROUGH,
};

/// A file for data that is still arriving. Windows deletes it when it is closed,
/// also when this process dies.
pub(super) fn stage(_: &Path) -> io::Result<File> {
    // Unlike on Unix the file keeps a name while it is open, and nobody else can
    // read it. In the checkout it would make another build's snapshot fail.
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .attributes(FILE_ATTRIBUTE_TEMPORARY)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(
            std::env::temp_dir().join(format!("ck-motor-stage-{}", motor_protocol::Uuid::now_v7())),
        )
}

/// The file at `relative` below `root`, or nothing if there is none. Like
/// [`install`] it follows no link.
pub(super) fn open(root: &Path, relative: &Path) -> io::Result<Option<File>> {
    for component in relative.components() {
        check_name(component.as_os_str())?;
    }
    let opened = (|| {
        let mut held = HeldFolders::new(root)?;
        let mut folder = root.to_path_buf();
        for component in relative.parent().unwrap().components() {
            if let Component::Normal(component) = component {
                folder.push(component);
                held.add(&folder)?;
            }
        }
        let path = root.join(relative);
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(io::Error::other(super::NOT_REGULAR));
        }
        File::open(path)
    })();
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Windows has no executable bit that could differ.
pub(super) fn has_mode(_: &fs::Metadata, _reported: Option<u32>) -> bool {
    true
}

/// Puts `data` at `relative` below `root` in one step, and creates missing
/// folders. Nothing outside `root` is touched, whatever happens to the folders
/// meanwhile. Windows has no executable bit to set, and a new file takes its
/// folder's access rules. With `create_only`, publication fails if the name
/// is already in use.
pub(super) fn install(
    root: &Path,
    relative: &Path,
    data: &mut dyn io::Read,
    _reported_mode: Option<u32>,
    create_only: bool,
) -> io::Result<()> {
    for component in relative.components() {
        check_name(component.as_os_str())?;
    }
    let mut held = HeldFolders::new(root)?;
    let mut folder = root.to_path_buf();
    for component in relative.parent().unwrap().components() {
        let Component::Normal(component) = component else {
            continue;
        };
        folder.push(component);
        match held.add(&folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Created relative to the open folder above, not by its path.
                match subc_os::create_directory_nofollow_at(held.last(), component) {
                    Err(error) => {
                        let error = io::Error::from(error);
                        if error.kind() != io::ErrorKind::AlreadyExists {
                            return Err(error);
                        }
                    }
                    Ok(created) => drop(created),
                }
                held.add(&folder)?;
            }
            result => result?,
        }
    }
    // Holding a folder keeps its name, but an empty folder could still be turned
    // into a junction. This file, which only we can delete, keeps it from being
    // empty. The second look finds a change made before the file was there.
    let _anchor = subc_os::RetainedTempFile::create_for_publish(held.last())?;
    open_folder(&folder)?;

    let destination = root.join(relative);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if !metadata.is_file() => return Err(io::Error::other(super::NOT_REGULAR)),
        Ok(_) if create_only => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let temporary = folder.join(format!(
        ".ck-motor-return-{}",
        motor_protocol::Uuid::now_v7()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = io::copy(data, &mut file).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|()| {
        if create_only {
            let from: Vec<_> = temporary.as_os_str().encode_wide().chain([0]).collect();
            let to: Vec<_> = destination.as_os_str().encode_wide().chain([0]).collect();
            // Without MOVEFILE_REPLACE_EXISTING, a name created during the copy stays put.
            if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        } else {
            // The move replaces the name itself, never the target of a link at it.
            local_files::replace(&temporary, &destination)
        }
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Windows reads `a:b` as a second stream inside the file `a`, and drops a dot
/// or a space at the end of a name. Both would write to another file.
fn check_name(name: &OsStr) -> io::Result<()> {
    let bytes = name.as_encoded_bytes();
    if bytes.contains(&b':') || matches!(bytes.last(), Some(b'.' | b' ')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows cannot store a file under this name",
        ));
    }
    Ok(())
}
