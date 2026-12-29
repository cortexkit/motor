use super::super::*;
use super::capacity::TenantCapacity;
use crate::{Connector, Duplex};
use motor_lease::{
    fake::{BrokerRequest, FakeBroker, FakeConfig},
    Placement, *,
};
use motor_protocol::*;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use x509_cert::der::{Decode, Encode};

pub struct Scratch(pub std::path::PathBuf, Option<std::path::PathBuf>);
impl Scratch {
    pub fn new() -> Self {
        let path =
            cortexkit_test_support::scratch_root().join(format!("motor-hosted-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path, None)
    }

    /// Only the checkout needs a path the hosted runner accepts. Keep the
    /// journal in test scratch: a macOS VM's shared checkout cannot perform
    /// the full disk flush that a journal append requires.
    pub fn with_checkout_under(parent: &std::path::Path) -> (Self, std::path::PathBuf) {
        let mut scratch = Self::new();
        let folder = parent.join(format!("hosted-fixture-{}", Uuid::now_v7()));
        std::fs::create_dir_all(parent).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let repo = folder.join("repo");
        scratch.1 = Some(folder);
        (scratch, repo)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(folder) = &self.1 {
            let _ = std::fs::remove_dir_all(folder);
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct NoSsh(pub AtomicUsize);
impl Connector for NoSsh {
    fn connect(
        &self,
        _: Uuid,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + '_>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(io::Error::other("SSH must not open")) })
    }
}

#[derive(Clone, Copy)]
pub enum Behavior {
    Normal,
    CompleteRun,
    InterruptedAttach,
    ConnectFailure,
    DropHave,
    DropHaveThenRefuse(&'static str),
    /// Hold Have until `run_gate` opens, and never acknowledge Cancel.
    HoldHaveAndIgnoreCancel,
    Refuse(&'static str),
    RefuseAttach(&'static str),
    BrokerRefuseAttach,
    RefuseHello(&'static str),
    RefuseRun(&'static str, Option<&'static str>, Option<u64>),
    /// Wait for `run_gate`, refuse the first Run, then accept later Runs.
    RefuseFirstRun(&'static str),
    /// Like `RefuseFirstRun`, but the test supplies the whole admission frame.
    RefuseFirstAdmission(fn(Uuid) -> Refusal),
    DropTerminal,
    WrongHost,
    DropRunAck,
    DropRunAckRefuseAttach(&'static str),
    WrongHello,
    ReturnCapFailure,
    /// The run connection carries `Started` and the first output record; the
    /// job then ends on the host, which reports its usage to the broker and
    /// drops the connection before the rest of the output and the terminal
    /// reach ck-motor. An attach replays everything from its cursor.
    SettleThenDrop,
    /// Like `CompleteRun`, but the runner ends the job as outcome_unknown on
    /// the live connection after `UNKNOWN_WALL_MS`, with no detail, as
    /// motor-runner does.
    UnknownTerminal,
    /// Accept this many Runs, wait for `run_gate`, then drop each connection
    /// after the first chunk of its upload. Later Runs find the bundles on the
    /// host and exit 0. The proof decides what an Attach learns about a cut Run.
    CutUploads(usize, CutProof),
    /// Attach stays quiet until `run_gate` opens, then sends output and terminal.
    QuietAttach,
    /// Retains a multi-megabyte stream for inclusive cursor rewind tests.
    OwnerReplay,
    /// Status carries the real terminal; run_gate delays Attach's terminal and
    /// HostedTerminal billing record so the test can inspect pending settlement.
    StatusTerminal,
    StatusTerminalRetry,
    StatusTerminalRefused,
}

/// What the host reports about a Run whose upload it cut.
#[derive(Clone, Copy, PartialEq)]
pub enum CutProof {
    /// Nothing started, or `cancelled` if a Cancel arrived first.
    NotStarted,
    /// Nothing started, even when a Cancel arrived first.
    NotStartedDespiteCancel,
    /// The upload stopped before execution. The next runner refuses admission.
    NotStartedThenRefused(&'static str),
    /// The upload was cut, without saying whether anything started.
    Unstated,
    /// Every attach connection drops without an answer.
    Silent,
}

pub const CUT_DETAIL: &str = "bundle upload stream ended before completion";

fn cut_terminal(id: Uuid, proof: CutProof, cancelled: bool) -> TerminalRecord {
    if cancelled && proof == CutProof::NotStarted {
        return TerminalRecord::new(id, Outcome::Cancelled, 0, 0, 0).with_ran(Ran::None);
    }
    let terminal = TerminalRecord::new(
        id,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::TransferInterrupted,
        },
        0,
        0,
        0,
    )
    .with_refusal_detail(CUT_DETAIL);
    if proof == CutProof::Unstated {
        terminal
    } else {
        terminal.with_ran(Ran::None)
    }
}

impl Behavior {
    fn status_terminal(self) -> bool {
        matches!(
            self,
            Self::StatusTerminal | Self::StatusTerminalRetry | Self::StatusTerminalRefused
        )
    }
}

/// Wall time of the `UnknownTerminal` job's terminal.
pub const UNKNOWN_WALL_MS: u64 = 794_950;

/// The host key the harness registers with its fake broker, so the fake host
/// can sign its own usage report.
pub const HOST_MACHINE_SEED: [u8; 32] = [11; 32];
/// Exit code and output of the `SettleThenDrop` job.
pub const SETTLED_EXIT_CODE: i32 = 41;
pub const SETTLED_OUTPUT: [&[u8]; 2] = [b"before the drop\n", b"after the drop\n"];

type LeaseReplies = Arc<Mutex<VecDeque<(u16, serde_json::Value, &'static str)>>>;
type ReplacementHosts = Arc<Mutex<VecDeque<Arc<Mutex<FakeBroker>>>>>;
type ReplaceAnswers = Arc<Mutex<Vec<(String, u16, tokio::time::Instant)>>>;

pub struct Timeline {
    start: std::time::Instant,
    events: Mutex<Vec<(std::time::Duration, String)>>,
}

impl Timeline {
    fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            events: Mutex::new(vec![(
                std::time::Duration::ZERO,
                format!(
                    "wall start {:?}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                ),
            )]),
        }
    }

    pub fn mark(&self, event: impl Into<String>) {
        self.events
            .lock()
            .unwrap()
            .push((self.start.elapsed(), event.into()));
    }

    pub fn snapshot(&self) -> String {
        format!("{:?}", self.events.lock().unwrap())
    }
}

pub struct Harness {
    pub timeline: Arc<Timeline>,
    #[cfg_attr(not(unix), allow(dead_code))]
    pub host_address: String,
    pub route: HostedJobState,
    pub broker: Arc<Mutex<FakeBroker>>,
    pub requests: Arc<Mutex<Vec<String>>>,
    pub lease_bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    /// Lease request job, response status and decision time, including refusals.
    pub lease_answers: ReplaceAnswers,
    pub lease_replies: LeaseReplies,
    pub replacement_hosts: ReplacementHosts,
    /// Hosts chosen for successive fresh lease IDs; replays keep their host.
    pub lease_hosts: ReplacementHosts,
    pub release_replies: LeaseReplies,
    /// Answers to `POST /v1/leases/first`, and the bodies it received. With no
    /// answer queued the broker doesn't know the route, like an older one.
    pub first_replies: LeaseReplies,
    pub first_bodies: Arc<Mutex<Vec<serde_json::Value>>>,
    pub replace_replies: LeaseReplies,
    /// Replacement job, response status and answer time, including default replies.
    pub replace_answers: ReplaceAnswers,
    pub tokens: Arc<AtomicUsize>,
    pub iats: Arc<Mutex<Vec<u64>>>,
    pub runs: Arc<AtomicUsize>,
    pub run_claims: Arc<Mutex<Vec<Claims>>>,
    pub frames: Arc<Mutex<Vec<Frame>>>,
    /// Each Hello the client sent the host, in order.
    pub client_hellos: Arc<Mutex<Vec<Frame>>>,
    pub finished: Arc<std::sync::atomic::AtomicBool>,
    pub drop_lease: Arc<std::sync::atomic::AtomicBool>,
    pub release_admitted: Arc<std::sync::atomic::AtomicBool>,
    /// Refusal reasons the host sends, one per run connection and in order,
    /// before it falls back to its behavior.
    pub host_refusals: Arc<Mutex<VecDeque<&'static str>>>,
    /// When set, the broker selects the host only from the tenant's last
    /// heartbeat and the host admits run tokens only within the tenant's
    /// permits; see [`TenantCapacity`]. Queued `lease_replies` and
    /// `host_refusals` still come first.
    pub capacity: Arc<Mutex<Option<TenantCapacity>>>,
    /// While false, a `CompleteRun` host holds each admitted job after
    /// `Accepted`, so it keeps its claim on the tenant, until set true.
    pub run_gate: Arc<tokio::sync::watch::Sender<bool>>,
    /// Frames a `CompleteRun` host sends right after `Accepted`, such as queue
    /// heartbeats; taken by the first run.
    pub after_accepted: Arc<Mutex<Vec<Frame>>>,
    /// Frames a `CompleteRun` host sends once `run_gate` opens, before the
    /// terminal record; taken by the first run.
    pub after_run_gate: Arc<Mutex<Vec<Frame>>>,
    /// QuietAttach counts: admitted connections, closed connections (including
    /// idle closes), and protocol Attach frames received, in that order.
    pub attach_lifecycle: Arc<tokio::sync::watch::Sender<(usize, usize, usize)>>,
    /// Reject this many valid Attach handshakes with an `auth` authentication
    /// refusal before claiming a slot, to model delayed observation of a close.
    pub attach_auth_refusals: Arc<AtomicUsize>,
    /// Make subsequent protocol attaches report that retained history expired.
    pub attach_history_expired: Arc<std::sync::atomic::AtomicBool>,
    /// How many records an `OwnerReplay` host still sends to the next attach before
    /// it closes the connection, as one that restarts does. Zero sends them all.
    pub cut_replay: Arc<AtomicUsize>,
    /// Changing the generation closes QuietAttach's current relay once.
    pub drop_follow: Arc<tokio::sync::watch::Sender<usize>>,
    /// The 1-based number of the `/v1/leases` request the broker reads and
    /// records but never answers, holding its connection open as a broker
    /// that stopped responding would; 0 answers every request.
    pub unanswered_lease: Arc<AtomicUsize>,
    /// The host has none of the commits that ck-motor offers, so every job has
    /// something to pack and to upload.
    pub has_no_commits: Arc<std::sync::atomic::AtomicBool>,
    /// Hold a parsed lease reply after the broker has decided whether to book it.
    pub lease_reply_gate: Arc<tokio::sync::watch::Sender<bool>>,
    /// Delay release acknowledgement after a broker refuses the lease request.
    pub release_reply_gate: Arc<tokio::sync::watch::Sender<bool>>,
    pub tasks: Vec<JoinHandle<()>>,
}
impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
impl Harness {
    pub async fn new(behavior: Behavior) -> Self {
        Self::with_host(behavior, "test-host").await
    }
    pub async fn with_host(behavior: Behavior, host_id: &'static str) -> Self {
        Self::with_endpoint(behavior, host_id, None).await
    }
    /// Leases name `endpoint` as the server's address, for a test that decides when
    /// that address leads to `host_address`.
    pub async fn with_endpoint(
        behavior: Behavior,
        host_id: &'static str,
        endpoint: Option<String>,
    ) -> Self {
        let timeline = Arc::new(Timeline::new());
        // A deliberately self-signed certificate for an unrelated DNS name.
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["not-the-host.invalid".into()]).unwrap();
        let cert_der = cert.der().clone();
        let parsed = x509_cert::Certificate::from_der(cert_der.as_ref()).unwrap();
        let pin = motor_lease::base64url(&Sha256::digest(
            parsed
                .tbs_certificate
                .subject_public_key_info
                .to_der()
                .unwrap(),
        ));
        let config = motor_host::tls::server_config(
            vec![cert_der],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let host = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_address = host.local_addr().unwrap().to_string();
        let endpoint = if matches!(behavior, Behavior::ConnectFailure) {
            "127.0.0.1:1".to_string()
        } else {
            endpoint.unwrap_or_else(|| host_address.clone())
        };
        let signing = SigningKey::from_bytes(&[7; 32]);
        let mut keys = KeySet::default();
        keys.refresh(Ok(Jwks {
            keys: vec![JwksKey::from_key("test", &signing.verifying_key())],
        }))
        .unwrap();
        let keys = Arc::new(keys);
        let broker = Arc::new(Mutex::new(
            FakeBroker::new(
                "test",
                FakeConfig {
                    worker_bearer: "hosted-test-bearer".into(),
                    subject: "acct:01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
                    placement: Placement {
                        host: host_id.into(),
                        vm: Some("test-vm".into()),
                    },
                    endpoint,
                    endpoint_spki_sha256: pin,
                    kid: "test".into(),
                    signing_key: signing.clone(),
                    announced_keys: Vec::new(),
                },
            )
            .unwrap(),
        ));
        std::env::set_var("MOTOR_FAKE_BROKER_TOKEN", "hosted-test-bearer");
        broker.lock().unwrap().register_host(
            host_id.into(),
            SigningKey::from_bytes(&HOST_MACHINE_SEED).verifying_key(),
        );
        let tokens = Arc::new(AtomicUsize::new(0));
        let iats = Arc::new(Mutex::new(Vec::new()));
        let runs = Arc::new(AtomicUsize::new(0));
        let run_claims = Arc::new(Mutex::new(Vec::new()));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let client_hellos = Arc::new(Mutex::new(Vec::new()));
        let has_no_commits = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let host_refusals = Arc::new(Mutex::new(VecDeque::<&'static str>::new()));
        let capacity = Arc::new(Mutex::new(None::<TenantCapacity>));
        let run_gate = Arc::new(tokio::sync::watch::Sender::new(true));
        let after_accepted = Arc::new(Mutex::new(Vec::<Frame>::new()));
        let after_run_gate = Arc::new(Mutex::new(Vec::<Frame>::new()));
        let attach_lifecycle = Arc::new(tokio::sync::watch::Sender::new((0, 0, 0)));
        let attach_auth_refusals = Arc::new(AtomicUsize::new(0));
        let attach_history_expired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cut_replay = Arc::new(AtomicUsize::new(0));
        let drop_follow = Arc::new(tokio::sync::watch::Sender::new(0));
        let host_task = tokio::spawn({
            let keys = keys.clone();
            let timeline = timeline.clone();
            let broker = broker.clone();
            let host_refusals = host_refusals.clone();
            let has_no_commits = has_no_commits.clone();
            let capacity = capacity.clone();
            let run_gate = run_gate.clone();
            let after_accepted = after_accepted.clone();
            let after_run_gate = after_run_gate.clone();
            let attach_lifecycle = attach_lifecycle.clone();
            let attach_auth_refusals = attach_auth_refusals.clone();
            let attach_history_expired = attach_history_expired.clone();
            let cut_replay = cut_replay.clone();
            let drop_follow = drop_follow.clone();
            let tokens = tokens.clone();
            let iats = iats.clone();
            let runs = runs.clone();
            let run_claims = run_claims.clone();
            let frames = frames.clone();
            let client_hellos = client_hellos.clone();
            async move {
                while let Ok((socket, _)) = host.accept().await {
                    timeline.mark("host TCP accepted");
                    let timeline = timeline.clone();
                    let acceptor = acceptor.clone();
                    let keys = keys.clone();
                    let tokens = tokens.clone();
                    let iats = iats.clone();
                    let runs = runs.clone();
                    let run_claims = run_claims.clone();
                    let frames = frames.clone();
                    let client_hellos = client_hellos.clone();
                    let host_refusals = host_refusals.clone();
                    let has_no_commits = has_no_commits.clone();
                    let capacity = capacity.clone();
                    let run_gate = run_gate.clone();
                    let after_accepted = after_accepted.clone();
                    let after_run_gate = after_run_gate.clone();
                    let attach_lifecycle = attach_lifecycle.clone();
                    let attach_auth_refusals = attach_auth_refusals.clone();
                    let attach_history_expired = attach_history_expired.clone();
                    let cut_replay = cut_replay.clone();
                    let drop_follow = drop_follow.clone();
                    let broker = broker.clone();
                    tokio::spawn(async move {
                        let Ok(mut tls) = acceptor.accept(socket).await else {
                            return;
                        };
                        timeline.mark("host TLS accepted");
                        let Ok(Prelude::LeaseHello {
                            token,
                            requester_jwk,
                            ..
                        }) = super::super::tls::read(&mut tls).await
                        else {
                            return;
                        };
                        tokens.fetch_add(1, Ordering::SeqCst);
                        timeline.mark("host LeaseHello received");
                        let purpose = if serde_json::from_slice::<Claims>(
                            &base64::Engine::decode(
                                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                                token.split('.').nth(1).unwrap(),
                            )
                            .unwrap(),
                        )
                        .unwrap()
                        .purpose
                            == Purpose::Run
                        {
                            Purpose::Run
                        } else {
                            Purpose::Attach
                        };
                        let claims =
                            verify_token(&token, &keys, host_id, None, purpose, now_s()).unwrap();
                        iats.lock().unwrap().push(claims.iat);
                        let challenge = Challenge {
                            nonce: "a".repeat(64),
                            host_id: if matches!(behavior, Behavior::WrongHost) {
                                "wrong-host"
                            } else {
                                host_id
                            }
                            .into(),
                            ts: now_s(),
                        };
                        super::super::tls::write(&mut tls, &Prelude::Challenge(challenge.clone()))
                            .await
                            .unwrap();
                        let Ok(Prelude::ChallengeResponse { sig }) =
                            super::super::tls::read(&mut tls).await
                        else {
                            return;
                        };
                        Nonces::default()
                            .verify(&challenge, &claims, &requester_jwk, &sig, now_s())
                            .unwrap();
                        timeline.mark("host challenge verified");
                        if purpose == Purpose::Attach
                            && attach_auth_refusals
                                .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                                    remaining.checked_sub(1)
                                })
                                .is_ok()
                        {
                            super::super::tls::write(
                                &mut tls,
                                &Prelude::LeaseRefused {
                                    reason: "auth".into(),
                                },
                            )
                            .await
                            .unwrap();
                            return;
                        }
                        let _attach = if matches!(
                            behavior,
                            Behavior::QuietAttach
                                | Behavior::OwnerReplay
                                | Behavior::StatusTerminal
                                | Behavior::DropTerminal
                        ) && purpose == Purpose::Attach
                        {
                            let (opened, closed, _) = *attach_lifecycle.borrow();
                            if opened != closed {
                                super::super::tls::write(
                                    &mut tls,
                                    &Prelude::LeaseRefused {
                                        reason: "auth".into(),
                                    },
                                )
                                .await
                                .unwrap();
                                return;
                            }
                            attach_lifecycle.send_modify(|(opened, _, _)| *opened += 1);
                            Some(QuietAttachGuard(attach_lifecycle.clone()))
                        } else {
                            None
                        };
                        let queued = if purpose == Purpose::Run {
                            host_refusals.lock().unwrap().pop_front()
                        } else {
                            None
                        };
                        if let Some(reason) = queued.or(match behavior {
                            Behavior::Refuse(reason) if purpose == Purpose::Run => Some(reason),
                            Behavior::RefuseAttach(reason)
                            | Behavior::DropRunAckRefuseAttach(reason)
                                if purpose == Purpose::Attach =>
                            {
                                Some(reason)
                            }
                            _ => None,
                        }) {
                            super::super::tls::write(
                                &mut tls,
                                &Prelude::LeaseRefused {
                                    reason: reason.into(),
                                },
                            )
                            .await
                            .unwrap();
                            return;
                        }
                        // The tenant's admission gate. An admitted job's claim
                        // lasts until the job completes or its connection ends.
                        let _claim = if purpose == Purpose::Run {
                            let admitted = capacity
                                .lock()
                                .unwrap()
                                .as_mut()
                                .map(|tenant| tenant.admit(&claims.jti, claims.vcpus));
                            if admitted == Some(false) {
                                super::super::tls::write(
                                    &mut tls,
                                    &Prelude::LeaseRefused {
                                        reason: "host_full".into(),
                                    },
                                )
                                .await
                                .unwrap();
                                return;
                            }
                            admitted.map(|_| HeldClaim(capacity.clone(), claims.jti.clone()))
                        } else {
                            None
                        };
                        super::super::tls::write(&mut tls, &Prelude::LeaseOk {})
                            .await
                            .unwrap();
                        let Ok(Some(hello @ Frame::Hello { .. })) =
                            motor_protocol::read_frame_async(&mut tls).await
                        else {
                            return;
                        };
                        client_hellos.lock().unwrap().push(hello);
                        timeline.mark("host Hello received");
                        if let Behavior::RefuseHello(reason) = behavior {
                            super::super::tls::write(
                                &mut tls,
                                &Prelude::LeaseRefused {
                                    reason: reason.into(),
                                },
                            )
                            .await
                            .unwrap();
                            return;
                        }
                        motor_protocol::write_frame_async(
                            &mut tls,
                            &Frame::Hello {
                                return_paths: false,
                                return_chunked_max_bytes: None,
                                job_vm_memory_mib: None,
                                return_chunked: false,
                                queue_move: false,
                                sibling_paths: false,
                                dependency_deltas: false,
                                payload_records: false,
                                protocol_version: if matches!(behavior, Behavior::WrongHello) {
                                    PROTOCOL_VERSION + 1
                                } else {
                                    PROTOCOL_VERSION
                                },
                                started: true,
                                default_branch_tip: true,
                                gate_jobs: true,
                                platforms: vec![match claims.platform.as_str() {
                                    "macos-arm64" => "macos",
                                    "windows-x64" => "windows",
                                    _ => "linux",
                                }
                                .into()],
                            },
                        )
                        .await
                        .unwrap();
                        while let Ok(Some(frame)) = motor_protocol::read_frame_async(&mut tls).await
                        {
                            frames.lock().unwrap().push(frame.clone());
                            let id = Uuid::parse_str(&claims.jti).unwrap();
                            match frame {
                                Frame::Heartbeat { .. } => continue,
                                Frame::JobStatus { job_id } => {
                                    motor_protocol::write_frame_async(
                                        &mut tls,
                                        &Frame::JobStatusReply(motor_protocol::JobStatusReply {
                                            blocker: None,
                                            job_id,
                                            state: if behavior.status_terminal() {
                                                "ended"
                                            } else {
                                                "running"
                                            }
                                            .into(),
                                            waiting_on: None,
                                            queue_wait_ms: None,
                                            terminal: behavior.status_terminal().then(|| {
                                                let mut terminal = owner_terminal(job_id);
                                                terminal.retry_after_ms = Some(999);
                                                if matches!(
                                                    behavior,
                                                    Behavior::StatusTerminalRefused
                                                ) {
                                                    terminal.outcome =
                                                        Outcome::RefusedBeforeStart {
                                                            reason: RefusalReason::RequestRejected,
                                                        };
                                                    terminal.ran = Some(Ran::None);
                                                    terminal.refusal_detail =
                                                        Some("foreign lease".into());
                                                }
                                                terminal
                                            }),
                                            unit: None,
                                            unit_alive: Some(true),
                                        }),
                                    )
                                    .await
                                    .unwrap();
                                }
                                Frame::Have { repositories, .. } => {
                                    if let Behavior::DropHaveThenRefuse(reason) = behavior {
                                        host_refusals.lock().unwrap().push_back(reason);
                                        return;
                                    }
                                    if matches!(behavior, Behavior::DropHave) {
                                        return;
                                    }
                                    if matches!(behavior, Behavior::HoldHaveAndIgnoreCancel) {
                                        let _ = run_gate.subscribe().wait_for(|open| *open).await;
                                    }
                                    motor_protocol::write_frame_async(
                                        &mut tls,
                                        &Frame::HaveReply {
                                            repositories: repositories
                                                .into_iter()
                                                .map(|mut r| {
                                                    if !matches!(
                                                        behavior,
                                                        Behavior::CompleteRun
                                                            | Behavior::RefuseFirstRun(_)
                                                            | Behavior::RefuseFirstAdmission(_)
                                                            | Behavior::InterruptedAttach
                                                            | Behavior::UnknownTerminal
                                                            | Behavior::CutUploads(..)
                                                    ) || matches!(behavior, Behavior::CutUploads(cuts, _)
                                                        if runs.load(Ordering::SeqCst) < cuts)
                                                        || has_no_commits.load(Ordering::SeqCst)
                                                    {
                                                        r.commits.clear();
                                                    }
                                                    r
                                                })
                                                .collect(),
                                            git_dependencies: Some(Vec::new()),
                                        },
                                    )
                                    .await
                                    .unwrap();
                                }
                                Frame::Run(run) => {
                                    let attempt = runs.fetch_add(1, Ordering::SeqCst);
                                    run_claims.lock().unwrap().push(claims.clone());
                                    let refusal = match behavior {
                                        Behavior::CutUploads(
                                            cuts,
                                            CutProof::NotStartedThenRefused(reason),
                                        ) if attempt >= cuts => Some((reason, None, None)),
                                        Behavior::RefuseRun(reason, detail, retry_after_ms) => {
                                            Some((reason, detail, retry_after_ms))
                                        }
                                        Behavior::RefuseFirstRun(reason) if attempt == 0 => {
                                            let mut gate = run_gate.subscribe();
                                            let _ = gate.wait_for(|open| *open).await;
                                            Some((reason, None, None))
                                        }
                                        _ => None,
                                    };
                                    let refusal = match behavior {
                                        Behavior::RefuseFirstAdmission(reply) if attempt == 0 => {
                                            let _ =
                                                run_gate.subscribe().wait_for(|open| *open).await;
                                            Some(reply(id))
                                        }
                                        _ => refusal.map(|(reason, detail, retry_after_ms)| {
                                            Refusal {
                                                job_id: Some(id),
                                                transfer_id: None,
                                                reason: serde_json::from_value(serde_json::json!(
                                                    reason
                                                ))
                                                .unwrap(),
                                                disk_full: None,
                                                detail: detail.map(str::to_owned),
                                                retry_after_ms,
                                            }
                                        }),
                                    };
                                    if let Some(refusal) = refusal {
                                        motor_protocol::write_frame_async(
                                            &mut tls,
                                            &Frame::Refusal(refusal),
                                        )
                                        .await
                                        .unwrap();
                                        // Closing a socket with unread data, such
                                        // as a heartbeat, resets the connection,
                                        // and Windows then drops the refusal too.
                                        let _ = tls.shutdown().await;
                                        let _ =
                                            tokio::io::copy(&mut tls, &mut tokio::io::sink()).await;
                                        return;
                                    }
                                    if matches!(behavior, Behavior::CutUploads(cuts, _) if attempt < cuts)
                                    {
                                        let mut accepted = Accepted::new(id, 0);
                                        accepted.network = run.network;
                                        accepted.platform = vm_platform(&claims.platform);
                                        motor_protocol::write_frame_async(
                                            &mut tls,
                                            &Frame::Accepted(accepted),
                                        )
                                        .await
                                        .unwrap();
                                        let mut gate = run_gate.subscribe();
                                        let _ = gate.wait_for(|open| *open).await;
                                        while let Ok(Some(frame)) =
                                            motor_protocol::read_frame_async(&mut tls).await
                                        {
                                            if matches!(frame, Frame::BundleChunk { .. }) {
                                                break;
                                            }
                                        }
                                        return;
                                    }
                                    if matches!(behavior, Behavior::SettleThenDrop) {
                                        settle_then_drop(&mut tls, &broker, &claims, run.network)
                                            .await;
                                        return;
                                    }
                                    if matches!(
                                        behavior,
                                        Behavior::DropRunAck | Behavior::DropRunAckRefuseAttach(_)
                                    ) {
                                        return;
                                    }
                                    if matches!(
                                        behavior,
                                        Behavior::CompleteRun
                                            | Behavior::RefuseFirstRun(_)
                                            | Behavior::RefuseFirstAdmission(_)
                                            | Behavior::InterruptedAttach
                                            | Behavior::UnknownTerminal
                                            | Behavior::CutUploads(..)
                                    ) {
                                        let mut accepted = Accepted::new(id, 0);
                                        accepted.network = run.network;
                                        accepted.platform = vm_platform(&claims.platform);
                                        let terminal =
                                            if matches!(behavior, Behavior::UnknownTerminal) {
                                                TerminalRecord::new(
                                                    id,
                                                    Outcome::OutcomeUnknown,
                                                    UNKNOWN_WALL_MS,
                                                    0,
                                                    0,
                                                )
                                            } else {
                                                let code = match behavior {
                                                    Behavior::CutUploads(..) => 0,
                                                    _ => 23,
                                                };
                                                TerminalRecord::new(
                                                    id,
                                                    Outcome::Exit { code },
                                                    0,
                                                    0,
                                                    0,
                                                )
                                            };
                                        for (index, frame) in [
                                            Frame::Accepted(accepted),
                                            Frame::Terminal(terminal),
                                            Frame::HostedTerminal(HostedTerminal {
                                                job_id: id,
                                                placement: format!("first_party/{host_id}"),
                                                billed_vcpu_ms: 6001,
                                                max_runtime_s: claims.max_s,
                                            }),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        {
                                            if index == 1 {
                                                write_test_frames(&mut tls, &after_accepted, id)
                                                    .await;
                                                let mut gate = run_gate.subscribe();
                                                let _ = gate.wait_for(|open| *open).await;
                                                write_test_frames(&mut tls, &after_run_gate, id)
                                                    .await;
                                            }
                                            motor_protocol::write_frame_async(&mut tls, &frame)
                                                .await
                                                .unwrap();
                                        }
                                        if matches!(
                                            behavior,
                                            Behavior::CompleteRun
                                                | Behavior::RefuseFirstRun(_)
                                                | Behavior::RefuseFirstAdmission(_)
                                                | Behavior::InterruptedAttach
                                                | Behavior::CutUploads(..)
                                        ) {
                                            // The job has ended, so free its capacity before
                                            // waiting for the client to consume its final frames.
                                            drop(_claim);
                                            // Closing with unread client traffic can reset the
                                            // socket and race admission or terminal delivery.
                                            // Drain until the client closes after those frames.
                                            while motor_protocol::read_frame_async(&mut tls)
                                                .await
                                                .is_ok_and(|frame| frame.is_some())
                                            {
                                            }
                                        }
                                        return;
                                    }
                                }
                                Frame::Cancel(_) => {
                                    if matches!(behavior, Behavior::HoldHaveAndIgnoreCancel) {
                                        continue;
                                    }
                                    motor_protocol::write_frame_async(
                                        &mut tls,
                                        &Frame::CancelReply(CancelReply::new(id)),
                                    )
                                    .await
                                    .unwrap();
                                    if matches!(behavior, Behavior::CutUploads(..)) {
                                        // The client asks for the result on
                                        // the connection that carried Cancel.
                                        continue;
                                    }
                                    return;
                                }
                                Frame::Attach(attach) => {
                                    timeline
                                        .mark(format!("host Attach from_seq={}", attach.from_seq));
                                    if let Behavior::CutUploads(_, proof) = behavior {
                                        if proof == CutProof::Silent {
                                            return;
                                        }
                                        let cancelled = frames.lock().unwrap().iter().any(
                                            |frame| matches!(frame, Frame::Cancel(c) if c.job_id == id),
                                        );
                                        let settled = Frame::HostedTerminal(HostedTerminal {
                                            job_id: id,
                                            placement: format!("first_party/{host_id}"),
                                            billed_vcpu_ms: 0,
                                            max_runtime_s: claims.max_s,
                                        });
                                        for frame in [
                                            Frame::Terminal(cut_terminal(id, proof, cancelled)),
                                            settled,
                                        ] {
                                            // A client that books again closes
                                            // the connection at the terminal.
                                            let _ =
                                                motor_protocol::write_frame_async(&mut tls, &frame)
                                                    .await;
                                        }
                                        continue;
                                    }
                                    if matches!(behavior, Behavior::InterruptedAttach)
                                        && runs.load(Ordering::SeqCst) == 0
                                    {
                                        motor_protocol::write_frame_async(
                                            &mut tls,
                                            &Frame::Terminal(
                                                TerminalRecord::new(
                                                    id,
                                                    Outcome::RefusedBeforeStart {
                                                        reason: RefusalReason::TransferInterrupted,
                                                    },
                                                    0,
                                                    0,
                                                    0,
                                                )
                                                .with_ran(Ran::None),
                                            ),
                                        )
                                        .await
                                        .unwrap();
                                        return;
                                    }
                                    if attach_history_expired.load(Ordering::SeqCst) {
                                        motor_protocol::write_frame_async(
                                            &mut tls,
                                            &Frame::Terminal(TerminalRecord::new(
                                                id,
                                                Outcome::HistoryExpired,
                                                0,
                                                0,
                                                0,
                                            )),
                                        )
                                        .await
                                        .unwrap();
                                        tls.flush().await.unwrap();
                                        return;
                                    }
                                    if matches!(behavior, Behavior::DropTerminal) {
                                        attach_lifecycle
                                            .send_modify(|(_, _, following)| *following += 1);
                                    }
                                    if matches!(behavior, Behavior::OwnerReplay) {
                                        attach_lifecycle
                                            .send_modify(|(_, _, following)| *following += 1);
                                        let cut = cut_replay.swap(0, Ordering::SeqCst) as u64;
                                        if cut > 0 {
                                            for seq in attach.from_seq..attach.from_seq + cut {
                                                let output = Output::new(
                                                    seq,
                                                    OutputStream::Stdout,
                                                    BytePayload(vec![
                                                        seq as u8;
                                                        OWNER_REPLAY_BYTES
                                                    ]),
                                                );
                                                motor_protocol::write_frame_async(
                                                    &mut tls,
                                                    &Frame::Output(output),
                                                )
                                                .await
                                                .unwrap();
                                            }
                                            tls.shutdown().await.unwrap();
                                            while matches!(
                                                motor_protocol::read_frame_async(&mut tls).await,
                                                Ok(Some(_))
                                            ) {}
                                            return;
                                        }
                                        replay_owner(
                                            &mut tls,
                                            id,
                                            attach.from_seq,
                                            &run_gate,
                                            host_id,
                                            claims.max_s,
                                            &timeline,
                                        )
                                        .await;
                                        return;
                                    }
                                    if behavior.status_terminal() {
                                        attach_lifecycle
                                            .send_modify(|(_, _, following)| *following += 1);
                                        let mut gate = run_gate.subscribe();
                                        let _ = gate.wait_for(|open| *open).await;
                                    }
                                    if matches!(behavior, Behavior::QuietAttach) {
                                        attach_lifecycle
                                            .send_modify(|(_, _, following)| *following += 1);
                                        let mut gate = run_gate.subscribe();
                                        let mut drop_follow = drop_follow.subscribe();
                                        loop {
                                            tokio::select! {
                                                _ = drop_follow.changed() => return,
                                                _ = gate.wait_for(|open| *open) => break,
                                                frame = motor_protocol::read_frame_async(&mut tls) => {
                                                    if !matches!(frame, Ok(Some(Frame::Heartbeat { .. }))) {
                                                        return;
                                                    }
                                                }
                                            }
                                        }
                                        motor_protocol::write_frame_async(
                                            &mut tls,
                                            &Frame::Output(Output::new(
                                                0,
                                                OutputStream::Stdout,
                                                BytePayload(b"live after reattach\n".to_vec()),
                                            )),
                                        )
                                        .await
                                        .unwrap();
                                    }
                                    if matches!(behavior, Behavior::SettleThenDrop) {
                                        replay_settled(&mut tls, &claims, attach.from_seq).await;
                                        return;
                                    }
                                    if matches!(behavior, Behavior::ReturnCapFailure)
                                        && attach.from_seq == 0
                                    {
                                        motor_protocol::write_frame_async(
                                            &mut tls,
                                            &Frame::ReturnResult(ReturnResult {
                                                job_id: id,
                                                seq: 0,
                                                returned_files: None,
                                                return_paths_failed: Some(ReturnPathsFailed {
                                                    measured_bytes: 2,
                                                    cap_bytes: 1,
                                                    cause: ReturnFailureCause::OverCap,
                                                }),
                                            }),
                                        )
                                        .await
                                        .unwrap();
                                    }
                                    let mut terminal = if behavior.status_terminal() {
                                        owner_terminal(id)
                                    } else {
                                        TerminalRecord::new(id, Outcome::Exit { code: 23 }, 0, 0, 0)
                                    };
                                    if matches!(behavior, Behavior::ReturnCapFailure) {
                                        terminal.ran = Some(Ran::Remote);
                                    }
                                    motor_protocol::write_frame_async(
                                        &mut tls,
                                        &Frame::Terminal(terminal),
                                    )
                                    .await
                                    .unwrap();
                                    if matches!(behavior, Behavior::DropTerminal) {
                                        return;
                                    }
                                    motor_protocol::write_frame_async(
                                        &mut tls,
                                        &Frame::HostedTerminal(HostedTerminal {
                                            job_id: id,
                                            placement: format!("first_party/{host_id}"),
                                            billed_vcpu_ms: 6001,
                                            max_runtime_s: claims.max_s,
                                        }),
                                    )
                                    .await
                                    .unwrap();
                                    return;
                                }
                                _ => return,
                            }
                        }
                    });
                }
            }
        });
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broker_url = format!("http://{}", http.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let lease_bodies = Arc::new(Mutex::new(Vec::new()));
        let lease_answers = ReplaceAnswers::default();
        let lease_replies = Arc::new(Mutex::new(
            VecDeque::<(u16, serde_json::Value, &'static str)>::new(),
        ));
        let replacement_hosts = ReplacementHosts::default();
        let lease_hosts = ReplacementHosts::default();
        let release_replies = LeaseReplies::default();
        let first_replies = LeaseReplies::default();
        let first_bodies = Arc::<Mutex<Vec<serde_json::Value>>>::default();
        let replace_replies = LeaseReplies::default();
        let replace_answers = ReplaceAnswers::default();
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_lease = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release_admitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let unanswered_lease = Arc::new(AtomicUsize::new(0));
        let lease_reply_gate = Arc::new(tokio::sync::watch::Sender::new(true));
        let release_reply_gate = Arc::new(tokio::sync::watch::Sender::new(true));
        let http_task = tokio::spawn({
            let timeline = timeline.clone();
            let broker = broker.clone();
            let capacity = capacity.clone();
            let requests = requests.clone();
            let lease_bodies = lease_bodies.clone();
            let lease_answers = lease_answers.clone();
            let lease_replies = lease_replies.clone();
            let replacement_hosts = replacement_hosts.clone();
            let lease_hosts = lease_hosts.clone();
            let release_replies = release_replies.clone();
            let first_replies = first_replies.clone();
            let first_bodies = first_bodies.clone();
            let replace_replies = replace_replies.clone();
            let replace_answers = replace_answers.clone();
            let finished = finished.clone();
            let drop_lease = drop_lease.clone();
            let release_admitted = release_admitted.clone();
            let unanswered_lease = unanswered_lease.clone();
            let lease_reply_gate = lease_reply_gate.clone();
            let release_reply_gate = release_reply_gate.clone();
            let run_gate = run_gate.clone();
            async move {
                // Connections of unanswered requests, kept open until the
                // harness is dropped and aborts this task.
                let mut unanswered = Vec::new();
                let mut placements = std::collections::BTreeMap::new();
                let mut reservations =
                    std::collections::BTreeMap::<String, serde_json::Value>::new();
                let mut lease_requests = std::collections::BTreeMap::<String, Vec<u8>>::new();
                let mut revoking = std::collections::BTreeSet::new();
                while let Ok((mut socket, _)) = http.accept().await {
                    timeline.mark("broker TCP accepted");
                    let mut bytes = Vec::new();
                    loop {
                        let mut byte = [0];
                        if socket.read_exact(&mut byte).await.is_err() {
                            break;
                        }
                        bytes.push(byte[0]);
                        if bytes.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    // A client may open a connection and close it before
                    // writing anything, as an HTTP client does when the
                    // request it was connecting for is cancelled. That is not
                    // a request; anything else that was sent is parsed as
                    // one, and a malformed request still panics.
                    if bytes.is_empty() {
                        continue;
                    }
                    let text = String::from_utf8_lossy(&bytes);
                    let path = text
                        .lines()
                        .next()
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap()
                        .to_string();
                    let length: usize = text
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|s| s.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    let bearer = text
                        .lines()
                        .find_map(|l| l.strip_prefix("authorization: Bearer "))
                        .map(str::trim)
                        .map(str::to_string);
                    let mut body = vec![0; length];
                    socket.read_exact(&mut body).await.unwrap();
                    timeline.mark(format!("broker request {path}"));
                    requests.lock().unwrap().push(path.clone());
                    if path.ends_with("/reattach") && matches!(behavior, Behavior::RefuseAttach(_))
                    {
                        let mut gate = run_gate.subscribe();
                        let _ = gate.wait_for(|open| *open).await;
                    }
                    let stub = if path == "/v1/leases" {
                        let number = {
                            let mut bodies = lease_bodies.lock().unwrap();
                            bodies.push(body.clone());
                            bodies.len()
                        };
                        if number == unanswered_lease.load(Ordering::SeqCst) {
                            unanswered.push(socket);
                            continue;
                        }
                        let job: LeaseRequest = serde_json::from_slice(&body).unwrap();
                        if !lease_requests.contains_key(&job.job_id)
                            && !placements.contains_key(&job.job_id)
                        {
                            if let Some(next) = lease_hosts.lock().unwrap().pop_front() {
                                placements.insert(job.job_id.clone(), next);
                            }
                        }
                        if revoking.contains(&job.job_id) {
                            Some((503, serde_json::json!({"error":"replace_pending"}), "1"))
                        } else {
                            lease_replies.lock().unwrap().pop_front().or_else(|| {
                                // The broker's per-host ceilings answer no_host_fits
                                // before the broker looks at any heartbeat.
                                let lease: serde_json::Value =
                                    serde_json::from_slice(&body).ok()?;
                                let vcpus = u32::try_from(lease["vcpus"].as_u64()?).ok()?;
                                if broker
                                    .lock()
                                    .unwrap()
                                    .knobs
                                    .max_vcpus
                                    .is_some_and(|max| vcpus > max)
                                {
                                    return None;
                                }
                                capacity
                                    .lock()
                                    .unwrap()
                                    .as_mut()?
                                    .broker_answer(lease["job_id"].as_str()?, vcpus)
                            })
                        }
                    } else if path.ends_with("/release") {
                        release_replies.lock().unwrap().pop_front()
                    } else if path == "/v1/leases/first" {
                        first_bodies
                            .lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap());
                        first_replies.lock().unwrap().pop_front()
                    } else {
                        None
                    };
                    let mut retry_after = "";
                    let mut reply = if let Some((status, body, delay)) = stub {
                        retry_after = delay;
                        motor_lease::fake::BrokerReply { status, body }
                    } else if release_admitted.load(Ordering::SeqCst) && path.ends_with("/release")
                    {
                        motor_lease::fake::BrokerReply::error(409, "job_admitted")
                    } else if matches!(behavior, Behavior::BrokerRefuseAttach)
                        && path.ends_with("/reattach")
                    {
                        motor_lease::fake::BrokerReply::error(409, "not_attachable")
                    } else if finished.load(Ordering::SeqCst) && path.ends_with("/reattach") {
                        motor_lease::fake::BrokerReply::error(409, "job_finished")
                    } else if path.ends_with("/replace") {
                        assert_eq!(body, b"{}");
                        revoking.insert(path.split('/').nth(3).unwrap().to_owned());
                        if let Some((status, body, delay)) =
                            replace_replies.lock().unwrap().pop_front()
                        {
                            retry_after = delay;
                            motor_lease::fake::BrokerReply { status, body }
                        } else if let Some(next) = replacement_hosts.lock().unwrap().pop_front() {
                            let job = path.split('/').nth(3).unwrap();
                            let reply = next.lock().unwrap().handle(
                                BrokerRequest {
                                    content_type: Some("application/json"),
                                    method: "POST",
                                    path: "/v1/leases",
                                    bearer: bearer.as_deref(),
                                    host_headers: None,
                                    body: &lease_requests[job],
                                },
                                now_s() * 1000,
                            );
                            assert_eq!(reply.status, 201);
                            placements.insert(job.to_owned(), next);
                            reply
                        } else {
                            motor_lease::fake::BrokerReply::error(503, "no_capacity")
                        }
                    } else {
                        let job = path
                            .strip_prefix("/v1/leases/")
                            .and_then(|path| {
                                path.strip_suffix("/release")
                                    .or_else(|| path.strip_suffix("/finish"))
                            })
                            .map(str::to_owned)
                            .or_else(|| {
                                serde_json::from_slice::<serde_json::Value>(&body)
                                    .ok()
                                    .and_then(|v| v["job_id"].as_str().map(str::to_owned))
                            });
                        let selected = job
                            .as_ref()
                            .and_then(|j| placements.get(j))
                            .unwrap_or(&broker);
                        selected.lock().unwrap().handle(
                            BrokerRequest {
                                content_type: Some("application/json"),
                                method: "POST",
                                path: &path,
                                bearer: bearer.as_deref(),
                                host_headers: None,
                                body: &body,
                            },
                            now_s() * 1000,
                        )
                    };
                    if path == "/v1/leases" && reply.status == 201 {
                        let job = reply.body["job_id"].as_str().unwrap().to_owned();
                        lease_requests.insert(job.clone(), body.clone());
                        let lease_id = reservations
                            .entry(job)
                            .or_insert_with(|| reply.body["lease_id"].clone());
                        reply.body["lease_id"] = lease_id.clone();
                    } else if path.ends_with("/replace") && reply.status == 201 {
                        let job = reply.body["job_id"].as_str().unwrap();
                        revoking.remove(job);
                        reply.body["lease_id"] = reservations[job].clone();
                    }
                    if let (Some(job), Some(token)) = (
                        reply.body["job_id"].as_str(),
                        reply.body["job_token"].as_str(),
                    ) {
                        if lease_requests.get(job).is_some_and(|body| {
                            serde_json::from_slice::<LeaseRequest>(body)
                                .unwrap()
                                .platform
                                == "macos-arm64"
                        }) {
                            let purpose = if path.ends_with("/reattach") {
                                Purpose::Attach
                            } else {
                                Purpose::Run
                            };
                            let mut claims =
                                verify_token(token, &keys, host_id, None, purpose, now_s())
                                    .unwrap();
                            // FakeBroker uses the Linux default. The macOS host advertises
                            // a 6 GiB per-job ceiling, so the broker clamps to that VM size.
                            claims.mem_mib = claims.mem_mib.min(6144);
                            reply.body["job_token"] =
                                sign_token(&claims, "test", &signing).unwrap().into();
                        }
                    }
                    if path.ends_with("/replace") {
                        replace_answers.lock().unwrap().push((
                            path.split('/').nth(3).unwrap().to_owned(),
                            reply.status,
                            tokio::time::Instant::now(),
                        ));
                    }
                    if path == "/v1/leases" {
                        let request: LeaseRequest = serde_json::from_slice(&body).unwrap();
                        lease_answers.lock().unwrap().push((
                            request.job_id,
                            reply.status,
                            tokio::time::Instant::now(),
                        ));
                    }
                    if path == "/v1/leases" && drop_lease.swap(false, Ordering::SeqCst) {
                        continue;
                    }
                    let held = path == "/v1/leases"
                        && !*lease_reply_gate.borrow()
                        && serde_json::from_slice::<serde_json::Value>(&body)
                            .unwrap()
                            .get("wait_s")
                            .is_some();
                    let body = serde_json::to_vec(&reply.body).unwrap();
                    let head = format!("HTTP/1.1 {} Reply\r\nContent-Type: application/json\r\nContent-Length: {}\r\nRetry-After: {retry_after}\r\nConnection: close\r\n\r\n", reply.status, body.len());
                    if path == "/v1/leases" {
                        timeline.mark("lease reply ready");
                        let mut gate = lease_reply_gate.subscribe();
                        if held {
                            // Holding a lease reply must not keep the broker from
                            // accepting the release that ends that very request.
                            tokio::spawn(async move {
                                if gate.wait_for(|open| *open).await.is_ok() {
                                    write_broker_reply(&mut socket, head.as_bytes(), &body)
                                        .await
                                        .unwrap();
                                }
                            });
                            continue;
                        }
                        gate.wait_for(|open| *open).await.unwrap();
                    } else if path.ends_with("/release") {
                        let mut gate = release_reply_gate.subscribe();
                        if !*gate.borrow() {
                            // A held release reply must not stall later leases.
                            let timeline = timeline.clone();
                            tokio::spawn(async move {
                                if gate.wait_for(|open| *open).await.is_ok() {
                                    timeline.mark(format!(
                                        "broker reply {path} status={}",
                                        reply.status
                                    ));
                                    let sent =
                                        write_broker_reply(&mut socket, head.as_bytes(), &body)
                                            .await
                                            .unwrap();
                                    timeline.mark(format!("broker reply {path} sent={sent}"));
                                }
                            });
                            continue;
                        }
                    }
                    timeline.mark(format!("broker reply {path} status={}", reply.status));
                    let sent = write_broker_reply(&mut socket, head.as_bytes(), &body)
                        .await
                        .unwrap();
                    timeline.mark(format!("broker reply {path} sent={sent}"));
                }
            }
        });
        Self {
            timeline,
            host_address,
            route: HostedJobState {
                broker_url,
                token_source: BrokerTokenSource::Fake,
                ..HostedJobState::default()
            },
            broker,
            requests,
            lease_bodies,
            lease_answers,
            lease_replies,
            replacement_hosts,
            lease_hosts,
            release_replies,
            first_replies,
            first_bodies,
            replace_replies,
            replace_answers,
            tokens,
            iats,
            runs,
            run_claims,
            frames,
            client_hellos,
            finished,
            drop_lease,
            release_admitted,
            host_refusals,
            capacity,
            run_gate,
            after_accepted,
            after_run_gate,
            attach_lifecycle,
            attach_auth_refusals,
            attach_history_expired,
            cut_replay,
            drop_follow,
            unanswered_lease,
            has_no_commits,
            lease_reply_gate,
            release_reply_gate,
            tasks: vec![host_task, http_task],
        }
    }
    pub fn config(&self) -> Config {
        Config {
            runner_instance: "test".into(),
            // The older client built by scripts/mixed-version.py reads this
            // config too. It knows network_routing but not linux_jobs_online_by_default.
            network_routing: false,
            broker_url: Some(self.route.broker_url.clone()),
            broker_token_source: BrokerTokenSource::Fake,
            ..Config::default()
        }
    }
    pub fn request(path: &Path) -> RunRequest {
        RunRequest::new(
            path.to_str().unwrap(),
            path.to_str().unwrap(),
            path.to_str().unwrap(),
            "true",
        )
        .with_timeout(30)
        .with_weight_hint(2)
    }
}

async fn write_broker_reply(
    socket: &mut (impl tokio::io::AsyncWrite + Unpin),
    head: &[u8],
    body: &[u8],
) -> io::Result<bool> {
    let written = async {
        socket.write_all(head).await?;
        socket.write_all(body).await
    }
    .await;
    match written {
        Ok(()) => Ok(true),
        // A rewind or shutdown can cancel the client's HTTP request after the
        // broker read it. Keep serving other requests on the same fake broker.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

#[tokio::test]
async fn broker_reply_tolerates_disconnect_before_headers() {
    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\n\r\n";
    let body = [b'x'; 64];
    let (mut server, client) = tokio::io::duplex(head.len());
    drop(client);
    assert!(!write_broker_reply(&mut server, head, &body).await.unwrap());
}

#[tokio::test]
async fn broker_reply_tolerates_disconnect_during_body() {
    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\n\r\n";
    let body = [b'x'; 64];
    let (mut server, mut client) = tokio::io::duplex(head.len());
    let reply = tokio::spawn(async move { write_broker_reply(&mut server, head, &body).await });
    let mut received = vec![0; head.len()];
    client.read_exact(&mut received).await.unwrap();
    assert_eq!(received, head);
    drop(client);
    assert!(!reply.await.unwrap().unwrap());
}

/// Milliseconds of runtime the `SettleThenDrop` host reports per vCPU; the
/// broker settles `vcpus * SETTLED_RUNTIME_MS` and the replayed
/// `HostedTerminal` bills the same amount.
pub const SETTLED_RUNTIME_MS: u64 = 3000;

/// A job's claim on the harness tenant, released at completion or disconnect.
struct HeldClaim(Arc<Mutex<Option<TenantCapacity>>>, String);
impl Drop for HeldClaim {
    fn drop(&mut self) {
        if let Some(tenant) = self.0.lock().unwrap().as_mut() {
            tenant.end(&self.1);
        }
    }
}

struct QuietAttachGuard(Arc<tokio::sync::watch::Sender<(usize, usize, usize)>>);
impl Drop for QuietAttachGuard {
    fn drop(&mut self) {
        self.0.send_modify(|(_, closed, _)| *closed += 1);
    }
}

/// The `SettleThenDrop` job's sequenced records: `Started`, then one output
/// record per `SETTLED_OUTPUT` entry.
fn settled_records(id: Uuid) -> Vec<(u64, Frame)> {
    let mut records = vec![(
        0,
        Frame::Started {
            job_id: id,
            seq: 0,
            queue_wait_ms: 0,
            started_at_ms: 1_730_000_000_000,
            path_mapping: None,
        },
    )];
    for (seq, bytes) in (1..).zip(SETTLED_OUTPUT) {
        records.push((
            seq,
            Frame::Output(Output::new(
                seq,
                OutputStream::Stdout,
                BytePayload(bytes.to_vec()),
            )),
        ));
    }
    records
}

/// Writes the frames a test queued for a run. `Started` is given the run's
/// ID, which the test cannot know when it queues the frame.
async fn write_test_frames<W: tokio::io::AsyncWrite + Unpin>(
    socket: &mut W,
    frames: &Mutex<Vec<Frame>>,
    id: Uuid,
) {
    let frames = std::mem::take(&mut *frames.lock().unwrap());
    for mut frame in frames {
        if let Frame::Started { job_id, .. } = &mut frame {
            *job_id = id;
        }
        motor_protocol::write_frame_async(socket, &frame)
            .await
            .unwrap();
    }
}

fn vm_platform(platform: &str) -> Option<motor_protocol::Platform> {
    match platform {
        "macos-arm64" => Some(motor_protocol::Platform::Macos),
        "windows-x64" => Some(motor_protocol::Platform::Windows),
        _ => None,
    }
}

/// The run connection of `Behavior::SettleThenDrop`: ck-motor receives the
/// acknowledgement, `Started` and the first output record. The job then ends
/// on the host, which reports its usage to the broker (settling the job there)
/// and drops the connection before the last output record and the terminal
/// are delivered.
async fn settle_then_drop<W: tokio::io::AsyncWrite + Unpin>(
    socket: &mut W,
    broker: &Mutex<FakeBroker>,
    claims: &Claims,
    network: Option<Network>,
) {
    let id = Uuid::parse_str(&claims.jti).unwrap();
    let mut accepted = Accepted::new(id, 0);
    accepted.network = network;
    accepted.platform = vm_platform(&claims.platform);
    motor_protocol::write_frame_async(socket, &Frame::Accepted(accepted))
        .await
        .unwrap();
    for (_, frame) in settled_records(id).into_iter().take(2) {
        motor_protocol::write_frame_async(socket, &frame)
            .await
            .unwrap();
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let usage = Usage {
        job_id: claims.jti.clone(),
        vcpus: claims.vcpus,
        started_at_ms: now_ms - SETTLED_RUNTIME_MS,
        ended_at_ms: now_ms,
        mem_peak_mib: None,
        egress_bytes: None,
        outcome: UsageOutcome::Exit,
        mem_working_peak_mib: None,
        mem_over_mib_ms: None,
        oom_kill: None,
    };
    let body = serde_json::to_vec(&usage).unwrap();
    let path = "/v1/hosts/test-host/usage";
    let headers = HostHeaders::sign(
        "test-host",
        "POST",
        path,
        &body,
        now_ms,
        now_ms * 1000,
        &SigningKey::from_bytes(&HOST_MACHINE_SEED),
    )
    .unwrap();
    let reply = broker.lock().unwrap().handle(
        BrokerRequest {
            content_type: Some("application/json"),
            method: "POST",
            path,
            bearer: None,
            host_headers: Some(&headers),
            body: &body,
        },
        now_ms,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        reply.body["settled_vcpu_ms"],
        u64::from(claims.vcpus) * SETTLED_RUNTIME_MS
    );
}

/// An attach to the ended `SettleThenDrop` job: the host replays its retained
/// records from the caller's cursor, then the terminal and the hosted
/// settlement it already reported. It reports no usage again.
async fn replay_settled<W: tokio::io::AsyncWrite + Unpin>(
    socket: &mut W,
    claims: &Claims,
    from_seq: u64,
) {
    let id = Uuid::parse_str(&claims.jti).unwrap();
    for (seq, frame) in settled_records(id) {
        if seq >= from_seq {
            motor_protocol::write_frame_async(socket, &frame)
                .await
                .unwrap();
        }
    }
    for frame in [
        Frame::Terminal(
            TerminalRecord::new(
                id,
                Outcome::Exit {
                    code: SETTLED_EXIT_CODE,
                },
                SETTLED_RUNTIME_MS,
                0,
                0,
            )
            .with_ran(Ran::Remote),
        ),
        Frame::HostedTerminal(HostedTerminal {
            job_id: id,
            placement: "first_party/test-host".into(),
            billed_vcpu_ms: u64::from(claims.vcpus) * SETTLED_RUNTIME_MS,
            max_runtime_s: claims.max_s,
        }),
    ] {
        motor_protocol::write_frame_async(socket, &frame)
            .await
            .unwrap();
    }
}

pub const OWNER_REPLAY_RECORDS: u64 = 64;
pub const OWNER_REPLAY_BYTES: usize = 32 * 1024;

fn owner_terminal(id: Uuid) -> TerminalRecord {
    let mut terminal =
        TerminalRecord::new(id, Outcome::Exit { code: 41 }, 125, 0, 0).with_ran(Ran::Remote);
    terminal.wall_ms = 125;
    terminal
}

#[tokio::test]
async fn owner_replay_flushes_output_and_terminal_before_waiting_for_peer() {
    let (server, mut client) = tokio::io::duplex(64 * 1024);
    // Hold the last output in a write buffer even when the socket is writable.
    // TLS can also accept a write before all its ciphertext reaches the peer.
    let mut server = tokio::io::BufStream::with_capacity(4096, 128 * 1024, server);
    let gate = tokio::sync::watch::channel(false).0;
    let server_gate = gate.clone();
    let id = Uuid::now_v7();
    let replay = tokio::spawn(async move {
        replay_owner(
            &mut server,
            id,
            OWNER_REPLAY_RECORDS - 1,
            &server_gate,
            "test-host",
            60,
            &Timeline::new(),
        )
        .await;
    });
    let frame = tokio::time::timeout(
        Duration::from_secs(2),
        motor_protocol::read_frame_async(&mut client),
    )
    .await
    .expect("replay output must be flushed while the terminal gate is closed")
    .unwrap()
    .unwrap();
    let Frame::Output(output) = frame else {
        panic!("expected the final replay output")
    };
    assert_eq!(output.seq, OWNER_REPLAY_RECORDS - 1);
    assert_eq!(output.bytes.0, vec![63; OWNER_REPLAY_BYTES]);
    assert!(!*gate.borrow());
    gate.send_replace(true);
    for terminal in [true, false] {
        let frame = tokio::time::timeout(
            Duration::from_secs(2),
            motor_protocol::read_frame_async(&mut client),
        )
        .await
        .expect("terminal batch must be flushed before waiting for disconnect")
        .unwrap()
        .unwrap();
        if terminal {
            assert!(matches!(frame, Frame::Terminal(record) if record.job_id == id));
        } else {
            assert!(matches!(frame, Frame::HostedTerminal(record) if record.job_id == id));
        }
    }
    drop(client);
    replay.await.unwrap();
}

async fn replay_owner(
    tls: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    id: Uuid,
    cursor: u64,
    gate: &tokio::sync::watch::Sender<bool>,
    host: &str,
    max_runtime_s: u64,
    timeline: &Timeline,
) {
    for seq in cursor..OWNER_REPLAY_RECORDS {
        timeline.mark(format!("host output seq={seq} writing"));
        if motor_protocol::write_frame_async(
            tls,
            &Frame::Output(Output::new(
                seq,
                OutputStream::Stdout,
                BytePayload(vec![seq as u8; OWNER_REPLAY_BYTES]),
            )),
        )
        .await
        .is_err()
        {
            return;
        }
        timeline.mark(format!("host output seq={seq} written"));
    }
    // The caller drains output before opening the terminal gate. Flush any TLS
    // ciphertext still buffered by the last write before waiting for the gate.
    if tls.flush().await.is_err() {
        return;
    }
    timeline.mark("host replay output flushed");
    let mut gate = gate.subscribe();
    while !*gate.borrow_and_update() {
        tokio::select! {
            _ = gate.changed() => {},
            frame = motor_protocol::read_frame_async(tls) => {
                if !matches!(frame, Ok(Some(Frame::Heartbeat { .. }))) { return; }
            },
        }
    }
    for frame in [
        Frame::Terminal(owner_terminal(id)),
        Frame::HostedTerminal(HostedTerminal {
            job_id: id,
            placement: format!("first_party/{host}"),
            billed_vcpu_ms: 6001,
            max_runtime_s,
        }),
    ] {
        if motor_protocol::write_frame_async(tls, &frame)
            .await
            .is_err()
        {
            return;
        }
    }
    // Keep the connection open, but send the result before waiting for ck-motor
    // (the peer) to disconnect.
    if tls.flush().await.is_err() {
        return;
    }
    while motor_protocol::read_frame_async(tls)
        .await
        .is_ok_and(|frame| frame.is_some())
    {}
}
