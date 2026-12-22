use super::{placement::Lease, Error};
use crate::transport::Duplex;
use ed25519_dalek::SigningKey;
use motor_protocol::Uuid;
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    pin::Pin,
    process::{ExitStatus, Stdio},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    net::UnixStream,
    process::{Child, ChildStderr, Command},
    sync::oneshot,
    task::JoinHandle,
};

/// How much of ssh's latest error output is kept to explain a lost tunnel.
const STDERR_TAIL_BYTES: usize = 2048;
/// How long a connection that broke waits for ssh to exit by itself. ssh closes
/// its sockets just before it exits, so the caller can see the broken
/// connection first.
const EXIT_GRACE: Duration = Duration::from_secs(1);

struct Runtime {
    root: PathBuf,
    child: Option<Child>,
}
impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
impl Runtime {
    fn new(key: &SigningKey) -> io::Result<Self> {
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(io::Error::other)?;
        // A short path is required by macOS's Unix-domain socket limit. The
        // unpredictable, exclusively-created directory is never shared.
        let root =
            PathBuf::from("/tmp").join(format!("motor-boat-{}", motor_lease::base64url(&nonce)));
        DirBuilder::new().mode(0o700).create(&root)?;
        let runtime = Self { root, child: None };
        let pair = ssh_key::private::Ed25519Keypair::from_seed(&key.to_bytes());
        let private = ssh_key::PrivateKey::from(pair);
        runtime.write(
            "identity",
            private
                .to_openssh(ssh_key::LineEnding::LF)
                .map_err(io::Error::other)?
                .as_bytes(),
        )?;
        Ok(runtime)
    }
    fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.root.join(name))?
            .write_all(bytes)
    }
}

struct Pipe {
    stream: UnixStream,
    /// The connection ended or failed before ck-motor closed it.
    broken: bool,
    /// Tells the task that owns ssh to stop it, and whether the connection broke.
    close: Option<oneshot::Sender<bool>>,
    _runtime: Runtime,
}
impl Drop for Pipe {
    fn drop(&mut self) {
        if let Some(close) = self.close.take() {
            let _ = close.send(self.broken);
        }
    }
}
impl Pipe {
    fn note<T>(&mut self, result: &Poll<io::Result<T>>) {
        self.broken |= matches!(result, Poll::Ready(Err(_)));
    }
}
impl AsyncRead for Pipe {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let room = buf.remaining();
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        self.note(&result);
        self.broken |= result.is_ready() && room > 0 && buf.remaining() == room;
        result
    }
}
impl AsyncWrite for Pipe {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.note(&result);
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        self.note(&result);
        result
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Reads ssh's error output until ssh closes it, and returns the end of it. An
/// unread pipe that fills up would block ssh, and with it the tunnel.
async fn drain_stderr(mut stderr: ChildStderr) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut bytes = [0; 1024];
    while let Ok(n @ 1..) = stderr.read(&mut bytes).await {
        tail.extend_from_slice(&bytes[..n]);
        tail.drain(..tail.len().saturating_sub(STDERR_TAIL_BYTES));
    }
    tail
}

/// The output of `drain_stderr` once ssh has exited.
async fn stderr_tail(drain: JoinHandle<Vec<u8>>) -> String {
    let tail = tokio::time::timeout(EXIT_GRACE, drain).await;
    String::from_utf8_lossy(&tail.ok().and_then(Result::ok).unwrap_or_default()).into_owned()
}

/// The names in ssh's messages that must not reach the log.
struct Secrets {
    host: Ipv4Addr,
    port: String,
    user: String,
}
impl Secrets {
    /// The last line ssh printed, without addresses, users or file paths.
    fn last_line(&self, stderr: &str) -> String {
        let line = stderr.lines().rfind(|line| !line.trim().is_empty());
        line.unwrap_or("no error output")
            .split_whitespace()
            .map(|word| self.redact(word))
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn redact(&self, word: &str) -> String {
        let name = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && !"/~_".contains(c));
        let address = name.replace(['[', ']'], "");
        let secret = name == self.user
            || name == self.port
            || name.contains(['/', '~', '@'])
            || name.contains(&self.host.to_string())
            || address.parse::<IpAddr>().is_ok()
            || name.parse::<SocketAddr>().is_ok();
        if secret && !name.is_empty() {
            word.replace(name, "***")
        } else {
            word.chars().filter(|c| !c.is_control()).collect()
        }
    }
}

