//! Local equivalents of the tenant VM channels that accept vsock only from the
//! host. Only an authenticated host agent can reach the VM backend's lease,
//! lifecycle and admin sessions.

use crate::{BackendKind, Config, Runner};
use motor_protocol::{TenantAgentRequest, MAX_FRAME_BYTES};
use serde_json::{json, Value};
use std::future::Future;
use std::io;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
pub use unix::serve_tenant_local;
#[cfg(target_os = "macos")]
pub use unix::serve_vm_tenant_local;
#[cfg(windows)]
pub use windows::serve_vm_tenant_local;

impl Config {
    pub(crate) fn tenant_platform(&self) -> Option<&'static str> {
        #[cfg(test)]
        if self.vm_tenant_test_platform.is_some() {
            return self.vm_tenant_test_platform;
        }
        crate::tenant::host_platform()
    }
}

pub(crate) fn check_vm_options(config: &Config) -> io::Result<()> {
    match (&config.vm_tenant_channels, &config.vm_tenant_host) {
        (None, None) => Ok(()),
        (Some(channels), Some(host)) if !config.tenant_vm => {
            match (config.tenant_platform(), config.backend) {
                (Some("macos-arm64"), BackendKind::MacosVm) => {
                    if !channels.is_absolute() || host.parse::<u32>().is_err() {
                        return Err(io::Error::other("VM tenant channels require an absolute directory and a numeric host uid"));
                    }
                    Ok(())
                }
                (Some("windows-x64"), BackendKind::WindowsVm) => {
                    pipe_prefix(channels)?;
                    crate::local_transport::tenant_pipe_descriptor(host)?;
                    Ok(())
                }
                _ => Err(io::Error::other(
                    "VM tenant channels require the native macOS or Windows VM backend",
                )),
            }
        }
        _ => Err(io::Error::other(
            "--vm-tenant-channels and --vm-tenant-host must be set together, without --tenant-vm",
        )),
    }
}

fn pipe_prefix(path: &Path) -> io::Result<String> {
    const LOCAL: &str = r"\\.\pipe\";
    let path = path.to_str().unwrap_or_default();
    let prefix = path.strip_prefix(LOCAL).unwrap_or(path);
    // Include the longest channel suffix in the Windows 256-character limit.
    if prefix.is_empty()
        || LOCAL.len() + prefix.len() + "-events".len() > 256
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(io::Error::other("invalid local VM tenant pipe prefix"));
    }
    Ok(format!("{LOCAL}{prefix}"))
}

#[cfg(any(target_os = "macos", windows))]
fn vm_options(config: &Config) -> io::Result<(&Path, &str)> {
    check_vm_options(config)?;
    config
        .vm_tenant_channels
        .as_deref()
        .zip(config.vm_tenant_host.as_deref())
        .ok_or_else(|| io::Error::other("local VM tenant channels are not configured"))
}

trait ChannelListener {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    fn accept(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

async fn serve_channels<L: ChannelListener>(
    runner: Runner,
    jobs: L,
    events: L,
    admin: L,
) -> io::Result<()> {
    let event_runner = runner.clone();
    let lifecycle = async move {
        loop {
            let socket = events.accept().await?;
            // Only one event consumer can advance the ack cursor.
            if let Err(error) = crate::tenant::event_session(&event_runner, socket).await {
                tracing::warn!(%error, "local tenant event channel detached");
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), io::Error>(())
    };
    let connections = async move {
        let mut tasks = tokio::task::JoinSet::new();
        let mut service_stop = runner.service_stop_signal();
        loop {
            if *service_stop.borrow() {
                return Ok(());
            }
            let runner = runner.clone();
            tokio::select! {
                _ = service_stop.changed() => return Ok(()),
                socket = jobs.accept() => {
                    let socket = socket?;
                    tasks.spawn(async move {
                        if let Err(error) = crate::server::tenant_channel(runner, socket).await {
                            tracing::warn!(%error, "local tenant job channel detached");
                        }
                    });
                }
                socket = admin.accept() => {
                    let socket = socket?;
                    tasks.spawn(async move {
                        if let Err(error) = admin_session(runner, socket).await {
                            tracing::warn!(%error, "local tenant admin channel detached");
                        }
                    });
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if runner.drain_should_exit() { return Ok::<(), io::Error>(()); }
                }
            }
        }
    };
    tokio::select! { result = lifecycle => result, result = connections => result }
}

async fn admin_session(
    runner: Runner,
    mut socket: impl AsyncRead + AsyncWrite + Unpin,
) -> io::Result<()> {
    let len = socket.read_u32().await? as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::other("invalid admin frame length"));
    }
    let mut bytes = vec![0; len];
    socket.read_exact(&mut bytes).await?;
    let request: TenantAgentRequest = serde_json::from_slice(&bytes)?;
    let reply = dispatch(runner, request).await?;
    let bytes = serde_json::to_vec(&reply)?;
    socket.write_u32(bytes.len() as u32).await?;
    socket.write_all(&bytes).await?;
    socket.flush().await
}

async fn dispatch(runner: Runner, request: TenantAgentRequest) -> io::Result<Value> {
    match request {
        TenantAgentRequest::SetRemoteCacheWriteBlock { blocked } => {
            runner.set_remote_cache_write_block(blocked).await;
            Ok(json!({"ok":true,"blocked":blocked}))
        }
        TenantAgentRequest::Cancel { job_id } => tokio::task::spawn_blocking(move || {
            runner.cancel(job_id)?;
            Ok(json!({"ok":true}))
        })
        .await
        .map_err(io::Error::other)?,
        TenantAgentRequest::Status => Ok(json!({"ok":true,"status":runner.tenant_admin_status()?})),
        TenantAgentRequest::Resume => {
            runner.resume();
            Ok(json!({"ok":true}))
        }
        TenantAgentRequest::Drain {
            deadline_s,
            exit_after,
        } => {
            let waiter =
                runner.begin_drain_request(Duration::from_secs(deadline_s.min(86400)), exit_after);
            loop {
                if let Some((timed_out, jobs)) = runner.drain_reply_for(&waiter) {
                    return Ok(
                        json!({"ok":true,"timed_out":timed_out,"restart_recoverable_jobs":jobs}),
                    );
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        _ => Err(io::Error::other("operation_refused")),
    }
}

#[cfg(all(test, unix))]
mod tests;
