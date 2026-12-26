//! The root helper owns job VMs, their disks and their network. A caller names
//! identities, never paths, and a VM outlives the connection that started it.
use serde::{Deserialize, Serialize};
use std::{fmt, os::fd::OwnedFd, sync::Arc};

pub mod cache_write;
pub mod config;
mod connections;
pub mod images;
pub mod job;
#[cfg(target_os = "linux")]
pub mod linux;
mod lock_order;
pub mod removal;
pub mod signals;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}
pub type Result<T> = std::result::Result<T, Error>;

/// The wire schema has no caller-supplied paths, commands, or launch arguments.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    AdmitCacheWrite {
        token: String,
    },
    PerJobReadiness {},
    ForkWorkspace {
        fork: job::Fork,
    },
    InspectJobImages {
        generation: String,
    },
    PublishJobImages {
        generation: String,
    },
    PrepareJobImages {
        generation: String,
        account: String,
    },
    RemoveJobImages {
        generation: String,
    },
    RemoveJobImageOriginals {
        generation: String,
    },
    StartJob {
        #[serde(default)]
        kind: job::VmKind,
        job_id: String,
        account: String,
        workspace_disk_id: String,
        image_generation_id: String,
        vcpus: u32,
        memory_mib: u64,
        burst_mib: Option<u64>,
        #[serde(default)]
        cache_write_blocked: bool,
    },
    AdoptJob {
        job_id: String,
    },
    StopJob {
        job_id: String,
    },
    JobMemory {
        job_id: String,
    },
    BalloonJob {
        job_id: String,
        amount_mib: u64,
    },
    OpenJobRelay {
        job_id: String,
        port: u32,
    },
    JobExits {},
    DeleteWorkspace {
        account: String,
        disk_id: String,
    },
    WorkspaceUsage {
        account: String,
        disk_id: String,
    },
    EnsureWorkspace {
        account: String,
        disk_id: String,
        size_bytes: u64,
        #[serde(default)]
        cache_write_job_id: Option<String>,
    },
    AckJobExit {
        job_id: String,
        oom_kill: u64,
        egress_bytes: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Peer {
    pub uid: u32,
    pub gid: u32,
}
#[derive(Debug, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Reply {
    PerJobReadiness {
        job_vms_configured: bool,
        workspace_disk_max_bytes: Option<u64>,
        published_generations: Vec<String>,
    },
    WorkspaceForked(job::Forked),
    JobImages {
        manifest: images::Manifest,
    },
    WorkspaceUsage {
        exclusive_bytes: Option<u64>,
    },
    JobMemory {
        resident_bytes: u64,
    },
    Job {
        known: bool,
        running: bool,
        vmm_pid: Option<u32>,
        /// The helper's own allocation, used by the host for the guest address
        /// and gateway, never a caller-selected TAP identity.
        #[serde(skip_serializing_if = "Option::is_none")]
        tap_index: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_report: Option<job::ExitReport>,
    },
    JobExits {
        exits: Vec<job::ExitReport>,
    },
    Ok,
    Error {
        message: String,
    },
    StartRefused {
        case: job::StartRefusalCase,
        message: String,
    },
    Relay {
        fd_count: usize,
    },
}
pub struct Response {
    pub reply: Reply,
    pub fds: Vec<OwnedFd>,
}
impl Response {
    #[cfg(any(target_os = "linux", test))]
    fn new(reply: Reply) -> Self {
        Self {
            reply,
            fds: Vec::new(),
        }
    }
}

pub trait Machine {
    fn cache_write_authority(&self) -> Option<cache_write::Authority> {
        None
    }
    fn job_vms_configured(&self) -> bool {
        false
    }
    fn job_slice_memory_max_bytes(&self) -> Option<u64> {
        None
    }
    fn workspace_disk_max_bytes(&self) -> Option<u64> {
        None
    }
    fn images(&mut self, _op: images::Operation) -> Result<Response> {
        Err(Error("job images are not configured".into()))
    }
    fn reconcile(&mut self) -> Result<()>;
    fn job(&mut self, _op: job::Operation, _peer: Peer) -> Result<Response> {
        Err(Error("job VMs are not configured".into()))
    }
}

