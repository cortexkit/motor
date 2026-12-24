use super::{claims, event, scratch, JOB};
use crate::broker::Heartbeats;
use crate::config::{HostSettings, LocalPlatform, LocalRunnerSettings};
use crate::helper::Control;
use crate::server::{read_frame, serve, unix_ms, write_frame, Runtime};
use crate::state::{Error, Host, Refusal};
use crate::store::SqliteJournal;
use anyhow::Result;
use ed25519_dalek::SigningKey;
use motor_lease::fake::{FakeBroker, FakeConfig};
use motor_lease::{base64url, sign_token, Claims, Purpose, RequesterJwk};
use motor_protocol::{Frame, Outcome, PathMapping, TenantEventKind};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

mod heartbeats;
mod holds;

const OTHER: &str = "acct:01ARZ3NDEKTSV4RRFFQ69G5FAW";

struct Runner {
    peers: mpsc::UnboundedSender<(u32, UnixStream)>,
    status: Mutex<Result<Value, &'static str>>,
    status_reads: AtomicUsize,
}

impl Control for Runner {
    fn relay(&self, _: &str, port: u32) -> Result<UnixStream> {
        assert!(matches!(port, 52 | 53));
        let (host, peer) = UnixStream::pair()?;
        self.peers.send((port, peer))?;
        Ok(host)
    }
    fn admin(&self, _: &str, request: &Value) -> Result<Value> {
        assert_eq!(*request, json!({"op":"status"}));
        self.status_reads.fetch_add(1, Ordering::Relaxed);
        self.status
            .lock()
            .unwrap()
            .clone()
            .map_err(anyhow::Error::msg)
    }
    fn adopt(&self, _: &str) -> Result<bool> {
        panic!("local runner is not adopted by the helper")
    }
    fn wake(&self, _: &str, _: Option<u64>) -> Result<u64> {
        panic!("local runner is not woken by the helper")
    }
    fn quota(&self, _: &str, _: u32) -> Result<()> {
        panic!("local runner owns slot sizing")
    }
    fn suspend(&self, _: &str) -> Result<()> {
        panic!("local runner is not suspended by the helper")
    }
    fn online_cpus(&self) -> Result<u32> {
        panic!("local runner owns CPU sizing")
    }
    fn available_bytes(&self) -> Result<u64> {
        panic!("local runner is not probed for host storage")
    }
    fn host_available_mib(&self) -> Result<u64> {
        panic!("local runner owns VM memory sizing")
    }
    fn capacity(&self) -> Result<crate::capacity::Capacity> {
        panic!("local runner has no host capacity file")
    }
}

