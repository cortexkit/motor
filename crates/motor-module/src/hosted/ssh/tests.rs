use super::*;
use cortexkit_test_support::ScratchDir;
use tokio::net::TcpListener;

pub(crate) struct Sshd {
    _scratch: ScratchDir,
    pub endpoint: String,
    pub host_key: String,
    pub user: String,
    authorized: PathBuf,
    _child: Child,
}
impl Sshd {
    pub(crate) async fn new() -> Self {
        let scratch = ScratchDir::new("boat-sshd");
        let key = ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
            .unwrap();
        let host = scratch.join("host");
        use std::os::unix::fs::PermissionsExt;
        fs::write(
            &host,
            key.to_openssh(ssh_key::LineEnding::LF).unwrap().as_bytes(),
        )
        .unwrap();
        fs::set_permissions(&host, fs::Permissions::from_mode(0o600)).unwrap();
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

#[test]
fn lease_identity_is_private_and_removed_on_drop_and_failure() {
    use std::os::unix::fs::PermissionsExt;
    let runtime = Runtime::new(&SigningKey::from_bytes(&[9; 32])).unwrap();
    let root = runtime.root.clone();
    assert_eq!(
        fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(root.join("identity"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let identity = ssh_key::PrivateKey::read_openssh_file(&root.join("identity")).unwrap();
    assert_eq!(
        identity.public_key().key_data().ed25519().unwrap().as_ref(),
        SigningKey::from_bytes(&[9; 32]).verifying_key().as_bytes()
    );
    assert!(runtime.write("identity", b"overwrite").is_err());
    drop(runtime);
    assert!(!root.exists());
}

#[tokio::test]
async fn pinned_forward_echo_and_identity_cleanup_after_run_and_key_mismatch() {
    use tokio::io::AsyncWriteExt;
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
    let runtime = Runtime::new(&key).unwrap();
    let root = runtime.root.clone();
    let mut pipe = connect_runtime(Uuid::nil(), &lease, runtime, Command::new("ssh"))
        .await
        .unwrap();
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
    let runtime = Runtime::new(&key).unwrap();
    let root = runtime.root.clone();
    assert_eq!(
        connect_runtime(Uuid::nil(), &lease, runtime, Command::new("ssh"))
            .await
            .err(),
        Some(Error::SshKey)
    );
    assert!(!root.exists());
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
    let runtime = Runtime::new(&SigningKey::from_bytes(&seed)).unwrap();
    let identity = ssh_key::PrivateKey::read_openssh_file(&runtime.root.join("identity")).unwrap();
    assert_eq!(
        identity.public_key().to_openssh().unwrap(),
        vector["requester"]["openssh"].as_str().unwrap()
    );
}

/// Opens a tunnel through a fake ssh that runs `script`, with `$DIR` set to
/// the tunnel's private folder. The test holds the far end of the forward.
async fn fake_tunnel(job: Uuid, script: &str) -> (Pipe, UnixStream, PathBuf) {
    let runtime = Runtime::new(&SigningKey::from_bytes(&[6; 32])).unwrap();
    let root = runtime.root.clone();
    let listener = tokio::net::UnixListener::bind(root.join("forward")).unwrap();
    let key = ssh_key::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    let lease = serde_json::from_value(serde_json::json!({
        "provider":"boat", "ssh":{"endpoint":"192.0.2.7:2222","host_key":key,"user":"boatuser"}, "runner_port":7000,
        "lease_id":"fixture", "job_id":job, "placement":{"host":"boat:test", "vm":"test"},
        "job_token":"unused", "token_expires_at_ms":u64::MAX, "max_s":30,"reserved_vcpu_ms":60000
    }))
    .unwrap();
    let mut ssh = Command::new("/bin/sh");
    ssh.env("DIR", &root).args(["-c", script, "ssh"]);
    let pipe = connect_runtime(job, &lease, runtime, ssh).await.unwrap();
    let (far, _) = listener.accept().await.unwrap();
    (pipe, far, root)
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
        let (mut pipe, far, root) = fake_tunnel(
            job,
            r#"yes "debug noise" | head -c 1000000 >&2
            touch "$DIR/written"
            while [ -e "$DIR/written" ]; do sleep 0.02; done
            echo "Load key $DIR/identity: boatuser@192.0.2.7 port 2222:" \
                "Timeout, server 192.0.2.7 not responding." >&2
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
        drop(far);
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

#[tokio::test]
async fn closing_the_tunnel_stops_ssh_without_a_log_line() {
    let logs = crate::logging::Captured::default();
    let _guard = crate::logging::scoped(logs.clone());
    let (pipe, _far, root) = fake_tunnel(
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
