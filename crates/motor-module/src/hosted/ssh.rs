use super::{placement::Lease, Error};
use crate::transport::Duplex;
use ed25519_dalek::SigningKey;
use motor_protocol::Uuid;
use std::{
    fs::{self, File},
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    pin::Pin,
    process::{ExitStatus, Stdio},
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::oneshot,
    task::JoinHandle,
};

/// How much of ssh's latest error output is kept to explain a lost tunnel.
const STDERR_TAIL_BYTES: usize = 2048;
/// How long a connection that broke waits for ssh to exit by itself. ssh closes
/// its output just before it exits, so the caller can see the broken
/// connection first.
const EXIT_GRACE: Duration = Duration::from_secs(1);
/// How long ssh may take to connect, check the host key and log in.
const LOGIN_LIMIT: Duration = Duration::from_secs(30);
/// How the line starts that ssh prints, at `LogLevel=VERBOSE`, once it has
/// checked the host key and logged in.
const LOGGED_IN: &str = "Authenticated to ";
/// Lines of ssh's error output that say nothing about why a tunnel ended. ssh
/// prints the last three after the line that gives the reason.
const NOT_A_REASON: [&str; 4] = [
    LOGGED_IN,
    "Transferred: ",
    "Bytes per second: ",
    "stdio forwarding failed",
];

/// Creates a new file that only this account can read. ssh refuses a key file
/// that others may read, even inside a private folder.
fn create_private_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_private_file(path)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
}

/// The ssh program. Windows' own is optional and not always on the search path,
/// and Git for Windows brings one that its default setup keeps off the path.
pub(super) fn find_ssh() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let folders: Vec<_> = std::env::split_paths(&path).collect();
    #[cfg(windows)]
    {
        let system = std::env::var_os("SystemRoot").map(PathBuf::from);
        find_windows_ssh(&folders, system.as_deref())
    }
    #[cfg(not(windows))]
    {
        find_unix_ssh(&folders)
    }
}
/// [`find_ssh`], or a plain name that fails to start if there is none.
fn ssh_program() -> PathBuf {
    find_ssh().unwrap_or_else(|| "ssh".into())
}
#[cfg(any(unix, test))]
fn find_unix_ssh(search_path: &[PathBuf]) -> Option<PathBuf> {
    // A relative entry would let the current folder choose the program.
    search_path
        .iter()
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join("ssh"))
        .find(|ssh| ssh.is_file())
}
/// Looks on the search path, then in Windows' own folder, then beside a Git
/// found on the search path.
#[cfg(any(windows, test))]
fn find_windows_ssh(search_path: &[PathBuf], system_root: Option<&Path>) -> Option<PathBuf> {
    // A relative entry would let the current folder choose the program.
    let folders = || search_path.iter().filter(|folder| folder.is_absolute());
    let on_path = folders().map(|folder| folder.join("ssh.exe"));
    let windows = system_root.map(|root| root.join("System32").join("OpenSSH").join("ssh.exe"));
    // git.exe lies in `cmd`, `bin` or `mingw64\bin` of Git's folder.
    let git = folders()
        .filter(|folder| folder.join("git.exe").is_file())
        .flat_map(|folder| folder.ancestors().skip(1).take(2))
        .map(|root| root.join("usr").join("bin").join("ssh.exe"));
    on_path.chain(windows).chain(git).find(|ssh| ssh.is_file())
}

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
    /// Makes the private folder in `parent` and writes the key into it.
    fn new(parent: &Path, key: &SigningKey) -> io::Result<Self> {
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(io::Error::other)?;
        // The unpredictable, exclusively-created directory is never shared.
        let root = parent.join(format!("motor-boat-{}", motor_lease::base64url(&nonce)));
        subc_os::create_private_directory_exclusive(&root)?;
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
        create_private_file(&self.root.join(name))?.write_all(bytes)
    }
    /// The ssh option `key` with a file of the private folder as its value. ssh
    /// splits an unquoted value at spaces, which a Windows user name may
    /// contain, and expands `%`.
    ///
    /// The option is separated by a space, not by `=`, because of the ssh of Git
    /// for Windows: it reads the escaped quotes correctly only if the whole
    /// argument is quoted, and Rust quotes arguments only if they contain a space.
    fn file_option(&self, key: &str, name: &str) -> String {
        let path = self.root.join(name).display().to_string();
        format!("{key} \"{}\"", path.replace('%', "%%"))
    }
}

/// A connection to the runner that ssh carries over its own input and output.
struct Pipe {
    /// `None` once ck-motor has ended its side of the connection.
    input: Option<ChildStdin>,
    output: ChildStdout,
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
        let result = Pin::new(&mut self.output).poll_read(cx, buf);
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
        // ssh reads only as fast as it can send, so a slow network holds writes
        // back here instead of growing a buffer.
        let result = match &mut self.input {
            Some(input) => Pin::new(input).poll_write(cx, buf),
            None => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        };
        self.note(&result);
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = match &mut self.input {
            Some(input) => Pin::new(input).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        };
        self.note(&result);
        result
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(input) = &mut self.input else {
            return Poll::Ready(Ok(()));
        };
        let result = ready!(Pin::new(input).poll_shutdown(cx));
        // Only closing the pipe tells ssh that no more input comes. The other
        // direction stays open.
        self.input = None;
        Poll::Ready(result)
    }
}

