use crate::config::LocalRunnerSettings;
use crate::helper::{read_json, write_json, Control};
#[cfg(unix)]
use crate::state::{Error, Refusal};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use std::os::unix::net::UnixStream as RelayStream;
#[cfg(windows)]
pub use windows::RelayStream;

#[cfg(windows)]
pub(crate) fn validate_windows_channels(settings: &LocalRunnerSettings) -> Result<()> {
    for channel in [
        &settings.job_channel,
        &settings.event_channel,
        &settings.admin_channel,
    ] {
        windows::validate_path(channel)?;
    }
    Ok(())
}

/// A control backend hands off an authenticated relay to the async data pump.
pub trait ControlStream: std::io::Read + std::io::Write + Send {
    type Async: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin;

    fn into_async(self) -> std::io::Result<Self::Async>;
    fn exchange_control(self, runner: &str, request: &Value, deadline: Duration) -> Result<Value>;
}

#[cfg(unix)]
impl ControlStream for RelayStream {
    type Async = tokio::net::UnixStream;

    fn into_async(self) -> std::io::Result<Self::Async> {
        self.set_nonblocking(true)?;
        Self::Async::from_std(self)
    }

    fn exchange_control(self, runner: &str, request: &Value, deadline: Duration) -> Result<Value> {
        crate::helper::exchange_control(self, runner, request, deadline)
    }
}

// Used only to group leases and sequence lifecycle events, never as a tenant
// registry lookup. The colon keeps it distinct from real tenant names.
pub(crate) const RUNNER_KEY: &str = "local:runner";

#[derive(Debug, Deserialize)]
pub(crate) struct Status {
    slots_total: u32,
    slots_free: u32,
    /// What one job books and pays for, not how many processors its VM has. A
    /// Windows machine may give the VM more from its own idle capacity; that is
    /// never advertised to the broker or billed.
    pub(crate) vm_vcpus: u32,
    pub(crate) vm_memory_mib: u64,
    pub(crate) draining: bool,
    hold: Option<Hold>,
    pub(crate) warm: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Hold {
    // `expires_ms` is missing from the status of an older runner.
    Granted {
        expires_ms: Option<u64>,
    },
    Waiting {
        accept_until_ms: u64,
        expires_ms: Option<u64>,
    },
}

impl Status {
    pub(crate) fn from_reply(reply: Value) -> Result<Self> {
        anyhow::ensure!(reply["ok"] == true, "local runner refused status");
        let status = Self::deserialize(&reply["status"]).context("invalid local runner status")?;
        anyhow::ensure!(
            status.slots_free <= status.slots_total,
            "local runner status slots_free exceeds slots_total"
        );
        anyhow::ensure!(
            status.vm_vcpus > 0 && status.vm_memory_mib > 0,
            "local runner status has a zero VM size"
        );
        let (free_vcpus, free_mem_mib) = status.free_capacity(0);
        anyhow::ensure!(
            [free_vcpus, free_mem_mib]
                .into_iter()
                .chain(status.accept_until_ms())
                .chain(status.hold_expires_ms())
                .all(|value| value <= crate::wire::SAFE_INTEGER),
            "local runner status exceeds the heartbeat's JSON integer range"
        );
        anyhow::ensure!(
            status.warm.len() <= crate::wire::MAX_ENTRIES
                && status
                    .warm
                    .iter()
                    .all(|hash| crate::wire::base64url_hash(hash)),
            "local runner status has invalid warm hashes"
        );
        Ok(status)
    }

    pub(crate) fn hold_granted(&self) -> bool {
        matches!(self.hold, Some(Hold::Granted { .. }))
    }

    /// A whole-machine hold has been requested, whether it is still waiting
    /// for running jobs to finish or already granted.
    pub(crate) fn hold_active(&self) -> bool {
        self.hold.is_some()
    }

    fn placeable_slots(&self) -> u64 {
        if self.hold_granted() {
            0
        } else {
            u64::from(self.slots_free)
        }
    }

