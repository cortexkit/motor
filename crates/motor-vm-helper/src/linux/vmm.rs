//! Handling one jailed Firecracker process: its files, API socket and relays.
use super::fs;
use crate::{Error, Result};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    io::{BufReader, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const RELAY_TIMEOUT: Duration = Duration::from_secs(2);

/// Opens the VMM's vsock relay to one guest port. The VMM already owns its
/// socket, so a refused connect is final: retrying after a VM reboots would
/// only stall this caller.
pub(super) fn connect_job_relay(root: &Path, uid: u32, port: u32) -> Result<OwnedFd> {
    crate::job::validate_relay_port(port)?;
    let context = |step: &str, error: &dyn std::fmt::Display| {
        Error(format!(
            "Firecracker vsock peer={}/vsock.sock guest_port={port} step={step}: {error}",
            root.display()
        ))
    };
    let root_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)
        .map_err(|e| context("open_jail_root", &e))?;
    // Pin the socket inode, not a name that the jailed VMM can replace with a
    // symlink. The descriptor remains alive through connect and the handshake.
    let socket = fs::beneath(root_fd.as_raw_fd(), "vsock.sock", libc::O_PATH, 0)
        .map_err(|e| context("open_vsock", &e))?;
    let metadata = socket.metadata()?;
    if !metadata.file_type().is_socket() || metadata.uid() != uid {
        return Err(context(
            "validate_vsock",
            &"vsock must be a socket owned by the VM jail uid",
        ));
    }
    let socket_path = PathBuf::from(format!("/proc/self/fd/{}", socket.as_raw_fd()));
    let mut stream = connect_job_socket(&socket_path).map_err(|e| context("connect_uds", &e))?;
    stream
        .set_write_timeout(Some(RELAY_TIMEOUT))
        .map_err(|e| context("set_write_timeout", &e))?;
    let deadline = Instant::now() + RELAY_TIMEOUT;
    relay_handshake(&mut stream, port, |stream, byte| {
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "job relay handshake deadline")
            })?;
        stream.set_read_timeout(Some(left))?;
        stream.read_exact(byte)
    })
    .map_err(|e| context("handshake", &e))?;
    stream
        .set_read_timeout(None)
        .map_err(|e| context("clear_read_timeout", &e))?;
    stream
        .set_write_timeout(None)
        .map_err(|e| context("clear_write_timeout", &e))?;
    Ok(stream.into())
}

