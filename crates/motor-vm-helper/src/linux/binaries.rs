//! The one Firecracker and jailer that job VMs run. The preflight, the service
//! start and every VM start resolve them here, so none of them can vouch for
//! other files than the ones that are launched.
use super::fs;
use crate::{config::Config, Error, Result};
use std::{
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
};

/// How a job VM's jailer handles cgroups depends on this exact release.
const VERSION: &str = "1.17.0";
/// Where the installer puts the release. Every installer so far has written
/// this directory into the helper's config.
const DIRECTORY: &str = "/usr/local/lib/firecracker/1.17.0";
const NAMES: [&str; 2] = ["jailer", "firecracker"];

/// Changes whenever a file is replaced, written or given other permissions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileIdentity {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    fn of(file: &File) -> Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            bytes: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }
}

/// The identities of both files.
pub(super) type Pair = [FileIdentity; 2];

pub(super) struct VmBinaries {
    directory: PathBuf,
    /// The files that last reported the right version. Held only to read or
    /// replace it, never while a program runs.
    verified: Mutex<Option<Pair>>,
}

impl VmBinaries {
    pub(super) fn pinned() -> Self {
        Self {
            directory: DIRECTORY.into(),
            verified: Mutex::new(None),
        }
    }

    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }

    /// The config still has to name both programs, but cannot choose others.
    pub(super) fn require_configured(&self, config: &Config) -> Result<()> {
        for (name, configured) in NAMES.into_iter().zip([&config.jailer, &config.firecracker]) {
            let pinned = self.directory.join(name);
            if *configured != pinned {
                return Err(Error(format!(
                    "helper config names {} as {name}, but job VMs run only {}; install Firecracker {VERSION} there and set \"{name}\" to that path",
                    configured.display(),
                    pinned.display()
                )));
            }
        }
        Ok(())
    }

    /// Both files, provided that only root can have written them.
    pub(super) fn trusted(&self) -> Result<Pair> {
        let [jailer, firecracker] = NAMES;
        let identity =
            |name: &str| FileIdentity::of(&fs::trusted_file(&self.directory.join(name))?);
        Ok([identity(jailer)?, identity(firecracker)?])
    }

    /// Proves the version of both files, by running them unless these very
    /// files have passed before. Do not call this while holding a lock.
    pub(super) fn verify(&self) -> Result<Pair> {
        self.verify_with(|| self.trusted(), || self.run_versions())
    }

    fn verify_with(
        &self,
        files: impl Fn() -> Result<Pair>,
        run_versions: impl FnOnce() -> Result<()>,
    ) -> Result<Pair> {
        let pair = files()?;
        if self.verified.lock().unwrap().as_ref() == Some(&pair) {
            return Ok(pair);
        }
        run_versions()?;
        if files()? != pair {
            return Err(changed());
        }
        *self.verified.lock().unwrap() = Some(pair.clone());
        Ok(pair)
    }

    /// Refuses files other than the ones `verify` has proved.
    pub(super) fn require_unchanged(&self, verified: &Pair) -> Result<()> {
        if self.trusted()? == *verified {
            Ok(())
        } else {
            Err(changed())
        }
    }

    fn run_versions(&self) -> Result<()> {
        for name in NAMES {
            let output = Command::new(self.directory.join(name))
                .arg("--version")
                .output()?;
            if !output.status.success()
                || !String::from_utf8_lossy(&output.stdout).contains(VERSION)
            {
                return Err(Error(format!(
                    "job VMs require Firecracker and jailer {VERSION}"
                )));
            }
        }
        Ok(())
    }
}

fn changed() -> Error {
    Error("Firecracker or its jailer was replaced during the version check; try again".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn config() -> Config {
        serde_json::from_str(include_str!("../../fixtures/helper.json")).unwrap()
    }

    #[test]
    fn preflight_accepts_only_the_installed_pair_and_names_the_wrong_field() {
        let installed = config();
        VmBinaries::pinned().require_configured(&installed).unwrap();
        for (name, path) in [
            ("jailer", "/usr/local/libexec/jailer"),
            ("jailer", "/usr/local/lib/firecracker/1.18.0/jailer"),
            ("firecracker", "/usr/local/bin/firecracker-1.17.0"),
            ("firecracker", "/usr/bin/firecracker"),
        ] {
            let mut config = installed.clone();
            if name == "jailer" {
                config.jailer = path.into();
            } else {
                config.firecracker = path.into();
            }
            // The operator's preflight and the service start both call this.
            let error = crate::linux::startup_check::check(&config).unwrap_err().0;
            assert!(error.contains(path), "{error}");
            assert!(error.contains(&format!("{DIRECTORY}/{name}")), "{error}");
            assert!(error.contains(&format!("set \"{name}\"")), "{error}");
        }
    }

    #[test]
    fn versions_are_read_again_only_after_a_file_changed() {
        let scratch = cortexkit_test_support::ScratchDir::new("vm-binaries");
        let path = |name: &str| scratch.join(name);
        for name in NAMES {
            std::fs::write(path(name), "one").unwrap();
        }
        let binaries = VmBinaries::pinned();
        // Real files of the test's own user; ownership is `trusted`'s part.
        let files = || -> Result<Pair> {
            let identity = |name: &str| FileIdentity::of(&File::open(path(name))?);
            Ok([identity(NAMES[0])?, identity(NAMES[1])?])
        };
        let runs = Cell::new(0);
        let verify = || {
            binaries.verify_with(files, || {
                runs.set(runs.get() + 1);
                Ok(())
            })
        };
        let first = verify().unwrap();
        assert_eq!(verify().unwrap(), first);
        assert_eq!(runs.get(), 1);
        std::fs::write(path("jailer"), "another").unwrap();
        assert_ne!(verify().unwrap(), first);
        assert_eq!(runs.get(), 2);
        // A failed run and a file replaced during the run are not remembered.
        std::fs::write(path("firecracker"), "newer still").unwrap();
        assert!(binaries
            .verify_with(files, || Err(Error("1.16.0".into())))
            .is_err());
        assert!(binaries
            .verify_with(files, || {
                std::fs::write(path("firecracker"), "replaced while running").unwrap();
                Ok(())
            })
            .is_err());
        verify().unwrap();
        assert_eq!(runs.get(), 3);
    }
}
