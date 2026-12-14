use super::{pipe_prefix, serve_channels, vm_options, ChannelListener, Runner};
use crate::local_transport::TenantPipe;
use std::io;
use tokio::net::windows::named_pipe::NamedPipeServer;

impl ChannelListener for TenantPipe {
    type Stream = NamedPipeServer;

    async fn accept(&self) -> io::Result<NamedPipeServer> {
        TenantPipe::accept(self).await
    }
}

pub async fn serve_vm_tenant_local(runner: Runner) -> io::Result<()> {
    let (path, sid) = vm_options(runner.config())?;
    let prefix = pipe_prefix(path)?;
    let bind = |channel| TenantPipe::bind(format!("{prefix}-{channel}").into(), sid);
    let (jobs, events, admin) = (bind("jobs")?, bind("events")?, bind("admin")?);
    serve_channels(runner, jobs, events, admin).await
}