struct Fixture {
    runtime: Arc<Runtime>,
    runner: Arc<Runner>,
    peers: mpsc::UnboundedReceiver<(u32, UnixStream)>,
    claims: Claims,
    broker_key: SigningKey,
    requester: SigningKey,
    _scratch: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self::with_platform(LocalPlatform::native().unwrap())
    }

    fn with_platform(platform: LocalPlatform) -> Self {
        let scratch = scratch();
        let mut claims = claims(JOB);
        claims.iat = unix_ms() / 1000;
        claims.exp = claims.iat + 300;
        claims.placement.vm = None;
        claims.vcpus = 4;
        claims.mem_mib = 6144;
        claims.platform = platform.as_str().into();
        // A fixed-size VM should ignore even a burst that Linux will reject.
        claims.mem_burst_mib = Some(9999);
        let requester = SigningKey::from_bytes(&[3; 32]);
        claims.cnf.jkt = RequesterJwk::from_key(&requester.verifying_key())
            .thumbprint()
            .unwrap();
        let broker_key = SigningKey::from_bytes(&[1; 32]);
        let broker = FakeBroker::new(
            "local-runner-test",
            FakeConfig {
                worker_bearer: "test".into(),
                subject: claims.sub.clone(),
                placement: claims.placement.clone(),
                endpoint: "https://unused.invalid".into(),
                endpoint_spki_sha256: base64url(&[0; 32]),
                kid: "key".into(),
                signing_key: broker_key.clone(),
                announced_keys: vec![],
            },
        )
        .unwrap();
        let (journal, snapshot) = SqliteJournal::open(scratch.path()).unwrap();
        let mut host = Host::new(BTreeMap::new(), snapshot, Box::new(journal));
        host.settings = HostSettings::LocalRunner(LocalRunnerSettings {
            platform,
            accounts: vec![claims.sub.clone(), claims.sub.replace("acct:", "org:")],
            job_channel: scratch.path().join("jobs"),
            event_channel: scratch.path().join("events"),
            admin_channel: scratch.path().join("admin"),
            report_reservation: false,
        });
        // Even when the host storage latch is set, local admission must not
        // probe storage or refuse the job on storage grounds.
        host.enforce_storage();
        let (sender, peers) = mpsc::unbounded_channel();
        let runner = Arc::new(Runner {
            peers: sender,
            status: Mutex::new(Ok(Value::Null)),
            status_reads: AtomicUsize::new(0),
        });
        let runtime = Runtime::new("host".into(), host, runner.clone());
        runtime
            .keys
            .write()
            .unwrap()
            .refresh(Ok(broker.jwks()))
            .unwrap();
        Self {
            runtime,
            runner,
            peers,
            claims,
            broker_key,
            requester,
            _scratch: scratch,
        }
    }

    fn set_memory(&self, memory: u64) {
        self.reply(json!({"ok":true,"status":{
            "slots_total":2, "slots_free":2, "vm_vcpus":4, "vm_memory_mib":memory,
            "draining":false, "warm":[],
        }}));
    }

    fn reply(&self, reply: Value) {
        *self.runner.status.lock().unwrap() = Ok(reply);
    }

    fn authenticate(&self, claims: &Claims) -> Result<Claims, crate::server::AuthRefusal> {
        let token = sign_token(claims, "key", &self.broker_key).unwrap();
        let jwk = RequesterJwk::from_key(&self.requester.verifying_key());
        self.runtime.authenticate(&token, &jwk, claims.iat)
    }

    async fn peer(&mut self, port: u32) -> tokio::net::UnixStream {
        let (observed, peer) = tokio::time::timeout(Duration::from_secs(5), self.peers.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed, port);
        peer.set_nonblocking(true).unwrap();
        tokio::net::UnixStream::from_std(peer).unwrap()
    }
}

#[tokio::test]
async fn unlisted_run_and_attach_are_logged_before_any_runner_connection() {
    let mut f = Fixture::new();
    f.set_memory(6144);
    Heartbeats::new(f.runtime.clone()).step(unix_ms()).unwrap();
    f.claims.sub = OTHER.into();
    let logs = crate::test_logs::Capture::start();
    for purpose in [Purpose::Run, Purpose::Attach] {
        f.claims.purpose = purpose;
        assert_eq!(f.authenticate(&f.claims).unwrap_err().check, "account");
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve(f.runtime.clone(), server));
        assert_eq!(
            super::transport::hello(&mut client, &f.broker_key, &f.requester, &f.claims).await,
            json!({"type":"lease_refused", "reason":"auth"})
        );
        task.await.unwrap().unwrap();
    }
    let count = logs
        .lines()
        .iter()
        .filter(|line| line.contains("lease_refused") && line.contains("check=\"account\""))
        .count();
    assert_eq!(count, 2);
    assert!(f.peers.try_recv().is_err());
    assert!(f.runtime.host.lock().unwrap().snapshot.leases.is_empty());
}

