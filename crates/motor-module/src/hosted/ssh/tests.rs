use super::*;
use cortexkit_test_support::ScratchDir;
#[cfg(unix)]
use tokio::{io::AsyncWriteExt, net::TcpListener};

fn runtime(key: &SigningKey) -> Runtime {
    Runtime::new(&cortexkit_test_support::scratch_root(), key).unwrap()
}
#[cfg(unix)]
async fn tunnel(lease: &Lease, key: &SigningKey) -> Pipe {
    connect_runtime(
        Uuid::nil(),
        lease,
        runtime(key),
        Command::new(ssh_program()),
    )
    .await
    .unwrap()
}
#[cfg(unix)]
async fn soon<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .unwrap_or_else(|_| panic!("{what}"))
}

#[cfg(unix)]
pub(crate) struct Sshd {
    _scratch: ScratchDir,
    pub endpoint: String,
    pub host_key: String,
    pub user: String,
    authorized: PathBuf,
    _child: Child,
}
#[cfg(unix)]
impl Sshd {
    pub(crate) async fn new() -> Self {
        let scratch = ScratchDir::new("boat-sshd");
        let key = ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
            .unwrap();
        let host = scratch.join("host");
        create_private(&host)
            .unwrap()
            .write_all(key.to_openssh(ssh_key::LineEnding::LF).unwrap().as_bytes())
            .unwrap();
        let user = String::from_utf8(
            std::process::Command::new("id")
                .arg("-un")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let authorized = scratch.join("authorized_keys");
        fs::write(&authorized, "").unwrap();
        let config = scratch.join("sshd_config");
        // A free port found by binding to port 0 can be taken by a parallel test
        // before sshd binds it, so try a fresh port when sshd reports that one.
        let mut attempts = 0;
        let (port, child) = loop {
            attempts += 1;
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            fs::write(&config, format!("Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nPidFile {}\nLogLevel ERROR\nAllowUsers {user}\n", host.display(), authorized.display(), scratch.join("pid").display())).unwrap();
            let mut child = Command::new("/usr/sbin/sshd")
                .args(["-D", "-e", "-f"])
                .arg(&config)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let exited = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        let mut message = String::new();
                        child
                            .stderr
                            .take()
                            .unwrap()
                            .read_to_string(&mut message)
                            .await
                            .unwrap();
                        return Some((status, message));
                    }
                    if tokio::net::TcpStream::connect(("127.0.0.1", port))
                        .await
                        .is_ok()
                    {
                        return None;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            match exited {
                None => break (port, child),
                Some((_, message))
                    if attempts < 5 && message.contains("Address already in use") => {}
                Some((status, message)) => panic!("sshd fixture exited {status}: {message}"),
            }
        };
        Self {
            endpoint: format!("127.0.0.1:{port}"),
            host_key: key.public_key().to_openssh().unwrap(),
            user,
            authorized,
            _scratch: scratch,
            _child: child,
        }
    }
    pub(crate) fn authorize(&self, key: &SigningKey, port: u16) {
        self.authorize_public(
            &motor_lease::RequesterJwk::from_key(&key.verifying_key()),
            port,
        );
    }
    pub(crate) fn authorize_public(&self, jwk: &motor_lease::RequesterJwk, port: u16) {
        let key = jwk.verifying_key().unwrap();
        let public = ssh_key::PublicKey::from(ssh_key::public::Ed25519PublicKey(key.to_bytes()));
        fs::write(&self.authorized, format!("restrict,port-forwarding,command=\"/bin/false\",permitopen=\"127.0.0.1:{port}\" {}\n", public.to_openssh().unwrap())).unwrap();
    }
    pub(crate) fn lease(&self, port: u16) -> Lease {
        serde_json::from_value(serde_json::json!({
            "provider":"boat", "ssh":{"endpoint":self.endpoint,"host_key":self.host_key,"user":self.user}, "runner_port":port,
            "lease_id":"fixture", "job_id":motor_protocol::Uuid::now_v7(), "placement":{"host":"boat:test", "vm":"test"},
            "job_token":"unused", "token_expires_at_ms":u64::MAX, "max_s":30,"reserved_vcpu_ms":60000
        })).unwrap()
    }
}

/// The server that a lease names on Windows. `connect` doesn't contact it in
/// tests there, so nothing has to run behind the address.
#[cfg(windows)]
pub(crate) struct Sshd {
    pub(crate) endpoint: String,
    pub(crate) host_key: String,
    pub(crate) user: String,
}
#[cfg(windows)]
impl Sshd {
    pub(crate) async fn new() -> Self {
        use std::sync::atomic::{AtomicU16, Ordering};
        // Tests tell the machines apart by their addresses.
        static NEXT: AtomicU16 = AtomicU16::new(1);
        let key = ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
            .unwrap();
        Self {
            endpoint: format!("127.0.0.1:{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            host_key: key.public_key().to_openssh().unwrap(),
            user: "test".into(),
        }
    }
    pub(crate) fn authorize_public(&self, _: &motor_lease::RequesterJwk, _: u16) {}
}

#[test]
fn lease_identity_is_private_and_removed_on_drop_and_failure() {
    let runtime = runtime(&SigningKey::from_bytes(&[9; 32]));
    let root = runtime.root.clone();
    crate::local_files::test_support::assert_private(&root);
    crate::local_files::test_support::assert_private(&root.join("identity"));
    let identity = ssh_key::PrivateKey::read_openssh_file(&root.join("identity")).unwrap();
    assert_eq!(
        identity.public_key().key_data().ed25519().unwrap().as_ref(),
        SigningKey::from_bytes(&[9; 32]).verifying_key().as_bytes()
    );
    assert!(runtime.write("identity", b"overwrite").is_err());
    drop(runtime);
    assert!(!root.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn pinned_forward_echo_and_identity_cleanup_after_run_and_key_mismatch() {
    let server = Sshd::new().await;
    let key = SigningKey::from_bytes(&[5; 32]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    server.authorize(&key, port);
    let lease = server.lease(port);
    let echo = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 4];
        socket.read_exact(&mut bytes).await.unwrap();
        socket.write_all(&bytes).await.unwrap();
    });
    let mut pipe = tunnel(&lease, &key).await;
    let root = pipe._runtime.root.clone();
    pipe.write_all(b"echo").await.unwrap();
    let mut bytes = [0; 4];
    pipe.read_exact(&mut bytes).await.unwrap();
    assert_eq!(&bytes, b"echo");
    echo.await.unwrap();
    drop(pipe);
    assert!(!root.exists());
    let wrong = Sshd::new().await;
    let mut lease = lease;
    lease.ssh.as_mut().unwrap().host_key = wrong.host_key.clone();
    let runtime = runtime(&key);
    let root = runtime.root.clone();
    let asked = std::time::Instant::now();
    assert_eq!(
        connect_runtime(Uuid::nil(), &lease, runtime, Command::new(ssh_program()))
            .await
            .err(),
        Some(Error::SshKey)
    );
    assert!(
        asked.elapsed() < LOGIN_LIMIT / 2,
        "a wrong key is reported at once"
    );
    assert!(!root.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn private_folder_may_have_spaces_quotes_and_a_percent_sign_in_its_path() {
    let server = Sshd::new().await;
    let key = SigningKey::from_bytes(&[4; 32]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    server.authorize(&key, port);
    let parent = ScratchDir::new("boat-temp");
    let parent = parent.join("Ana O'Brien Pérez 100%");
    fs::create_dir(&parent).unwrap();
    let runtime = Runtime::new(&parent, &key).unwrap();
    connect_runtime(
        Uuid::nil(),
        &server.lease(port),
        runtime,
        Command::new(ssh_program()),
    )
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn ending_the_input_keeps_the_replies_and_a_finished_connection_logs_nothing() {
    let logs = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(logs.clone());
    let server = Sshd::new().await;
    let key = SigningKey::from_bytes(&[3; 32]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    server.authorize(&key, port);
    let mut pipe = tunnel(&server.lease(port), &key).await;
    let (mut far, _) = listener.accept().await.unwrap();
    pipe.write_all(b"request").await.unwrap();
    pipe.shutdown().await.unwrap();
    assert_eq!(
        pipe.write(b"more").await.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    let mut request = Vec::new();
    soon(
        "the far end must see the end",
        far.read_to_end(&mut request),
    )
    .await
    .unwrap();
    assert_eq!(request, b"request");
    far.write_all(b"reply").await.unwrap();
    drop(far);
    let mut reply = Vec::new();
    soon("the reply must arrive", pipe.read_to_end(&mut reply))
        .await
        .unwrap();
    assert_eq!(reply, b"reply");
    // The task that owns ssh ends, and drops its receiver, once it has decided
    // whether to log.
    soon("ssh must end", pipe.close.as_mut().unwrap().closed()).await;
    assert!(!logs.text().contains("SSH tunnel ended"), "{}", logs.text());
}

#[cfg(unix)]
#[tokio::test]
async fn refused_forward_ends_the_connection_at_once_and_logs_the_cause() {
    let logs = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(logs.clone());
    let server = Sshd::new().await;
    let key = SigningKey::from_bytes(&[2; 32]);
    server.authorize(&key, 9);
    let mut pipe = tunnel(&server.lease(10), &key).await;
    let asked = std::time::Instant::now();
    assert_eq!(
        soon("the refusal must arrive", pipe.read(&mut [0; 1]))
            .await
            .unwrap(),
        0
    );
    assert!(asked.elapsed() < LOGIN_LIMIT / 2);
    let line = logged(&logs, "SSH tunnel ended").await;
    assert!(line.contains("administratively prohibited"), "{line}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_full_upload_waits_for_the_network_and_does_not_hold_up_replies() {
    const UPLOAD: usize = 64 << 20;
    let server = Sshd::new().await;
    let key = SigningKey::from_bytes(&[1; 32]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    server.authorize(&key, port);
    let pipe = tunnel(&server.lease(port), &key).await;
    let (mut far, _) = listener.accept().await.unwrap();
    let (mut output, mut input) = tokio::io::split(pipe);
    let written = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = written.clone();
    let mut upload = tokio::spawn(async move {
        let block = vec![7; 64 << 10];
        while count.load(std::sync::atomic::Ordering::SeqCst) < UPLOAD {
            input.write_all(&block).await.unwrap();
            count.fetch_add(block.len(), std::sync::atomic::Ordering::SeqCst);
        }
        input.shutdown().await.unwrap();
        input
    });
    // The far end reads nothing yet, so the upload must come to a halt.
    let mut before = 0;
    soon("the upload must halt", async {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now = written.load(std::sync::atomic::Ordering::SeqCst);
            if now > 0 && now == before {
                break;
            }
            before = now;
        }
    })
    .await;
    assert!(before < UPLOAD, "writes are held back, not collected");
    far.write_all(b"reply").await.unwrap();
    let mut reply = [0; 5];
    soon(
        "replies pass a halted upload",
        output.read_exact(&mut reply),
    )
    .await
    .unwrap();
    assert_eq!(&reply, b"reply");
    let mut received = 0;
    let mut block = vec![0; 1 << 20];
    soon("the upload must go on", async {
        while let n @ 1.. = far.read(&mut block).await.unwrap() {
            received += n;
        }
    })
    .await;
    soon("the upload must end", &mut upload).await.unwrap();
    assert_eq!(received, UPLOAD);
}

#[test]
fn cloud_boat_requester_openssh_public_key_matches_client_identity() {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../motor-lease/contracts/cloud/boat-lease.json"
    ))
    .unwrap();
    let seed = vector["requester"]["test_only_seed_hex"]
        .as_str()
        .unwrap()
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|bytes| u8::from_str_radix(std::str::from_utf8(bytes).unwrap(), 16).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let runtime = runtime(&SigningKey::from_bytes(&seed));
    let identity = ssh_key::PrivateKey::read_openssh_file(&runtime.root.join("identity")).unwrap();
    assert_eq!(
        identity.public_key().to_openssh().unwrap(),
        vector["requester"]["openssh"].as_str().unwrap()
    );
}

fn lease_to(job: Uuid) -> Lease {
    let key = ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    serde_json::from_value(serde_json::json!({
        "provider":"boat", "ssh":{"endpoint":"192.0.2.7:2222","host_key":key,"user":"boatuser"}, "runner_port":7000,
        "lease_id":"fixture", "job_id":job, "placement":{"host":"boat:test", "vm":"test"},
        "job_token":"unused", "token_expires_at_ms":u64::MAX, "max_s":30,"reserved_vcpu_ms":60000
    }))
    .unwrap()
}

/// Opens a tunnel through a fake ssh that reports its login and runs `script`,
/// with `$DIR` set to the tunnel's private folder. The script's input and
/// output are the far end of the connection.
#[cfg(unix)]
async fn fake_tunnel(job: Uuid, script: &str) -> (Pipe, PathBuf) {
    let runtime = runtime(&SigningKey::from_bytes(&[6; 32]));
    let root = runtime.root.clone();
    let mut ssh = Command::new("/bin/sh");
    ssh.env("DIR", &root)
        .arg("-c")
        .arg(format!(
            r#"echo "Authenticated to 192.0.2.7 ([192.0.2.7]:2222) using \"publickey\"." >&2
            {script}"#
        ))
        .arg("ssh");
    let pipe = connect_runtime(job, &lease_to(job), runtime, ssh)
        .await
        .unwrap();
    (pipe, root)
}

async fn logged(logs: &crate::logging::Captured, expected: &str) -> String {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(line) = logs.text().lines().find(|line| line.contains(expected)) {
                return line.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {expected:?} in {}", logs.text()))
}

#[cfg(unix)]
#[tokio::test]
async fn lost_tunnel_logs_its_exit_and_last_error_without_blocking_on_stderr() {
    let logs = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(logs.clone());
    // The caller may see the broken connection before ssh has exited.
    for drop_pipe_first in [false, true] {
        let job = Uuid::now_v7();
        // Far more error output than a pipe holds. An unread pipe would keep
        // this ssh from ever reaching its exit, which it does once "written"
        // or the whole folder is gone.
        let (mut pipe, root) = fake_tunnel(
            job,
            r#"yes "debug noise" | head -c 1000000 >&2
            touch "$DIR/written"
            while [ -e "$DIR/written" ]; do sleep 0.02; done
            exec >&-
            sleep 0.1
            echo "Load key $DIR/identity: boatuser@192.0.2.7 port 2222:" \
                "Timeout, server 192.0.2.7 not responding." >&2
            echo "Transferred: sent 3616, received 3272 bytes, in 1.9 seconds" >&2
            echo "Bytes per second: sent 1872.7, received 1694.6" >&2
            exit 255"#,
        )
        .await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while !root.join("written").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ssh must not block on its error output");
        assert!(!logs.text().contains(&job.to_string()));
        fs::remove_file(root.join("written")).unwrap();
        assert_eq!(pipe.read(&mut [0; 1]).await.unwrap(), 0);
        let held = (!drop_pipe_first).then_some(pipe);
        let line = logged(&logs, &job.to_string()).await;
        assert!(line.contains("WARN") && line.contains("SSH tunnel ended"));
        assert!(line.contains("exit status: 255"), "{line}");
        assert!(
            line.contains("Timeout, server *** not responding."),
            "{line}"
        );
        for secret in ["192.0.2.7", "2222", "boatuser", "motor-boat-", "identity"] {
            assert!(!line.contains(secret), "{secret}: {line}");
        }
        assert_eq!(logs.text().matches(&job.to_string()).count(), 1);
        drop(held);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn closing_the_tunnel_stops_ssh_without_a_log_line() {
    let logs = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(logs.clone());
    let (pipe, root) = fake_tunnel(
        Uuid::now_v7(),
        r#"echo $$ > "$DIR/pid.tmp"; mv "$DIR/pid.tmp" "$DIR/pid"; exec sleep 600"#,
    )
    .await;
    let pid = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(pid) = fs::read_to_string(root.join("pid")) {
                return pid.trim().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    drop(pipe);
    assert!(!root.exists());
    tokio::time::timeout(Duration::from_secs(30), async {
        // Signal 0 only checks that the process still exists.
        while std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closing the tunnel must stop ssh");
    assert!(!logs.text().contains("SSH tunnel ended"), "{}", logs.text());
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn ssh_that_never_logs_in_is_given_up_after_the_limit() {
    let runtime = runtime(&SigningKey::from_bytes(&[8; 32]));
    let root = runtime.root.clone();
    let mut ssh = Command::new("/bin/sh");
    ssh.args(["-c", "exec sleep 600", "ssh"]);
    let asked = tokio::time::Instant::now();
    let job = Uuid::nil();
    assert_eq!(
        connect_runtime(job, &lease_to(job), runtime, ssh)
            .await
            .err(),
        Some(Error::Connect)
    );
    assert_eq!(asked.elapsed().as_secs(), LOGIN_LIMIT.as_secs());
    assert!(!root.exists());
}

#[tokio::test]
async fn a_missing_ssh_program_is_a_failed_connection_and_named_in_the_log() {
    let logs = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(logs.clone());
    let runtime = runtime(&SigningKey::from_bytes(&[8; 32]));
    let ssh = Command::new(runtime.root.join("no-ssh-here"));
    let job = Uuid::now_v7();
    assert_eq!(
        connect_runtime(job, &lease_to(job), runtime, ssh)
            .await
            .err(),
        Some(Error::Connect)
    );
    let line = logged(&logs, &job.to_string()).await;
    assert!(line.contains("ssh could not be started"), "{line}");
    assert!(!line.contains("no-ssh-here"), "{line}");
}

#[test]
fn ssh_is_looked_for_in_absolute_folders_of_the_search_path_only() {
    let scratch = ScratchDir::new("boat-find-unix-ssh");
    let folder = scratch.join("bin");
    fs::create_dir(&folder).unwrap();
    let path = ["relative".into(), scratch.join("missing"), folder.clone()];
    assert_eq!(find_unix_ssh(&path), None);
    fs::write(folder.join("ssh"), "").unwrap();
    assert_eq!(find_unix_ssh(&path), Some(folder.join("ssh")));
}

#[test]
fn windows_ssh_comes_from_the_search_path_then_windows_then_git() {
    let scratch = ScratchDir::new("boat-find-ssh");
    let program = |path: &[&str]| {
        let file = path.iter().fold(scratch.to_path_buf(), |p, s| p.join(s));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "").unwrap();
        file
    };
    let folder = |file: &Path| file.parent().unwrap().to_owned();
    let system = scratch.join("Windows");
    let empty = scratch.join("empty");
    let git = program(&["Git", "cmd", "git.exe"]);
    let inner_git = program(&["Git", "mingw64", "bin", "git.exe"]);
    let path = [empty.clone(), folder(&git)];
    assert_eq!(find_windows_ssh(&path, Some(&system)), None);
    let beside_git = program(&["Git", "usr", "bin", "ssh.exe"]);
    assert_eq!(
        find_windows_ssh(&path, Some(&system)),
        Some(beside_git.clone())
    );
    assert_eq!(
        find_windows_ssh(&[folder(&inner_git)], None),
        Some(beside_git)
    );
    let windows = program(&["Windows", "System32", "OpenSSH", "ssh.exe"]);
    assert_eq!(find_windows_ssh(&path, Some(&system)), Some(windows));
    let own = program(&["own", "ssh.exe"]);
    let path = ["relative".into(), empty, folder(&git), folder(&own)];
    assert_eq!(find_windows_ssh(&path, Some(&system)), Some(own));
}

#[test]
fn log_line_names_the_cause_without_any_part_of_the_private_folders_path() {
    let secrets = Secrets {
        folder: "motor-boat-abc".into(),
        host: Ipv4Addr::new(192, 0, 2, 7),
        port: "2222".into(),
        user: "boatuser".into(),
    };
    let ended = "Transferred: sent 1, received 1 bytes, in 1.9 seconds\r\n\
                 Bytes per second: sent 1.0, received 1.0\r\n";
    for (printed, expected) in [
        ("", "no error output"),
        (
            "Authenticated to 192.0.2.7 ([192.0.2.7]:2222) using \"publickey\".\r\n",
            "no error output",
        ),
        (
            "Connection to 192.0.2.7 closed by remote host.\r\n",
            "Connection to *** closed by remote host.",
        ),
        (
            "channel 0: open failed: connect failed: Connection refused\r\n\
             stdio forwarding failed\r\n",
            "channel 0: open failed: connect failed: Connection refused",
        ),
        (
            "Load key \"C:/Users/Ana Maria P\\303\\251rez/AppData/Local/Temp/motor-boat-abc/identity\": Permission denied\r\n",
            "Load key *** Permission denied",
        ),
        (
            "Load key \"C:\\\\Users\\\\Ana Maria Perez\\\\Temp\\\\motor-boat-abc\\\\identity\": bad permissions\r\n",
            "Load key *** bad permissions",
        ),
    ] {
        assert_eq!(secrets.last_line(&format!("{printed}{ended}")), expected);
    }
}
