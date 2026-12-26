mod binaries;
pub mod cache;
pub mod cgroup;
pub mod fs;
pub mod images;
pub mod job;
pub mod process;
pub mod server;
pub mod startup_check;
mod tenant_network;
// Public only because motor-host's test with a real guest calls `vmm::api`.
#[doc(hidden)]
pub mod vmm;

use crate::{config::Config, Error, Machine, Result};
use std::{
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

pub const BUILD_ROOT: &str = "/var/lib/motor-vm";
pub const SOCKET: &str = "/run/motor-vm-helper.sock";
pub struct LinuxMachine {
    config: Config,
    jobs: Arc<job::LinuxJobs>,
    cache_write_grants: crate::cache_write::Authority,
}
impl LinuxMachine {
    pub fn new(config: Config) -> Result<Self> {
        if unsafe { libc::geteuid() } != 0 {
            return Err(Error("motor-vm-helper must run as root".into()));
        }
        startup_check::check(&config)?;
        // No VMM or tool this process starts may inherit the root service's
        // supplementary groups. Do this before starting threads.
        if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let jail = Path::new(BUILD_ROOT).join("jail");
        if !jail.try_exists()? {
            std::fs::create_dir(&jail)?;
        }
        fs::trusted(&jail, &std::fs::symlink_metadata(&jail)?)?;
        let jobs = job::LinuxJobs::new(&config);
        if let Some(settings) = &config.job_vms {
            cgroup::prepare_job_slice(settings.memory_max_bytes)?;
        }
        let cache_write_grants = jobs.cache_write_grants.clone();
        Ok(Self {
            config,
            jobs: Arc::new(jobs),
            cache_write_grants,
        })
    }
}
impl Machine for LinuxMachine {
    fn cache_write_authority(&self) -> Option<crate::cache_write::Authority> {
        Some(self.cache_write_grants.clone())
    }
    fn reconcile(&mut self) -> Result<()> {
        // Network admission is not a prerequisite for serving cleanup and
        // status: an unusable uplink leaves the policy fenced, not the helper
        // stopped. Every other failure here is fatal.
        self.jobs.reconcile()?;
        job::network::install_at_startup(&self.config)?.serve_cleanup();
        Ok(())
    }
    fn images(&mut self, op: crate::images::Operation) -> Result<crate::Response> {
        // The Helper lock protects image operations. Removal keeps admission
        // from the reservation check through the durable fencing rename, so a
        // concurrent start cannot reserve a generation that is being removed.
        if matches!(op, crate::images::Operation::Remove(_)) {
            self.jobs.images(op)
        } else {
            images::handle(op)
        }
    }
    fn job_vms_configured(&self) -> bool {
        self.config.job_vms.is_some()
    }
    fn job_slice_memory_max_bytes(&self) -> Option<u64> {
        self.config
            .job_vms
            .as_ref()
            .map(|settings| settings.memory_max_bytes)
    }
    fn workspace_disk_max_bytes(&self) -> Option<u64> {
        self.config
            .job_vms
            .as_ref()
            .and_then(|settings| settings.workspace_disk_max_bytes)
    }
}
fn create_boundary(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    // The host user must not reach the API socket by pathname, even if the
    // jailer makes its nested root traversable. The VMM is chrooted while
    // still root and needs no access through this parent after dropping uid.
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}
fn raw_place(fd: i32) -> std::io::Result<()> {
    if unsafe { libc::write(fd, b"0".as_ptr().cast(), 1) } != 1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
fn wait_socket(path: &Path, timeout: Duration) -> Result<UnixStream> {
    let until = Instant::now() + timeout;
    loop {
        match UnixStream::connect(path) {
            Ok(s) => {
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))?;
                return Ok(s);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) && Instant::now() < until =>
            {
                std::thread::park_timeout(Duration::from_millis(10))
            }
            Err(e) => return Err(e.into()),
        }
    }
}
fn unescape_mount(s: &str) -> PathBuf {
    PathBuf::from(
        s.replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\"),
    )
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "linux-root-tests"))]
pub(crate) mod root_test_support {
    use super::fs;
    use std::{
        fs::File,
        path::{Path, PathBuf},
        process::Command,
    };

    /// A disposable reflink-capable store even when the shared scratch is ext4.
    pub(crate) struct ReflinkStore(pub PathBuf);
    impl ReflinkStore {
        pub(crate) fn new(scratch: &Path) -> Self {
            let image = scratch.join("image-store.xfs");
            File::create(&image)
                .unwrap()
                .set_len(512 * 1024 * 1024)
                .unwrap();
            assert!(Command::new("/usr/sbin/mkfs.xfs")
                .args(["-q", "-f", "-m", "reflink=1"])
                .arg(&image)
                .status()
                .unwrap()
                .success());
            let mount = scratch.join("image-store");
            std::fs::create_dir(&mount).unwrap();
            assert!(Command::new("/usr/bin/mount")
                .args(["-o", "loop,nodev,nosuid,noexec"])
                .arg(&image)
                .arg(&mount)
                .status()
                .unwrap()
                .success());
            Self(mount)
        }
    }
    impl Drop for ReflinkStore {
        fn drop(&mut self) {
            fs::unmount(&self.0).expect("unmount disposable XFS store");
        }
    }
}