#[test]
fn admission_uses_fixed_vm_sizes_and_refuses_unavailable_capacity() {
    let mut f = Fixture::new();
    let at = unix_ms();
    let missing = f.authenticate(&f.claims).unwrap_err();
    assert_eq!(missing.check, "capacity");
    assert!(matches!(missing.error, Error::Refused(Refusal::Capacity)));

    let mut publisher = Heartbeats::new(f.runtime.clone());
    f.set_memory(6144);
    publisher.step(at).unwrap();
    f.claims.workspace_key_hash = None;
    for purpose in [Purpose::Run, Purpose::Attach] {
        f.claims.purpose = purpose;
        assert!(f.authenticate(&f.claims).is_ok());
        let claims = Claims {
            platform: "windows-x64".into(),
            ..f.claims.clone()
        };
        assert_eq!(f.authenticate(&claims).unwrap_err().check, "platform");
        let claims = Claims {
            vcpus: 3,
            ..f.claims.clone()
        };
        assert_eq!(f.authenticate(&claims).unwrap_err().check, "vcpus");
        let claims = Claims {
            mem_mib: 6145,
            ..f.claims.clone()
        };
        assert_eq!(f.authenticate(&claims).unwrap_err().check, "mem_mib");
    }
    f.set_memory(16_384);
    publisher.step(at + 15_000).unwrap();
    f.claims.mem_mib = 8192;
    f.claims.sub = f.claims.sub.replace("acct:", "org:");
    assert!(f.authenticate(&f.claims).is_ok());
    f.reply(json!({"ok":true,"status":{"vm_vcpus":4}}));
    publisher.step(at + 30_000).unwrap();
    assert_eq!(f.authenticate(&f.claims).unwrap_err().check, "capacity");
    assert!(f.peers.try_recv().is_err());
}

#[tokio::test]
async fn full_runner_refuses_new_run_but_allows_reclaim_and_attach() {
    use super::{transport, JOB2, JOB3};

    tokio::time::timeout(Duration::from_secs(10), async {
        let mut f = Fixture::new();
        let at = unix_ms();
        // Neither lease has reached the runner, so it still reports both slots free.
        f.set_memory(6144);
        Heartbeats::new(f.runtime.clone()).step(at).unwrap();
        {
            let mut host = f.runtime.host.lock().unwrap();
            for job in [JOB, JOB2] {
                host.claim(
                    Claims {
                        jti: job.into(),
                        iat: f.claims.iat - 1,
                        ..f.claims.clone()
                    },
                    at,
                )
                .unwrap();
            }
        }

        for (job, purpose, expected) in [
            (
                JOB3,
                Purpose::Run,
                json!({"type":"lease_refused","reason":"capacity"}),
            ),
            (JOB2, Purpose::Attach, json!({"type":"lease_ok"})),
            (JOB, Purpose::Run, json!({"type":"lease_ok"})),
        ] {
            let claims = Claims {
                jti: job.into(),
                purpose,
                ..f.claims.clone()
            };
            let (mut client, server) = tokio::io::duplex(8192);
            let task = tokio::spawn(serve(f.runtime.clone(), server));
            let challenge =
                transport::hello(&mut client, &f.broker_key, &f.requester, &claims).await;
            let response = transport::respond(&mut client, &f.requester, &claims, challenge).await;
            assert_eq!(response, expected, "{purpose:?} for {job}");
            drop(client);
            let result = task.await.unwrap();
            if job == JOB3 {
                result.unwrap();
            } else {
                // Admitted connections were closed before sending their first frame.
                result.unwrap_err();
            }
        }
        assert!(f.peers.try_recv().is_err());
        assert!(!f
            .runtime
            .host
            .lock()
            .unwrap()
            .snapshot
            .leases
            .contains_key(JOB3));
    })
    .await
    .unwrap();
}

