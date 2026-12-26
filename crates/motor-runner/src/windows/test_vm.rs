//! A portable stand-in for the Hyper-V VM, so the agent session, preparation,
//! cache and cleanup rules run in tests on any Unix machine. It takes ownership
//! in the same order as `hyperv.rs`: staging folder, attached cache, VM.
use super::*;
use std::{
    os::unix::{net::UnixStream, process::ExitStatusExt},
    process::{ExitStatus, Output},
    sync::Arc,
};

/// What a cache disk holds when a VM boots without a kept one.
pub(crate) const NEW_CACHE: &[u8] = b"new cache disk";

pub(crate) trait UnitChild: Send {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    fn stop(&mut self) -> io::Result<()>;
    fn agent_stream(&mut self) -> Option<UnixStream> {
        None
    }
}
struct NotBooted;
impl UnitChild for NotBooted {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Ok(None)
    }
    fn stop(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Starts the fake guest that must echo this boot nonce.
pub(crate) type VmHook = Arc<dyn Fn(&str) -> io::Result<Box<dyn UnitChild>> + Send + Sync>;
/// Prepares a staging folder from the `prepare.json` file at this path.
pub(crate) type PrepareHook = Arc<dyn Fn(&Path) -> io::Result<()> + Send + Sync>;
/// Reports a cache disk's size as the Hyper-V control script does.
pub(crate) type UsageHook = Arc<dyn Fn() -> io::Result<Output> + Send + Sync>;

pub(crate) fn path_error(operation: &str, path: &Path, error: io::Error) -> io::Error {
    super::prep::error_at_path(operation, path, error)
}

pub(crate) struct Resources {
    pub(super) bun_lease: Option<super::bun::Lease>,
    config: Config,
    pub(super) id: Uuid,
    pub(super) staging: PathBuf,
    pub(super) child: Box<dyn UnitChild>,
    workspace: String,
    attached: bool,
    cleaned: bool,
    cleanup_attempted: bool,
    cleanup_on_drop: bool,
    /// Only tests about the slot take it. The others start a job while an
    /// earlier job's worker thread may still be ending.
    _slot: Option<super::slot::Slot>,
}

impl Resources {
    pub(super) fn prepare(
        config: &Config,
        staging: PathBuf,
        id: Uuid,
        workspace: &str,
    ) -> io::Result<Self> {
        crate::setup_control::check()?;
        let slot = config
            .windows_native_slot
            .then(|| super::slot::Slot::acquire(config, id))
            .transpose()?;
        fs::create_dir(&staging)?;
        Ok(Self {
            config: config.clone(),
            id,
            staging,
            child: Box::new(NotBooted),
            workspace: workspace.into(),
            attached: false,
            cleaned: false,
            cleanup_attempted: false,
            cleanup_on_drop: true,
            bun_lease: None,
            _slot: slot,
        })
    }
    pub(super) fn agent_path(&self) -> PathBuf {
        PathBuf::from(format!("agent:{}", self.id))
    }
    pub(super) fn boot(&mut self, config: &Config, nonce: &str) -> io::Result<()> {
        crate::setup_control::check()?;
        let caches = config.windows.as_ref().unwrap().caches();
        let disk = caches.disk(&self.workspace);
        if !disk.exists() {
            fs::write(&disk, NEW_CACHE)?;
        }
        caches.attach(&self.workspace, (config.clock)())?;
        self.attached = true;
        let boot = config.windows_vm.as_ref().expect("a test supplies the VM");
        self.child = boot(nonce)?;
        Ok(())
    }
    pub(super) fn record_cache_timings(&self, timings: motor_winagent::CacheTimings) {
        self.config
            .windows_runtime
            .cache_timings
            .lock()
            .unwrap()
            .insert(self.id, timings);
    }
    fn cleanup(&mut self, known: bool) -> io::Result<()> {
        crate::setup_control::cleanup(|| self.cleanup_inner(known))
    }
    fn cleanup_inner(&mut self, known: bool) -> io::Result<()> {
        if self.cleaned {
            return Ok(());
        }
        self.cleanup_attempted = true;
        self.child.stop()?;
        self.child = Box::new(NotBooted);
        self.bun_lease = None;
        if self.attached {
            let caches = self.config.windows.as_ref().unwrap().caches();
            let usage = known
                .then(|| {
                    let report = match &self.config.windows_cache_usage {
                        Some(report) => report(),
                        None => Ok(Output {
                            status: ExitStatus::from_raw(0),
                            stdout: br#"{"allocated_bytes":20,"virtual_bytes":100}"#.to_vec(),
                            stderr: Vec::new(),
                        }),
                    };
                    caches.reported_usage(&self.workspace, report)
                })
                .flatten();
            caches.complete(
                &self.workspace,
                (self.config.clock)(),
                known,
                known,
                known,
                usage,
            )?;
            self.attached = false;
        }
        match fs::remove_dir_all(&self.staging) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.cleaned = true;
        Ok(())
    }
    pub(super) fn finalize(&mut self) -> io::Result<()> {
        self.finish(false)
    }
    pub(super) fn finalize_known(&mut self) -> io::Result<()> {
        self.finish(true)
    }
    fn finish(&mut self, known: bool) -> io::Result<()> {
        let result = self.cleanup(known);
        if let Err(error) = &result {
            self.config.windows_runtime.cleanup_failed(self.id, error);
        }
        result
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        if !self.cleanup_on_drop || self.cleaned {
            return;
        }
        if !self.cleanup_attempted && self.finish(false).is_ok() {
            return;
        }
        let runtime = self.config.windows_runtime.clone();
        let mut config = self.config.clone();
        // Pending resources belong to the runtime. Their configuration must not
        // keep that same runtime alive through an ownership cycle.
        config.windows_runtime = Default::default();
        runtime.defer_cleanup(Self {
            config,
            id: self.id,
            staging: std::mem::take(&mut self.staging),
            child: std::mem::replace(&mut self.child, Box::new(NotBooted)),
            workspace: std::mem::take(&mut self.workspace),
            attached: self.attached,
            cleaned: false,
            cleanup_attempted: true,
            cleanup_on_drop: false,
            bun_lease: self.bun_lease.take(),
            _slot: self._slot.take(),
        });
    }
}

pub(super) fn cleanup_orphans(config: &Config) -> io::Result<()> {
    let staging = config.windows.as_ref().unwrap().layout_root.join("staging");
    for entry in fs::read_dir(staging)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| Uuid::parse_str(name).is_ok())
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}