pub(super) fn connect_job_socket(path: &Path) -> Result<UnixStream> {
    use std::os::{fd::FromRawFd, unix::ffi::OsStrExt};
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() {
        return Err(Error("job relay socket path too long".into()));
    }
    for (target, byte) in address.sun_path.iter_mut().zip(bytes) {
        *target = *byte as libc::c_char;
    }
    if unsafe {
        libc::connect(
            fd,
            &address as *const _ as *const libc::sockaddr,
            std::mem::size_of_val(&address) as libc::socklen_t,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn relay_handshake<S: Read + Write>(
    stream: &mut S,
    port: u32,
    mut read: impl FnMut(&mut S, &mut [u8]) -> std::io::Result<()>,
) -> Result<()> {
    // Firecracker 1.17 parses CONNECT on the first readable event, without
    // buffering fragments. Formatting directly into the socket can send the
    // prefix before the port and newline, so prepare the entire line first.
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .map_err(|e| Error(format!("write_CONNECT: {e}")))?;
    let mut answer = Vec::new();
    while answer.len() < 128 {
        let mut byte = [0];
        read(stream, &mut byte).map_err(|e| Error(format!("read_CONNECT_ack: {e}")))?;
        answer.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    if !answer.starts_with(b"OK ") || answer.last() != Some(&b'\n') {
        return Err(Error("read_CONNECT_ack: invalid acknowledgement".into()));
    }
    Ok(())
}

const API_TIMEOUT: Duration = Duration::from_secs(300);

/// Sends one request to a VMM's API socket. An error names the request, the
/// step and Firecracker's own fault message.
pub(super) fn api(root: &Path, method: &str, path: &str, body: &Value) -> Result<()> {
    let started = Instant::now();
    let failure = |step: &str, error: std::io::Error| {
        let detail = if matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            format!("api_timeout: {error}")
        } else {
            format!("{:?}: {error}", error.kind())
        };
        Error(format!(
            "Firecracker {method} {path} step={step} elapsed_ms={}: {detail}",
            started.elapsed().as_millis()
        ))
    };
    let root_fd = File::open(root).map_err(|e| failure("open_jail_root", e))?;
    let mut socket = UnixStream::connect(format!("/proc/self/fd/{}/api.sock", root_fd.as_raw_fd()))
        .map_err(|e| failure("connect", e))?;
    socket
        .set_read_timeout(Some(API_TIMEOUT))
        .map_err(|e| failure("set_read_timeout", e))?;
    socket
        .set_write_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| failure("set_write_timeout", e))?;
    let data = body.to_string();
    write!(socket, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len())
        .map_err(|e| failure("write_request", e))?;
    let mut reader = BufReader::new(socket);
    let mut status = String::new();
    // Read one byte at a time with an absolute deadline; a trickled HTTP status
    // must not extend the helper's reply budget indefinitely.
    let end = started + API_TIMEOUT;
    while !status.ends_with('\n') {
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(failure("read_status", std::io::ErrorKind::TimedOut.into()));
        }
        reader
            .get_ref()
            .set_read_timeout(Some(remaining))
            .map_err(|e| failure("set_read_timeout", e))?;
        let mut byte = [0];
        reader
            .read_exact(&mut byte)
            .map_err(|e| failure("read_status", e))?;
        status.push(byte[0] as char);
        if status.len() > 1024 {
            return Err(failure(
                "read_status",
                std::io::Error::other("status line too long"),
            ));
        }
    }
    if status.split_whitespace().nth(1) != Some("204") {
        // Firecracker names the cause of a refusal in a small JSON fault body
        // (an invalid ID, a missing file). Keep a bounded copy so the helper's
        // error says why, not only which status came back.
        let mut rest = Vec::new();
        let remaining = end
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(2));
        if !remaining.is_zero() && reader.get_ref().set_read_timeout(Some(remaining)).is_ok() {
            let _ = (&mut reader).take(4096).read_to_end(&mut rest);
        }
        let response = String::from_utf8_lossy(&rest);
        let fault = response
            .split_once("\r\n\r\n")
            .map_or("", |(_, body)| body)
            .trim();
        let detail = if fault.is_empty() {
            status.trim().to_string()
        } else {
            format!("{} {fault}", status.trim())
        };
        return Err(failure("response_status", std::io::Error::other(detail)));
    }
    eprintln!(
        "Firecracker {method} {path} completed elapsed_ms={}",
        started.elapsed().as_millis()
    );
    Ok(())
}
pub(super) fn bind(file: &File, target: &Path, readonly: bool) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    if readonly {
        return fs::bind_readonly(file, target);
    }
    let source = std::ffi::CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
    let dest = std::ffi::CString::new(target.as_os_str().as_encoded_bytes())
        .map_err(|e| Error(e.to_string()))?;
    if unsafe {
        libc::mount(
            source.as_ptr(),
            dest.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
pub(super) fn cleanup_boundary(boundary: &Path) -> Result<()> {
    if !boundary.exists() {
        return Ok(());
    }
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    let mut paths: Vec<PathBuf> = mounts
        .lines()
        .filter_map(|l| l.split_whitespace().nth(4))
        .map(super::unescape_mount)
        .filter(|p| p.starts_with(boundary))
        .collect();
    paths.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for path in paths {
        fs::unmount(&path)?;
    }
    std::fs::remove_dir_all(boundary)?;
    Ok(())
}
pub(super) fn wait_empty(group: &Path) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(group.join("cgroup.procs"))?
        .trim()
        .is_empty()
    {
        if Instant::now() >= end {
            return Err(Error("VM cgroup did not exit".into()));
        }
        std::thread::park_timeout(Duration::from_millis(10));
    }
    Ok(())
}
pub(super) fn durable_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("pending");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests;