#[test]
fn service_stop_drains_both_purposes_without_persisting_the_drain() {
    let f = Fixture::new();
    f.set_memory(6144);
    let now = unix_ms();
    Heartbeats::new(f.runtime.clone()).step(now).unwrap();
    let mut claims = f.claims.clone();
    {
        let mut host = f.runtime.host.lock().unwrap();
        assert!(host.heartbeat(now, 0, true).free_vcpus > 0);
        let (id, _) = host.claim(claims.clone(), now).unwrap();
        host.delivered(id).unwrap();
        host.close(id).unwrap();
    }
    f.runtime.begin_service_stop(now + 1).unwrap();
    let mut host = f.runtime.host.lock().unwrap();
    let queued = host
        .snapshot
        .outbox
        .iter()
        .find(|r| r.path.ends_with("/heartbeat"))
        .unwrap();
    let heartbeat: motor_lease::Heartbeat = serde_json::from_slice(&queued.body).unwrap();
    assert!(heartbeat.draining);
    assert_eq!(heartbeat.free_vcpus, 0);
    assert_eq!(heartbeat.free_mem_mib, 0);
    assert!(
        !host.snapshot.draining,
        "SCM stop must not set the operator's durable drain"
    );
    claims.purpose = Purpose::Attach;
    assert!(matches!(
        host.claim(claims.clone(), now + 1),
        Err(Error::Refused(Refusal::Capacity))
    ));
    claims.purpose = Purpose::Run;
    claims.jti = uuid::Uuid::now_v7().to_string();
    assert!(matches!(
        host.claim(claims, now + 1),
        Err(Error::Refused(Refusal::Capacity))
    ));
}

async fn tls_loopback(
    runtime: Arc<Runtime>,
) -> (
    tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let server = crate::tls::server_config(
        vec![cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
    )
    .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let client = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await?;
        let stream = tokio_rustls::TlsAcceptor::from(Arc::new(server))
            .accept(tcp)
            .await?;
        serve(runtime, stream).await
    });
    let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    let client = tokio_rustls::TlsConnector::from(Arc::new(client))
        .connect(
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .unwrap();
    (client, task)
}

#[tokio::test]
async fn silent_lifecycle_subscriptions_time_out_and_retry_until_the_runner_replies() {
    let mut f = Fixture::new();
    let logs = crate::test_logs::Capture::start();
    f.runtime.recover().unwrap();

    let boundary = json!({"type":"event_replay","through_seq":0});
    for _ in 0..2 {
        let mut queued = f.peer(53).await;
        // A connect can succeed before the runner accepts it. Give the host
        // no boundary, then try sending it after the host has closed the socket.
        let bytes = tokio::time::timeout(Duration::from_secs(10), queued.read(&mut [0]))
            .await
            .expect("host did not close the event socket after its initial read deadline")
            .unwrap();
        assert_eq!(bytes, 0);
        assert!(write_frame(&mut queued, &boundary).await.is_err());
    }

    let mut events = f.peer(53).await;
    write_frame(&mut events, &boundary).await.unwrap();
    let idle = serde_json::to_value(motor_protocol::Frame::Event(event(
        1,
        TenantEventKind::Idle,
        None,
        None,
    )))
    .unwrap();
    write_frame(&mut events, &idle).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), read_frame(&mut events))
            .await
            .expect("host did not process lifecycle events after reconnecting")
            .unwrap(),
        json!({"type":"ack","event_seq":1})
    );
    let lines = logs.lines();
    let failures: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("tenant_lifecycle_channel_failed"))
        .collect();
    assert_eq!(failures.len(), 1, "{lines:?}");
    assert!(failures[0].starts_with("WARN"), "{lines:?}");
    assert!(
        failures[0].contains("no lifecycle boundary within 5 s; another host process may own the runner's event subscription"),
        "{lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("tenant_lifecycle_channel_recovered"))
            .count(),
        1,
        "{lines:?}"
    );
}

#[tokio::test]
async fn listed_job_relays_over_tls_and_sends_a_usage_report_without_burst() {
    assert_exit_usage(LocalPlatform::native().unwrap(), Outcome::Exit { code: 0 }).await;
}