pub struct Helper<M: Machine> {
    pub machine: M,
    pub(crate) connections: Arc<connections::ConnectionGate>,
}
impl<M: Machine> Helper<M> {
    /// Reconciliation is a barrier: a server may bind its socket only after this
    /// returns, including when the previous helper was killed mid-job.
    pub fn new(mut machine: M, allowed_uids: Vec<u32>) -> Result<Self> {
        if allowed_uids.is_empty() {
            return Err(Error("authorised uids must not be empty".into()));
        }
        machine.reconcile()?;
        Ok(Self {
            machine,
            connections: Arc::new(connections::ConnectionGate::new(allowed_uids)),
        })
    }
    pub fn connect(&mut self, peer: Peer) -> Result<u64> {
        self.connections.connect(peer)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn admission_work(&self, connection: u64) -> Result<cache_write::Authority> {
        if self.connections.authorize(connection).is_err() {
            return Err(Error(
                "connection is not authorised for cache-write admission".into(),
            ));
        }
        self.machine
            .cache_write_authority()
            .ok_or_else(|| Error("cache-write admission is not configured".into()))
    }
    pub fn handle(&mut self, connection: u64, request: Request) -> Result<Response> {
        let peer = self.connections.authorize(connection)?;
        self.handle_authorized(peer, request)
    }
    // The server authorizes under the connection gate before taking the Helper
    // lock, so registration never waits for the machine.
    pub(crate) fn handle_authorized(&mut self, peer: Peer, request: Request) -> Result<Response> {
        self.connections.check_running()?;
        match request {
            // The socket server authorizes under its connection gate and fetches
            // signing keys without holding the Helper lock.
            Request::AdmitCacheWrite { .. } => {
                Err(Error("cache-write admission requires detached work".into()))
            }
            Request::PerJobReadiness {} => {
                let job_vms_configured = self.machine.job_vms_configured();
                let workspace_disk_max_bytes = self.machine.workspace_disk_max_bytes();
                self.machine.images(images::Operation::Readiness {
                    job_vms_configured,
                    memory_max_bytes: self.machine.job_slice_memory_max_bytes(),
                    workspace_disk_max_bytes,
                })
            }
            Request::InspectJobImages { generation } => {
                self.machine.images(images::Operation::Inspect(generation))
            }
            Request::PublishJobImages { generation } => {
                self.machine.images(images::Operation::Publish(generation))
            }
            Request::PrepareJobImages {
                generation,
                account,
            } => self.machine.images(images::Operation::Prepare {
                generation,
                account,
            }),
            Request::RemoveJobImages { generation } => {
                self.machine.images(images::Operation::Remove(generation))
            }
            Request::RemoveJobImageOriginals { generation } => self
                .machine
                .images(images::Operation::RemoveOriginals(generation)),
            Request::StartJob {
                kind,
                job_id,
                account,
                workspace_disk_id,
                image_generation_id,
                vcpus,
                memory_mib,
                burst_mib,
                cache_write_blocked,
            } => self.job(
                job::Operation::Start(job::Start {
                    kind,
                    job_id,
                    account,
                    workspace_disk_id,
                    image_generation_id,
                    vcpus,
                    memory_mib,
                    burst_mib,
                    cache_write_blocked,
                }),
                peer,
            ),
            Request::AdoptJob { job_id } => self.job(job::Operation::Adopt(job_id), peer),
            Request::StopJob { job_id } => self.job(job::Operation::Stop(job_id), peer),
            Request::JobMemory { job_id } => self.job(job::Operation::Memory(job_id), peer),
            Request::BalloonJob { job_id, amount_mib } => {
                self.job(job::Operation::Balloon(job_id, amount_mib), peer)
            }
            Request::OpenJobRelay { job_id, port } => {
                self.job(job::Operation::Relay(job_id, port), peer)
            }
            Request::JobExits {} => self.job(job::Operation::Exits, peer),
            Request::DeleteWorkspace { account, disk_id } => {
                self.job(job::Operation::DeleteWorkspace { account, disk_id }, peer)
            }
            Request::ForkWorkspace { fork } => self.job(job::Operation::ForkWorkspace(fork), peer),
            Request::WorkspaceUsage { account, disk_id } => {
                self.job(job::Operation::WorkspaceUsage { account, disk_id }, peer)
            }
            Request::EnsureWorkspace {
                account,
                disk_id,
                size_bytes,
                cache_write_job_id,
            } => self.job(
                job::Operation::EnsureWorkspace {
                    account,
                    disk_id,
                    size_bytes,
                    cache_write_job_id,
                },
                peer,
            ),
            Request::AckJobExit {
                job_id,
                oom_kill,
                egress_bytes,
            } => self.job(
                job::Operation::AckExit(job::ExitReport {
                    job_id,
                    oom_kill,
                    egress_bytes,
                }),
                peer,
            ),
        }
    }
    fn job(&mut self, op: job::Operation, peer: Peer) -> Result<Response> {
        op.validate()?;
        self.machine.job(op, peer)
    }
    pub fn disconnect(&mut self, connection: u64) {
        self.connections.disconnect(connection);
    }
}

#[cfg(test)]
mod tests;
