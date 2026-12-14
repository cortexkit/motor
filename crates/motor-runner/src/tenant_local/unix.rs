use super::{serve_channels, ChannelListener, Runner};
use std::{
    io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Component, Path},
};
use tokio::net::{UnixListener, UnixStream};

pub(super) fn validate_directory(directory: &Path, owner: u32, mode: u32) -> io::Result<u32> {
    let metadata = std::fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || metadata.uid() != owner || metadata.mode() & 0o7777 != mode {
        return Err(io::Error::other(format!(
            "tenant socket directory must be owned by uid {owner} with mode {mode:04o}"
        )));
    }
    Ok(metadata.gid())
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn private_directory(directory: &Path, owner: u32) -> io::Result<()> {
    validate_directory(directory, owner, 0o700).map(|_| ())
}

pub(super) fn trusted_ancestors(directory: &Path) -> io::Result<()> {
    if !directory.is_absolute() || directory.components().any(|c| c == Component::ParentDir) {
        return Err(io::Error::other(
            "tenant socket directory must be absolute with no parent components",
        ));
    }
    for path in directory.ancestors() {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::other(
                "tenant socket ancestors must be root-owned and not writable by jobs",
            ));
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn bind(directory: &Path, name: &str, owner: u32) -> io::Result<UnixListener> {
    private_directory(directory, owner)?;
    bind_socket(&directory.join(name), owner, 0o600, None)
}

fn bind_socket(path: &Path, owner: u32, mode: u32, group: Option<u32>) -> io::Result<UnixListener> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() || metadata.uid() != owner {
                return Err(io::Error::other("expected an owned stale socket node"));
            }
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(_) => return Err(io::Error::other("socket still has a live listener")),
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {}
                Err(error) => return Err(error),
            }
            std::fs::remove_file(path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    if let Some(group) = group {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.uid() != owner || metadata.gid() != group {
            return Err(io::Error::other(
                "tenant socket did not inherit the directory's group",
            ));
        }
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

#[cfg(any(target_os = "linux", test))]
pub async fn serve_tenant_local(runner: Runner, directory: &Path) -> io::Result<()> {
    if !runner.config().tenant_vm || runner.config().tenant_socket_dir.as_deref() != Some(directory)
    {
        return Err(io::Error::other("local tenant channels are not configured"));
    }
    trusted_ancestors(directory)?;
    let jobs = bind(directory, "jobs.sock", 0)?;
    let events = bind(directory, "events.sock", 0)?;
    let admin = bind(directory, "admin.sock", 0)?;
    serve_listeners(runner, jobs, events, admin).await
}

#[cfg(any(target_os = "linux", test))]
pub(super) async fn serve_listeners(
    runner: Runner,
    jobs: UnixListener,
    events: UnixListener,
    admin: UnixListener,
) -> io::Result<()> {
    serve_channels(
        runner,
        UnixChannel(jobs, None),
        UnixChannel(events, None),
        UnixChannel(admin, None),
    )
    .await
}

pub(in crate::tenant_local) struct UnixChannel(pub(super) UnixListener, pub(super) Option<u32>);

impl ChannelListener for UnixChannel {
    type Stream = UnixStream;

    async fn accept(&self) -> io::Result<UnixStream> {
        loop {
            let (socket, _) = self.0.accept().await?;
            // Tokio uses getpeereid on macOS and SO_PEERCRED on Linux. A
            // failed lookup must close the stream just like a wrong uid.
            if self
                .1
                .is_none_or(|uid| socket.peer_cred().is_ok_and(|peer| peer.uid() == uid))
            {
                return Ok(socket);
            }
            tracing::warn!("local VM tenant connection refused: peer uid did not match");
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn vm_directory(directory: &Path) -> io::Result<(u32, u32)> {
    let parent = directory
        .parent()
        .ok_or_else(|| io::Error::other("tenant socket directory needs a trusted parent"))?;
    if directory.components().any(|c| c == Component::ParentDir) {
        return Err(io::Error::other(
            "tenant socket directory must not contain parent components",
        ));
    }
    // The operator owns the ancestors; only the runner owns and can write
    // the final directory. The host agent gets traversal through its group.
    trusted_ancestors(parent)?;
    let owner = unsafe { libc::geteuid() };
    Ok((owner, validate_directory(directory, owner, 0o750)?))
}

#[cfg(target_os = "macos")]
pub(super) fn bind_vm_channels(
    directory: &Path,
    host: u32,
) -> io::Result<(UnixChannel, UnixChannel, UnixChannel)> {
    let (owner, group) = vm_directory(directory)?;
    let bind = |name| {
        let listener = bind_socket(&directory.join(name), owner, 0o660, Some(group))?;
        Ok::<_, io::Error>(UnixChannel(listener, Some(host)))
    };
    Ok((
        bind("jobs.sock")?,
        bind("events.sock")?,
        bind("admin.sock")?,
    ))
}

#[cfg(target_os = "macos")]
pub async fn serve_vm_tenant_local(runner: Runner) -> io::Result<()> {
    let (directory, host) = super::vm_options(runner.config())?;
    let host = host.parse::<u32>().map_err(io::Error::other)?;
    let (jobs, events, admin) = bind_vm_channels(directory, host)?;
    serve_channels(runner, jobs, events, admin).await
}
