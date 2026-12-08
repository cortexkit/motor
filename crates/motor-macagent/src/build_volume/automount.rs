use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const KEY: &str = "AutomountDisksWithoutUserLogin";
const STAGED_PLIST: &str = "autodiskmount.plist";

#[cfg(target_os = "macos")]
pub(super) fn ensure(plutil: impl FnMut(&[&OsStr]) -> io::Result<Vec<u8>>) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let path = Path::new("/Library/Preferences/SystemConfiguration/autodiskmount.plist");
    if let Some(scratch) = prepare(path, plutil)? {
        let staged = scratch.path().join(STAGED_PLIST);
        let file = fs::File::options().write(true).open(&staged)?;
        super::check(unsafe { libc::fchown(file.as_raw_fd(), 0, 0) })?;
        file.set_permissions(Permissions::from_mode(0o644))?;
        file.sync_all()?;
        fs::rename(staged, path)?;
    }
    Ok(())
}

fn prepare(
    path: &Path,
    mut plutil: impl FnMut(&[&OsStr]) -> io::Result<Vec<u8>>,
) -> io::Result<Option<tempfile::TempDir>> {
    let exists = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => true,
        Ok(_) => {
            return Err(super::invalid(
                "autodiskmount preferences are not a regular file",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if exists
        && plutil(&[
            "-extract".as_ref(),
            KEY.as_ref(),
            "raw".as_ref(),
            "-expect".as_ref(),
            "bool".as_ref(),
            "-o".as_ref(),
            "-".as_ref(),
            path.as_os_str(),
        ])
        .is_ok_and(|value| matches!(value.as_slice(), b"true" | b"true\n"))
    {
        return Ok(None);
    }

    // Let plutil edit a private copy on the same filesystem so Disk Arbitration
    // cannot read a partial update, even if plutil or the final rename fails.
    let parent = path
        .parent()
        .ok_or_else(|| super::invalid("autodiskmount preference has no parent"))?;
    let scratch = tempfile::Builder::new()
        .prefix(".autodiskmount-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let staged = scratch.path().join(STAGED_PLIST);
    let staged = staged.as_os_str();
    if exists {
        fs::copy(path, staged)?;
    } else {
        plutil(&[OsStr::new("-create"), OsStr::new("xml1"), staged])?;
    }
    plutil(&[
        "-replace".as_ref(),
        KEY.as_ref(),
        "-bool".as_ref(),
        "true".as_ref(),
        staged,
    ])?;
    Ok(Some(scratch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir_in(cortexkit_test_support::scratch_root()).unwrap()
    }

    fn check_extract(args: &[&OsStr], path: &Path) {
        assert_eq!(
            args[..7],
            ["-extract", KEY, "raw", "-expect", "bool", "-o", "-"]
        );
        assert_eq!(args[7..], [path.as_os_str()]);
    }

    fn check_replace<'a>(args: &[&'a OsStr]) -> &'a Path {
        assert_eq!(args[..4], ["-replace", KEY, "-bool", "true"]);
        assert_eq!(args.len(), 5);
        Path::new(args[4])
    }

    #[test]
    fn creates_a_plist_when_missing() {
        let scratch = scratch();
        let path = scratch.path().join(STAGED_PLIST);
        let staged = prepare(&path, |args| {
            if args[0] == "-create" {
                assert_eq!(args[..2], ["-create", "xml1"]);
                assert_eq!(args.len(), 3);
                fs::write(args[2], b"empty plist")?;
            } else {
                let staged = check_replace(args);
                assert_eq!(fs::read(staged)?, b"empty plist");
                fs::write(staged, b"enabled plist")?;
            }
            Ok(Vec::new())
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            fs::read(staged.path().join(STAGED_PLIST)).unwrap(),
            b"enabled plist"
        );
        assert!(!path.exists());
    }

    #[test]
    fn merges_the_setting_on_a_copy_with_other_keys() {
        let scratch = scratch();
        let path = scratch.path().join(STAGED_PLIST);
        fs::write(&path, b"plist with other keys").unwrap();
        let staged = prepare(&path, |args| {
            if args[0] == "-extract" {
                check_extract(args, &path);
                return Err(io::Error::other("no such key"));
            }
            let staged = check_replace(args);
            assert_ne!(staged, path);
            assert_eq!(fs::read(staged)?, b"plist with other keys");
            fs::write(staged, b"enabled plist with other keys")?;
            Ok(Vec::new())
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            fs::read(staged.path().join(STAGED_PLIST)).unwrap(),
            b"enabled plist with other keys"
        );
        assert_eq!(fs::read(&path).unwrap(), b"plist with other keys");
    }

    #[test]
    fn skips_writing_when_already_true() {
        let scratch = scratch();
        let path = scratch.path().join(STAGED_PLIST);
        fs::write(&path, b"enabled plist").unwrap();
        let staged = prepare(&path, |args| {
            check_extract(args, &path);
            Ok(b"true\n".to_vec())
        })
        .unwrap();
        assert!(staged.is_none());
        assert_eq!(fs::read(&path).unwrap(), b"enabled plist");
    }

    #[test]
    fn leaves_the_live_plist_untouched_when_plutil_fails() {
        let scratch = scratch();
        let path = scratch.path().join(STAGED_PLIST);
        fs::write(&path, b"disabled plist").unwrap();
        let error = prepare(&path, |args| {
            if args[0] == "-extract" {
                check_extract(args, &path);
                return Ok(b"false\n".to_vec());
            }
            let staged = check_replace(args);
            fs::write(staged, b"partial output")?;
            Err(io::Error::other("plutil failed"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "plutil failed");
        assert_eq!(fs::read(&path).unwrap(), b"disabled plist");
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
    }
}
