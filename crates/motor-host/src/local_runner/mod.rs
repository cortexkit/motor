use crate::config::LocalRunnerSettings;
use crate::helper::{read_json, write_json, Control};
use crate::state::{Error, Refusal};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

mod unix;

// Used only to group leases and sequence lifecycle events, never as a tenant
// registry lookup. The colon keeps it distinct from real tenant names.
pub(crate) const RUNNER_KEY: &str = "local:runner";

#[derive(Clone, Copy, Debug, Deserialize)]
pub(crate) struct Status {
    slots_total: u32,
    slots_free: u32,
    pub(crate) vm_vcpus: u32,
    pub(crate) vm_memory_mib: u64,
}

impl Status {
    pub(crate) fn from_reply(reply: Value) -> Result<Self> {
        anyhow::ensure!(reply["ok"] == true, "local runner refused status");
        let status: Self = serde_json::from_value(reply["status"].clone())
            .context("local runner status lacks a capacity field")?;
        anyhow::ensure!(
            status.slots_free <= status.slots_total
                && status.vm_vcpus > 0
                && status.vm_memory_mib > 0,
            "local runner status has inconsistent slot or VM sizes"
        );
        Ok(status)
    }
}

pub struct LocalRunner {
    jobs: PathBuf,
    events: PathBuf,
    admin: PathBuf,
    verify_server: bool,
}

impl LocalRunner {
    pub fn new(settings: &LocalRunnerSettings) -> Self {
        Self {
            jobs: settings.job_channel.clone(),
            events: settings.event_channel.clone(),
            admin: settings.admin_channel.clone(),
            verify_server: true,
        }
    }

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
    fn relay(&self, _: &str, port: u32) -> Result<UnixStream> {
        let path = match port {
            52 => &self.jobs,
            53 => &self.events,
            54 => &self.admin,
            _ => bail!("invalid local runner channel"),
        };
        if self.verify_server {
            return unix::connect(path);
        }
        UnixStream::connect(path).map_err(|_| Error::Refused(Refusal::Capacity).into())
    }
    fn admin(&self, tenant: &str, request: &Value) -> Result<Value> {
        if self.verify_server && request["op"] == "status" {
            return unix::status(&self.admin, request);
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