    pub(crate) fn hold_allows_run(&self, now_ms: u64, max_s: u64) -> bool {
        match self.hold {
            None => true,
            Some(Hold::Granted { .. }) => false,
            Some(Hold::Waiting {
                accept_until_ms, ..
            }) => now_ms.saturating_add(max_s.saturating_mul(1000)) <= accept_until_ms,
        }
    }

    pub(crate) fn remaining_slots(&self, live_run_leases: u64) -> u64 {
        u64::from(self.slots_total).saturating_sub(live_run_leases)
    }

    pub(crate) fn free_capacity(&self, live_run_leases: u64) -> (u64, u64) {
        let slots = self
            .placeable_slots()
            .min(self.remaining_slots(live_run_leases));
        (
            slots * u64::from(self.vm_vcpus),
            slots.saturating_mul(self.vm_memory_mib),
        )
    }

    pub(crate) fn accept_until_ms(&self) -> Option<u64> {
        match self.hold {
            Some(Hold::Waiting {
                accept_until_ms, ..
            }) => Some(accept_until_ms),
            _ => None,
        }
    }

    /// When the hold itself expires, unlike the finish-by time of
    /// `accept_until_ms`. Its owner can still extend it.
    pub(crate) fn hold_expires_ms(&self) -> Option<u64> {
        match self.hold {
            Some(Hold::Granted { expires_ms } | Hold::Waiting { expires_ms, .. }) => expires_ms,
            None => None,
        }
    }
}

pub struct LocalRunner {
    jobs: PathBuf,
    events: PathBuf,
    admin: PathBuf,
    #[cfg(unix)]
    verify_server: bool,
}

impl LocalRunner {
    pub fn new(settings: &LocalRunnerSettings) -> Self {
        Self {
            jobs: settings.job_channel.clone(),
            events: settings.event_channel.clone(),
            admin: settings.admin_channel.clone(),
            #[cfg(unix)]
            verify_server: true,
        }
    }

    #[cfg(unix)]
    pub(crate) fn sandbox(jobs: PathBuf, events: PathBuf, admin: PathBuf) -> Self {
        // The sandbox uses its own private, provisioned sockets. Its existing
        // trust arrangement is separate from the machine-wide runner channels.
        Self {
            jobs,
            events,
            admin,
            verify_server: false,
        }
    }
}

impl Control for LocalRunner {
    fn adopt(&self, _: &str) -> Result<bool> {
        Ok(true)
    }
    fn wake(&self, _: &str, _: Option<u64>) -> Result<u64> {
        // The sandbox runner is already running; there is no VM to wake here.
        Ok(1)
    }
    fn quota(&self, _: &str, _: u32) -> Result<()> {
        Ok(())
    }
    fn relay(&self, _: &str, port: u32) -> Result<RelayStream> {
        let path = match port {
            52 => &self.jobs,
            53 => &self.events,
            54 => &self.admin,
            _ => bail!("invalid local runner channel"),
        };
        #[cfg(unix)]
        {
            if self.verify_server {
                return unix::connect(path);
            }
            RelayStream::connect(path).map_err(|_| Error::Refused(Refusal::Capacity).into())
        }
        #[cfg(windows)]
        windows::connect(path)
    }
    fn admin(&self, tenant: &str, request: &Value) -> Result<Value> {
        #[cfg(unix)]
        if self.verify_server && request["op"] == "status" {
            return unix::status(&self.admin, request);
        }
        #[cfg(windows)]
        if request["op"] == "status" {
            return windows::status(&self.admin, request);
        }
        let mut socket = self.relay(tenant, 54)?;
        socket.set_read_timeout(Some(Duration::from_secs(30)))?;
        socket.set_write_timeout(Some(Duration::from_secs(30)))?;
        write_json(&mut socket, request)?;
        read_json(&mut socket)
    }
    fn suspend(&self, _: &str) -> Result<()> {
        bail!("local runner owns VM lifecycle")
    }
    fn available_bytes(&self) -> Result<u64> {
        bail!("local runner has no host storage probe")
    }
    fn host_available_mib(&self) -> Result<u64> {
        bail!("local runner has no host memory probe")
    }
    fn online_cpus(&self) -> Result<u32> {
        bail!("local runner has no helper CPU probe")
    }
}