#[tokio::test]
async fn windows_local_runner_exit_zero_is_reported_as_exit() {
    assert_exit_usage(LocalPlatform::WindowsX64, Outcome::WindowsExit { code: 0 }).await;
}

#[tokio::test]
async fn windows_local_runner_ntstatus_is_reported_as_exit() {
    assert_exit_usage(
        LocalPlatform::WindowsX64,
        Outcome::WindowsExit { code: 0xC000_0005 },
    )
    .await;
}

async fn assert_exit_usage(platform: LocalPlatform, outcome: Outcome) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut f = Fixture::with_platform(platform);
        f.set_memory(16_384);
        f.claims.mem_mib = 8192;
        f.runtime.recover().unwrap();
        let mut events = f.peer(53).await;
        write_frame(&mut events, &json!({"type":"event_replay","through_seq":0})).await.unwrap();
        Heartbeats::new(f.runtime.clone()).step(unix_ms()).unwrap();

        let (mut client, task) = tls_loopback(f.runtime.clone()).await;
        let challenge = super::transport::hello(&mut client, &f.broker_key, &f.requester, &f.claims).await;
        assert_eq!(super::transport::respond(&mut client, &f.requester, &f.claims, challenge).await, json!({"type":"lease_ok"}));
        let hello = json!({"type":"hello","protocol_version":1});
        write_frame(&mut client, &hello).await.unwrap();
        let mut job = f.peer(52).await;
        let verified = read_frame(&mut job).await.unwrap();
        assert_eq!(verified["type"], "verified_lease");
        assert_eq!(verified["mem_mib"], 8192);
        assert_eq!(verified["vcpus"], 4);
        assert_eq!(verified["workspace_key_hash"], json!(f.claims.workspace_key_hash));
        assert!(verified.get("mem_burst_mib").is_none());
        assert_eq!(read_frame(&mut job).await.unwrap(), hello);
        // Capabilities of the runner reach the client unchanged.
        let reply = json!({"type":"hello","protocol_version":1,"dependency_deltas":true});
        write_frame(&mut job, &reply).await.unwrap();
        assert_eq!(read_frame(&mut client).await.unwrap(), reply);
        let run = json!({"type":"run", "job_id":JOB});
        write_frame(&mut client, &run).await.unwrap();
        assert_eq!(read_frame(&mut job).await.unwrap(), run);

        for (seq, kind) in [(1, TenantEventKind::Admitted), (2, TenantEventKind::Started)] {
            let frame = serde_json::to_value(motor_protocol::Frame::Event(event(seq, kind, Some(JOB), None))).unwrap();
            write_frame(&mut events, &frame).await.unwrap();
            assert_eq!(read_frame(&mut events).await.unwrap(), json!({"type":"ack", "event_seq":seq}));
        }
        let heartbeat = json!({"type":"heartbeat"});
        let started = serde_json::to_value(Frame::Started {
            job_id: JOB.parse().unwrap(),
            seq: 0,
            queue_wait_ms: 66,
            started_at_ms: 1,
            path_mapping: (platform == LocalPlatform::WindowsX64)
                .then(|| PathMapping::new("/", r"C:\m")),
        }).unwrap();
        for frame in [
            heartbeat.clone(),
            started,
            json!({"type":"heartbeat","queue_status":{"state":"running"}}),
            heartbeat,
        ] {
            write_frame(&mut job, &frame).await.unwrap();
            assert_eq!(read_frame(&mut client).await.unwrap(), frame);
        }
        let terminal = json!({"type":"terminal","job_id":JOB,"last_seq":0,"outcome":outcome,"wall_ms":3000,"queue_wait_ms":66,"bundle_bytes":349,"ran":"remote","mem_over_mib_ms":999});
        write_frame(&mut job, &terminal).await.unwrap();
        drop(job);

        // The job socket can finish before the independent lifecycle channel
        // delivers Ended. Both final frames wait for that billing observation.
        while f.runtime.host.lock().unwrap().snapshot.billing[JOB].terminal.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(tokio::time::timeout(Duration::from_millis(150), read_frame(&mut client)).await.is_err());
        let mut ended = event(3, TenantEventKind::Terminal, Some(JOB), None);
        // Even if the runner reports burst telemetry, this mode never bills it.
        ended.mem_over_mib_ms = Some(Some(999));
        let ended = serde_json::to_value(motor_protocol::Frame::Event(ended)).unwrap();
        write_frame(&mut events, &ended).await.unwrap();
        assert_eq!(read_frame(&mut events).await.unwrap(), json!({"type":"ack", "event_seq":3}));
        assert_eq!(read_frame(&mut client).await.unwrap(), terminal);
        assert_eq!(read_frame(&mut client).await.unwrap()["type"], "hosted_terminal");
        client.shutdown().await.unwrap();
        task.await.unwrap().unwrap();

        let mut host = f.runtime.host.lock().unwrap();
        host.billing_tick(unix_ms() + crate::billing::DELIVERY_GRACE_MS).unwrap();
        let request = host.snapshot.outbox.iter().find(|r| r.path == "/v1/hosts/host/usage").unwrap();
        let usage: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(usage["job_id"], JOB);
        assert_eq!(usage["outcome"], "exit");
        let lease = &host.snapshot.leases[JOB];
        assert_eq!(usage["started_at_ms"], lease.started_at_ms.unwrap());
        assert_eq!(usage["ended_at_ms"], lease.ended_at_ms.unwrap());
        assert_eq!(usage["vcpus"], 4);
        assert!(usage.get("mem_over_mib_ms").is_none());
        assert_eq!(usage.get("egress_bytes"), Some(&Value::Null));
    }).await.unwrap();
}

