//! The bearer secret a caller needs to reattach to a job or to cancel it, kept
//! in a file only this user can read.
use crate::local_files;
use motor_protocol::Uuid;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

#[derive(Debug)]
pub struct SecretFile {
    pub(super) file: fs::File,
    pub(super) path: PathBuf,
    pub(super) is_default: bool,
}

impl SecretFile {
    pub fn create(path: &Path) -> std::io::Result<Self> {
        let file = local_files::create_private(path)?;
        Ok(Self {
            file,
            path: path.into(),
            is_default: false,
        })
    }

    /// The default file for `job_id` under `directory`, when one exists and is
    /// a regular file (a symlink is refused).
    pub fn open_default(directory: &Path, job_id: Uuid) -> Option<Self> {
        let path = default_secret_path(directory, job_id);
        let file = subc_os::open_regular_nofollow(&path).ok()?;
        Some(Self {
            file,
            path,
            is_default: true,
        })
    }

    /// Create the default file for `job_id` under `directory`.
    pub fn create_default(directory: &Path, job_id: Uuid) -> std::io::Result<Self> {
        let path = default_secret_path(directory, job_id);
        let file = local_files::create_private(&path)?;
        Ok(Self {
            file,
            path,
            is_default: true,
        })
    }

    pub(super) fn save(&mut self, secret: &str) -> std::io::Result<()> {
        writeln!(self.file, "{secret}")?;
        self.file.sync_all()
    }

    /// Write `secret` and flush it to disk.
    pub fn write(&mut self, secret: &str) -> std::io::Result<()> {
        self.save(secret)
    }
}

pub(super) const JOB_SECRET_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_SECRET_DIRECTORY: &str = "direct-secrets";

pub(super) fn default_secret_path(directory: &Path, job_id: Uuid) -> PathBuf {
    directory.join(job_id.to_string())
}

/// The module's data directory, named by the module id the daemon runs it under
/// (`SUBC_MODULE_ID`, as the module itself uses), so the CLI's secret files sit
/// beside the module's own data rather than under a legacy module name.
fn cli_module_data_dir() -> std::io::Result<PathBuf> {
    let module_id =
        std::env::var("SUBC_MODULE_ID").unwrap_or_else(|_| crate::module::DEFAULT_MODULE_ID.into());
    crate::module::module_data_dir(&module_id)
}

pub(super) fn prepare_default_secret_directory() -> std::io::Result<PathBuf> {
    let data_root = cli_module_data_dir()?;
    prepare_default_secret_directory_under(&data_root)
}

/// Create and check the default secret directory under `data_root`.
pub fn prepare_default_secret_directory_under(data_root: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(data_root)?;
    let directory = data_root.join(DEFAULT_SECRET_DIRECTORY);
    local_files::private_folder(&directory)?;
    sweep_default_secrets(&directory)?;
    Ok(directory)
}

pub(super) fn existing_default_secret_directory() -> std::io::Result<Option<PathBuf>> {
    let directory = cli_module_data_dir()?.join(DEFAULT_SECRET_DIRECTORY);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            local_files::private_folder(&directory)?;
            sweep_default_secrets(&directory)?;
            Ok(Some(directory))
        }
        Ok(_) => Err(std::io::Error::other(
            "default secret path is not a directory",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn sweep_default_secrets(directory: &Path) -> std::io::Result<()> {
    let now = SystemTime::now();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(job_id) = name.parse::<Uuid>() else {
            continue;
        };
        if job_id.to_string() != name {
            continue;
        }
        // Concurrent runs sweep the same directory, so another run can delete
        // an expired file between this listing and the stat or removal below.
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if is_being_removed(&error) => continue,
            Err(error) => return Err(error),
        };
        if metadata.file_type().is_file()
            && now
                .duration_since(metadata.modified()?)
                .is_ok_and(|age| age > JOB_SECRET_RETENTION)
        {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if is_being_removed(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// Whether another run has removed a file, or is about to. Windows keeps the name
/// of a removed file, and refuses all access, until the last program closes it.
fn is_being_removed(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    error.kind() == ErrorKind::NotFound
        || cfg!(windows) && error.kind() == ErrorKind::PermissionDenied
}