/// Owns ssh once the tunnel is open. Logs why the tunnel ended, unless ck-motor
/// closed it.
async fn watch_tunnel(
    job: Uuid,
    mut child: Child,
    drain: JoinHandle<Vec<u8>>,
    secrets: Secrets,
    closed: oneshot::Receiver<bool>,
) {
    let exited: Option<io::Result<ExitStatus>> = tokio::select! {
        biased;
        broken = closed => if broken.unwrap_or(false) {
            tokio::time::timeout(EXIT_GRACE, child.wait()).await.ok()
        } else {
            None
        },
        status = child.wait() => Some(status),
    };
    let Some(status) = exited else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return;
    };
    let status = status.map_or_else(|error| error.to_string(), |status| status.to_string());
    let stderr = secrets.last_line(&stderr_tail(drain).await);
    tracing::warn!(job_id = %job, step = "tunnel", status, stderr, "SSH tunnel ended");
}

pub(super) async fn connect(
    job: Uuid,
    lease: &Lease,
    key: &SigningKey,
) -> Result<Box<dyn Duplex>, Error> {
    let runtime = Runtime::new(key).map_err(|_| Error::Connect)?;
    connect_runtime(job, lease, runtime, Command::new("ssh"))
        .await
        .map(|pipe| Box::new(pipe) as Box<dyn Duplex>)
}
async fn connect_runtime(
    job: Uuid,
    lease: &Lease,
    mut runtime: Runtime,
    mut command: Command,
) -> Result<Pipe, Error> {
    let ssh = lease.ssh.as_ref().ok_or(Error::Auth)?;
    let endpoint: SocketAddrV4 = ssh.endpoint.parse().map_err(|_| Error::Auth)?;
    let known = format!("[{}]:{} {}\n", endpoint.ip(), endpoint.port(), ssh.host_key);
    runtime
        .write("known_hosts", known.as_bytes())
        .map_err(|_| Error::Connect)?;
    let socket = runtime.root.join("forward");
    command
        .args([
            "-F",
            "/dev/null",
            "-N",
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "GlobalKnownHostsFile=/dev/null",
            "-o",
            "IdentityAgent=none",
            "-o",
            "ForwardAgent=no",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "PasswordAuthentication=no",
            "-o",
            "KbdInteractiveAuthentication=no",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ConnectTimeout=20",
            "-o",
            "ServerAliveInterval=10",
            "-o",
            // Uploads can fill an overloaded uplink's buffers, which delays the
            // replies for longer than a couple of intervals.
            "ServerAliveCountMax=6",
        ])
        .arg("-o")
        .arg(format!(
            "UserKnownHostsFile={}",
            runtime.root.join("known_hosts").display()
        ))
        .arg("-i")
        .arg(runtime.root.join("identity"))
        .arg("-L")
        .arg(format!(
            "{}:127.0.0.1:{}",
            socket.display(),
            lease.runner_port.ok_or(Error::Auth)?
        ))
        .arg("-p")
        .arg(endpoint.port().to_string())
        .arg("-l")
        .arg(&ssh.user)
        .arg(endpoint.ip().to_string())
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("SSH_AGENT_PID")
        .env_remove("SUBC_LAUNCH_NONCE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| Error::Connect)?;
    let mut drain = Some(tokio::spawn(drain_stderr(
        child.stderr.take().expect("stderr is piped"),
    )));
    runtime.child = Some(child);
    let stream = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let child = runtime.child.as_mut().unwrap();
            if child.try_wait().map_err(|_| Error::Connect)?.is_some() {
                let stderr = stderr_tail(drain.take().expect("ssh exits once")).await;
                return Err(
                    if stderr.contains("Host key verification failed")
                        || stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
                    {
                        Error::SshKey
                    } else {
                        Error::Connect
                    },
                );
            }
            if let Ok(stream) = UnixStream::connect(&socket).await {
                return Ok(stream);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| Error::Connect)??;
    let secrets = Secrets {
        host: *endpoint.ip(),
        port: endpoint.port().to_string(),
        user: ssh.user.clone(),
    };
    let (close, closed) = oneshot::channel();
    tokio::spawn(watch_tunnel(
        job,
        runtime.child.take().expect("ssh is running"),
        drain.take().expect("ssh is running"),
        secrets,
        closed,
    ));
    Ok(Pipe {
        stream,
        broken: false,
        close: Some(close),
        _runtime: runtime,
    })
}

#[cfg(test)]
pub(super) mod tests;
