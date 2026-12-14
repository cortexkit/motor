use super::*;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    time::UNIX_EPOCH,
};

fn extension() -> &'static str {
    if cfg!(windows) {
        "vhdx"
    } else {
        "qcow2"
    }
}

pub(crate) struct CacheDisks {
    root: PathBuf,
    locks: PathBuf,
    baseline: String,
    toolchain: String,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Usage {
    last_used_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_key_hash: Option<String>,
}
impl From<u64> for Usage {
    fn from(last_used_ms: u64) -> Self {
        Self {
            last_used_ms,
            workspace_key_hash: None,
        }
    }
}
impl Usage {
    #[cfg(windows)]
    pub(super) fn completed(config: &Config, id: Uuid) -> Self {
        Self {
            last_used_ms: (config.clock)(),
            workspace_key_hash: config.job_workspace_key(id),
        }
    }
}
pub(crate) struct CacheCandidate {
    pub path: PathBuf,
    pub last_used_ms: u64,
}

#[derive(Deserialize)]
pub(crate) struct DiskUsage {
    #[serde(alias = "actual-size")]
    allocated_bytes: u64,
    #[serde(alias = "virtual-size")]
    virtual_bytes: u64,
}

impl CacheDisks {
    pub(crate) fn new(vm: &VmConfig) -> Self {
        Self {
            root: vm.layout_root.join("vm/caches"),
            locks: vm.layout_root.join("vm/cache-locks"),
            baseline: vm.baseline.clone(),
            toolchain: vm.toolchain_version.clone(),
        }
    }
    pub(crate) fn key(&self, workspace: &str) -> String {
        format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(workspace, &self.baseline, &self.toolchain))
                    .expect("cache key serializes")
            )
        )
    }
    pub(crate) fn disk(&self, workspace: &str) -> PathBuf {
        self.root
            .join(format!("{}.{}", self.key(workspace), extension()))
    }
    pub(crate) fn marker(&self, disk: &Path) -> PathBuf {
        disk.with_extension("attached")
    }
    fn usage(&self, disk: &Path) -> PathBuf {
        disk.with_extension("json")
    }
    pub(super) fn source_mtimes(&self, workspace: &str) -> PathBuf {
        self.disk(workspace).with_extension("source-mtimes.json")
    }
    fn valid_disk(&self, path: &Path) -> bool {
        path.parent() == Some(self.root.as_path())
            && path.extension().is_some_and(|s| s == extension())
            && path.file_stem().is_some_and(|s| {
                s.len() == 64 && s.to_string_lossy().bytes().all(|b| b.is_ascii_hexdigit())
            })
    }
    fn real_root(&self) -> io::Result<()> {
        for path in [self.root.parent().expect("cache root parent"), &self.root] {
            if !fs::symlink_metadata(path)
                .map_err(|error| super::vm::path_error("stat cache root", path, error))?
                .is_dir()
            {
                return Err(invalid("Windows cache root is not a real directory"));
            }
        }
        Ok(())
    }
    pub(crate) fn lock(&self, disk: &Path) -> io::Result<File> {
        if !self.valid_disk(disk) {
            return Err(invalid("invalid Windows cache disk name"));
        }
        self.real_root()?;
        fs::create_dir_all(&self.locks).map_err(|error| {
            super::vm::path_error("create cache lock directory", &self.locks, error)
        })?;
        if !fs::symlink_metadata(&self.locks)
            .map_err(|error| {
                super::vm::path_error("stat cache lock directory", &self.locks, error)
            })?
            .is_dir()
        {
            return Err(invalid("Windows cache lock root is a symlink"));
        }
        #[cfg(unix)]
        fs::set_permissions(&self.locks, fs::Permissions::from_mode(0o700)).map_err(|error| {
            super::vm::path_error("chmod cache lock directory", &self.locks, error)
        })?;
        let path = self.locks.join(disk.file_stem().unwrap());
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let lock = options
            .open(&path)
            .map_err(|error| super::vm::path_error("open cache lock", &path, error))?;
        lock.lock_exclusive()
            .map_err(|error| super::vm::path_error("lock cache disk", &path, error))?;
        Ok(lock)
    }
    // The caller must hold lock(disk) across rechecking ownership and eviction.
    pub(crate) fn attached(&self, disk: &Path) -> io::Result<bool> {
        let path = self.marker(disk);
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(super::vm::path_error("stat cache attachment", &path, e)),
        }
    }
    pub(crate) fn last_used(&self, disk: &Path) -> io::Result<u64> {
        let usage = self.usage(disk);
        match fs::symlink_metadata(&usage) {
            Ok(m) if m.is_file() => Ok(read_json::<Usage>(&usage)?.last_used_ms),
            Ok(_) => Err(invalid("Windows cache usage is not a regular file")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(fs::symlink_metadata(disk)?
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                as u64),
            Err(e) => Err(e),
        }
    }
    /// Persist attachment before starting a VM. A crash at any subsequent phase
    /// leaves the marker in place, forcing startup to discard the disk.
    #[allow(dead_code)]
    pub(crate) fn attach(&self, workspace: &str, now: u64) -> io::Result<PathBuf> {
        let disk = self.disk(workspace);
        let _lock = self.lock(&disk)?;
        if self.attached(&disk)? {
            return Err(invalid("Windows cache disk is still attached"));
        }
        if !fs::symlink_metadata(&disk)
            .map_err(|error| super::vm::path_error("stat cache disk", &disk, error))?
            .is_file()
        {
            return Err(invalid("Windows cache disk is not a regular file"));
        }
        atomic_json(&self.usage(&disk), &Usage::from(now)).map_err(|error| {
            super::vm::path_error("write cache usage", &self.usage(&disk), error)
        })?;
        let marker_path = self.marker(&disk);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let marker = options.open(&marker_path).map_err(|error| {
            super::vm::path_error("create cache attachment", &marker_path, error)
        })?;
        marker
            .sync_all()
            .map_err(|error| super::vm::path_error("sync cache attachment", &marker_path, error))?;
        self.sync_root()?;
        Ok(disk)
    }
    pub(crate) fn reported_usage(
        &self,
        workspace: &str,
        report: io::Result<std::process::Output>,
    ) -> Option<DiskUsage> {
        let usage = report.and_then(|output| {
            if !output.status.success() {
                return Err(invalid(String::from_utf8_lossy(&output.stderr)));
            }
            // Windows PowerShell 5.1 can prefix redirected UTF-8 with a byte order mark.
            let json = output
                .stdout
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&output.stdout);
            serde_json::from_slice(json).map_err(invalid)
        });
        match usage {
            Ok(usage) => Some(usage),
            Err(error) => {
                tracing::warn!(cache_key = %self.key(workspace), %error, "Windows cache size unavailable; keeping clean cache");
                None
            }
        }
    }

    /// Reuse requires a known outcome, clean agent dismount after command stop,
    /// and normal VM unit exit. A disk at least 90% allocated also starts cold.
    #[allow(dead_code)]
    pub(crate) fn complete(
        &self,
        workspace: &str,
        usage_record: impl Into<Usage>,
        known_outcome: bool,
        clean_dismount: bool,
        normal_exit: bool,
        usage: Option<DiskUsage>,
    ) -> io::Result<()> {
        let disk = self.disk(workspace);
        let _lock = self.lock(&disk)?;
        let nearly_full = usage.is_some_and(|usage| {
            let nearly_full = usage.virtual_bytes > 0
                && u128::from(usage.allocated_bytes) * 10 >= u128::from(usage.virtual_bytes) * 9;
            if nearly_full {
                tracing::warn!(cache_key = %self.key(workspace), allocated_bytes = usage.allocated_bytes, virtual_bytes = usage.virtual_bytes, "discarding nearly full Windows cache disk");
            }
            nearly_full
        });
        if known_outcome && clean_dismount && normal_exit && !nearly_full {
            if !self.attached(&disk)? {
                return Err(invalid("Windows cache completion lacks attachment marker"));
            }
            let usage = usage_record.into();
            atomic_json(&self.usage(&disk), &usage).map_err(|error| {
                super::vm::path_error("write cache usage", &self.usage(&disk), error)
            })?;
            // Both VM backends call completion only after proving the VM stopped.
            super::source_mtimes::ended(
                super::source_mtimes::Store::File(&disk),
                &self.source_mtimes(workspace),
                usage.last_used_ms,
            )?;
            let marker = self.marker(&disk);
            fs::remove_file(&marker).map_err(|error| {
                super::vm::path_error("remove cache attachment", &marker, error)
            })?;
            self.sync_root()
        } else {
            self.remove(&disk)
        }
    }
    pub(crate) fn remove(&self, disk: &Path) -> io::Result<()> {
        if !self.valid_disk(disk) {
            return Err(invalid("invalid Windows cache disk name"));
        }
        // Delete the disk before its marker: a crash must never make a dirty
        // disk appear reusable. Unlinking a sidecar never follows a symlink.
        for path in [
            disk.to_path_buf(),
            self.usage(disk),
            self.marker(disk),
            disk.with_extension("source-mtimes.json"),
        ] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(super::vm::path_error("remove cache file", &path, e)),
            }
        }
        self.sync_root()
    }
    fn sync_root(&self) -> io::Result<()> {
        crate::filesystem::sync_directory(&self.root)
            .map_err(|error| super::vm::path_error("sync cache directory", &self.root, error))
    }
    pub(crate) fn reconcile(&self) -> io::Result<()> {
        self.real_root()?;
        #[cfg(windows)]
        {
            // A power loss can reorder NTFS directory metadata. Native startup
            // stops all owned VMs first, then discards every previous cache,
            // including a disk whose attachment marker was never persisted.
            let disks = fs::read_dir(&self.root)?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<io::Result<Vec<_>>>()?;
            for disk in disks.into_iter().filter(|path| self.valid_disk(path)) {
                let _lock = self.lock(&disk)?;
                self.remove(&disk)?;
            }
        }
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.extension().is_some_and(|s| s == "attached") {
                let disk = path.with_extension(extension());
                let _lock = self.lock(&disk)?;
                self.remove(&disk)?;
            }
        }
        Ok(())
    }
    pub(crate) fn candidates(
        &self,
        protected: &BTreeSet<PathBuf>,
        device: u64,
    ) -> io::Result<Vec<CacheCandidate>> {
        self.real_root()?;
        if crate::filesystem::device(&self.root)? != device {
            return Err(invalid("Windows cache cleanup cannot cross a mount"));
        }
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            if self.valid_disk(&path)
                && metadata.is_file()
                && crate::filesystem::device(&path)? == device
                && !protected.contains(&path)
                && !self.attached(&path)?
            {
                candidates.push(CacheCandidate {
                    last_used_ms: self.last_used(&path)?,
                    path,
                });
            }
        }
        Ok(candidates)
    }

    pub(crate) fn warm_disks(&self) -> io::Result<Vec<(u64, String)>> {
        self.real_root()?;
        let mut warm = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if !self.valid_disk(&path)
                || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
                || !matches!(self.attached(&path), Ok(false))
            {
                continue;
            }
            let note = self.usage(&path);
            if fs::symlink_metadata(&note).is_ok_and(|metadata| metadata.is_file()) {
                if let Ok(Usage {
                    last_used_ms,
                    workspace_key_hash: Some(hash),
                }) = read_json(&note)
                {
                    warm.push((last_used_ms, hash));
                }
            }
        }
        Ok(warm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clean_kept_cache_disk_advertises_its_workspace_key() {
        let scratch = cortexkit_test_support::ScratchDir::new("windows-cache-affinity");
        let caches = CacheDisks {
            root: scratch.join("vm/caches"),
            locks: scratch.join("vm/locks"),
            baseline: "baseline".into(),
            toolchain: "toolchain".into(),
        };
        fs::create_dir_all(&caches.root).unwrap();
        let usage = || Usage {
            last_used_ms: 20,
            workspace_key_hash: Some("broker-affinity-key".into()),
        };
        for (workspace, clean) in [("kept", true), ("discarded", false)] {
            fs::write(caches.disk(workspace), b"fixture disk").unwrap();
            caches.attach(workspace, 10).unwrap();
            caches
                .complete(workspace, usage(), true, clean, true, None)
                .unwrap();
        }
        assert_eq!(
            caches.warm_disks().unwrap(),
            vec![(20, "broker-affinity-key".into())]
        );
        caches.attach("kept", 30).unwrap();
        assert!(caches.warm_disks().unwrap().is_empty());
        caches
            .complete("kept", 40u64, true, true, true, None)
            .unwrap();
        assert!(caches.disk("kept").is_file());
        assert!(caches.warm_disks().unwrap().is_empty());
    }
}