// Stop the installed motor-host agent before running this test. The runner
// serves lifecycle events to one host at a time; the test's host needs them
// to settle the job and send both terminal frames.
#[tokio::test]
#[ignore = "requires a native macOS runner and a qualified VM image"]
async fn operator_macos_tls_job_through_local_runner_channels() {
    use base64::Engine;
    use std::{path::PathBuf, process::Command};

    assert_eq!(LocalPlatform::native(), Some(LocalPlatform::MacosArm64));
    let channels = PathBuf::from(std::env::var_os("MOTOR_TEST_LOCAL_RUNNER_DIRECTORY").unwrap());
    // The operator supplies a caller workspace root allowed by the native
    // runner. The source bundle itself is created in test scratch.
    let root = PathBuf::from(std::env::var_os("MOTOR_TEST_LOCAL_RUNNER_WORKSPACE_ROOT").unwrap());
    let mut f = Fixture::new();
    let id = uuid::Uuid::now_v7();
    let workspace = root.join(format!("local-runner-{id}"));
    f.claims.jti = id.to_string();
    f.claims.max_s = 120;
    let settings = LocalRunnerSettings {
        platform: LocalPlatform::MacosArm64,
        accounts: vec![f.claims.sub.clone()],
        job_channel: channels.join("jobs.sock"),
        event_channel: channels.join("events.sock"),
        admin_channel: channels.join("admin.sock"),
        report_reservation: false,
    };
    settings.validate().unwrap();
    let (journal, snapshot) =
        SqliteJournal::open(&f._scratch.path().join("native-journal")).unwrap();
    let mut host = Host::new(BTreeMap::new(), snapshot, Box::new(journal));
    host.settings = HostSettings::LocalRunner(settings.clone());
    let runtime = Runtime::new(
        "host".into(),
        host,
        Arc::new(crate::local_runner::LocalRunner::new(&settings)),
    );
    std::mem::swap(
        &mut *runtime.keys.write().unwrap(),
        &mut *f.runtime.keys.write().unwrap(),
    );
    runtime.recover().unwrap();
    let heartbeat = runtime.clone();
    tokio::task::spawn_blocking(move || Heartbeats::new(heartbeat).step(unix_ms()))
        .await
        .unwrap()
        .unwrap();
    {
        let host = runtime.host.lock().unwrap();
        let heartbeat = host.heartbeat_unlogged(unix_ms(), 0, false);
        assert!(heartbeat.healthy);
        assert!(
            heartbeat.free_vcpus >= 4,
            "the operator lane needs a free runner slot"
        );
        assert!(heartbeat.free_mem_mib >= 6144);
    }
    let metrics = crate::metrics::Sampler::default()
        .sample(&runtime, f._scratch.path(), unix_ms())
        .unwrap();
    assert!(metrics.cpu.is_none());
    assert!(metrics.mem.is_none());

    let source = f._scratch.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&source)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    std::fs::write(source.join("marker"), "motor-local-runner\n").unwrap();
    git(&["add", "marker"]);
    git(&[
        "-c",
        "user.name=Motor Test",
        "-c",
        "user.email=motor@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "fixture",
    ]);
    let commit = git(&["rev-parse", "HEAD"]);
    let tree = git(&["rev-parse", "HEAD^{tree}"]);
    let reference = format!("refs/ck-motor/{id}/snapshot");
    git(&["update-ref", &reference, "HEAD"]);
    git(&["bundle", "create", "../source.bundle", &reference]);
    let bundle = std::fs::read(f._scratch.path().join("source.bundle")).unwrap();

    tokio::time::timeout(Duration::from_secs(240), async {
        let (mut client, task) = tls_loopback(runtime).await;
        let challenge = super::transport::hello(&mut client, &f.broker_key, &f.requester, &f.claims).await;
        assert_eq!(super::transport::respond(&mut client, &f.requester, &f.claims, challenge).await["type"], "lease_ok");
        write_frame(&mut client, &json!({"type":"hello","protocol_version":1,"started":true})).await.unwrap();
        assert_eq!(read_frame(&mut client).await.unwrap()["type"], "hello");
        write_frame(&mut client, &json!({
            "type":"run", "job_id":id, "platform":"macos", "workspace_key":workspace, "repository_root":workspace, "cwd":workspace,
            "command":"test -f marker", "env":{}, "weight_hint":4, "timeout":120, "queue_wait_limit_s":30,
            "snapshot_commit":commit, "tree_hash":tree, "integration_tip":commit, "siblings":[],
            "bundles":[{"index":0,"repository":workspace,"length":bundle.len(),"sha256":motor_lease::sha256_hex(&bundle)}],
        })).await.unwrap();
        // The host sends keepalive heartbeats while the run waits to be accepted.
        let accepted = loop {
            let frame = read_frame(&mut client).await.unwrap();
            if frame["type"] != "heartbeat" {
                break frame;
            }
        };
        assert_eq!(accepted["type"], "accepted", "{accepted}");
        write_frame(&mut client, &json!({"type":"bundle_chunk", "index":0, "offset":0, "data":base64::engine::general_purpose::STANDARD.encode(bundle)})).await.unwrap();
        let (mut reader, mut writer) = tokio::io::split(&mut client);
        let heartbeats = async {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                write_frame(&mut writer, &json!({"type":"heartbeat"})).await.unwrap();
            }
        };
        let terminal = async {
            loop {
                let frame = read_frame(&mut reader).await.unwrap();
                assert_ne!(frame["type"], "refusal", "{frame}");
                if frame["type"] == "terminal" {
                    assert_eq!(frame["outcome"], json!({"type":"exit","code":0}));
                    assert_eq!(read_frame(&mut reader).await.unwrap()["type"], "hosted_terminal");
                    break;
                }
            }
        };
        tokio::select! { _ = heartbeats => unreachable!(), _ = terminal => {} }
        client.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
    }).await.unwrap();
}