/// Reads ssh's error output until ssh closes it, and returns the end of it. An
/// unread pipe that fills up would block ssh, and with it the tunnel. Sends on
/// `login` when ssh reports that it has logged in, and drops it if ssh ends first.
async fn drain_stderr(mut stderr: ChildStderr, login: oneshot::Sender<()>) -> Vec<u8> {
    let mut login = Some(login);
    let mut tail = Vec::new();
    let mut bytes = [0; 1024];
    while let Ok(n @ 1..) = stderr.read(&mut bytes).await {
        tail.extend_from_slice(&bytes[..n]);
        tail.drain(..tail.len().saturating_sub(STDERR_TAIL_BYTES));
        // A server's greeting may contain the same words. ssh prints it only
        // after checking the host key, so at worst the connection counts as
        // open and ends at once.
        if let Some(login) = login.take_if(|_| {
            String::from_utf8_lossy(&tail)
                .lines()
                .any(|line| line.starts_with(LOGGED_IN))
        }) {
            let _ = login.send(());
        }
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
    /// The private folder's own name, without the folders above it.
    folder: String,
    host: Ipv4Addr,
    port: String,
    user: String,
}
impl Secrets {
    /// The last line ssh printed about why it ended, without addresses, users
    /// or file paths.
    fn last_line(&self, stderr: &str) -> String {
        let line = stderr.lines().rfind(|line| {
            !line.trim().is_empty() && !NOT_A_REASON.iter().any(|start| line.starts_with(start))
        });
        let mut words: Vec<_> = line
            .unwrap_or("no error output")
            .split_whitespace()
            .collect();
        // The private folder's path can contain spaces, so it's removed as a
        // whole: from its first word to the one with the folder's own name.
        if let Some(end) = words.iter().position(|word| word.contains(&self.folder)) {
            let start = words.iter().position(|word| word.contains(['/', '\\']));
            words.splice(start.unwrap_or(end)..=end, ["***"]);
        }
        words
            .into_iter()
            .map(|word| self.redact(word))
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn redact(&self, word: &str) -> String {
        let name = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && !"/~_".contains(c));
        let address = name.replace(['[', ']'], "");
        let secret = name == self.user
            || name == self.port
            || name.contains(['/', '\\', '~', '@'])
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
/// or the runner closed it.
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
    // ssh reports success only when the far end closed the connection, as the
    // runner does after a job's last record.
    if status.as_ref().is_ok_and(ExitStatus::success) {
        return;
    }
    let status = status.map_or_else(|error| error.to_string(), |status| status.to_string());
    let stderr = secrets.last_line(&stderr_tail(drain).await);
    tracing::warn!(job_id = %job, step = "tunnel", status, stderr, "SSH tunnel ended");
}

pub(super) async fn connect(
    job: Uuid,
    lease: &Lease,
    key: &SigningKey,
) -> Result<Box<dyn Duplex>, Error> {
    let runtime = Runtime::new(&std::env::temp_dir(), key).map_err(|_| Error::Connect)?;
    connect_runtime(job, lease, runtime, Command::new(ssh_program()))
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
    command
        // Without a command or a terminal, ssh carries this one connection over
        // its input and output and ends with it. It needs no socket file, which
        // ssh can't offer on Windows. The server sees the same request to open
        // a connection as for a forwarded local port.
        .arg("-W")
        .arg(format!(
            "127.0.0.1:{}",
            lease.runner_port.ok_or(Error::Auth)?
        ))
        .args([
            "-F",
            "none",
            "-o",
            // Reports the login; see `LOGGED_IN`.
            "LogLevel=VERBOSE",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "GlobalKnownHostsFile=none",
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
            "ConnectTimeout=20",
            "-o",
            "ServerAliveInterval=10",
            "-o",
            // Uploads can fill an overloaded uplink's buffers, which delays the
            // replies for longer than a couple of intervals.
            "ServerAliveCountMax=6",
        ])
        .arg("-o")
        .arg(runtime.file_option("UserKnownHostsFile", "known_hosts"))
        .arg("-o")
        .arg(runtime.file_option("IdentityFile", "identity"))
        .arg("-p")
        .arg(endpoint.port().to_string())
        .arg("-l")
        .arg(&ssh.user)
        .arg(endpoint.ip().to_string())
        .env_remove("SSH_AUTH_SOCK")
        .env_remove("SSH_AGENT_PID")
        .env_remove("SUBC_LAUNCH_NONCE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|error| {
        tracing::warn!(job_id = %job, step = "tunnel", error = %error.kind(), "ssh could not be started");
        Error::Connect
    })?;
    let input = child.stdin.take();
    let output = child.stdout.take().expect("stdout is piped");
    let (login, logged_in) = oneshot::channel();
    let drain = tokio::spawn(drain_stderr(
        child.stderr.take().expect("stderr is piped"),
        login,
    ));
    runtime.child = Some(child);
    if tokio::time::timeout(LOGIN_LIMIT, logged_in)
        .await
        .map_err(|_| Error::Connect)?
        .is_err()
    {
        let stderr = stderr_tail(drain).await;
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
    let secrets = Secrets {
        folder: runtime
            .root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        host: *endpoint.ip(),
        port: endpoint.port().to_string(),
        user: ssh.user.clone(),
    };
    let (close, closed) = oneshot::channel();
    tokio::spawn(watch_tunnel(
        job,
        runtime.child.take().expect("ssh is running"),
        drain,
        secrets,
        closed,
    ));
    Ok(Pipe {
        input,
        output,
        broken: false,
        close: Some(close),
        _runtime: runtime,
    })
}

#[cfg(test)]
pub(super) mod tests;
