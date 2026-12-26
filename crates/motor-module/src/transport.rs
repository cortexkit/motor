use crate::diagnostics::{record_unreachable, UnreachableStep};
use motor_protocol::*;
use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

pub trait Duplex: AsyncRead + AsyncWrite + Unpin + Send + Any {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Any> Duplex for T {}

pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub(crate) struct HostedHelloRefusal(pub(crate) String);
impl std::fmt::Display for HostedHelloRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("host refused tenant runner initialization")
    }
}
impl std::error::Error for HostedHelloRefusal {}
type ConnectFuture<'a> = Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + 'a>>;

pub trait Connector: Send + Sync {
    fn connect(&self, id: Uuid) -> ConnectFuture<'_>;
    fn connect_to<'a>(
        &'a self,
        id: Uuid,
        _instance: &'a str,
        state_root: Option<&'a str>,
    ) -> ConnectFuture<'a> {
        if state_root.is_some() {
            return Box::pin(async {
                Err(io::Error::other(
                    "connector does not support instance routing",
                ))
            });
        }
        self.connect(id)
    }
}

pub(crate) struct InstanceConnector {
    pub connector: Arc<dyn Connector>,
    pub target: crate::config::RunnerTarget,
}
impl InstanceConnector {
    pub(crate) fn handshake_context(&self, initiator: &'static str) -> HandshakeContext<'_> {
        HandshakeContext::new(initiator, "build-server")
    }
}
impl Connector for InstanceConnector {
    fn connect(
        &self,
        id: Uuid,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + '_>> {
        self.connector
            .connect_to(id, &self.target.instance, self.target.state_root.as_deref())
    }
}

// Boxing decoded frames allocates for every message and makes each consumer
// unpack a wrapper before it can handle the protocol variant.
pub(crate) use motor_protocol::DecodedFrame as Incoming;
/// A frame, whether the peer reads payload records, and where the result goes.
type WriteRequest = (Frame, bool, oneshot::Sender<io::Result<()>>);

pub(crate) struct Channel {
    pub return_paths: bool,
    /// The runner's Hello advertised chunked returned files.
    pub return_chunked: bool,
    pub return_chunked_max_bytes: u64,
    pub gate_jobs: bool,
    pub sibling_paths: bool,
    /// The runner's Hello advertised Git dependency bundles with prerequisites.
    pub dependency_deltas: bool,
    /// The Hello on this connection said that its peer reads payload records, so
    /// file chunks go out as those. An older peer would drop the connection.
    pub payload_records: bool,
    pub platforms: Vec<String>,
    tx: mpsc::Sender<WriteRequest>,
    rx: mpsc::Receiver<io::Result<Incoming>>,
    pending: VecDeque<io::Result<Incoming>>,
    heartbeat_enabled: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}
impl Drop for Channel {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct HandshakeContext<'a> {
    initiator: &'static str,
    endpoint: &'a str,
}

impl<'a> HandshakeContext<'a> {
    pub(crate) fn new(initiator: &'static str, endpoint: &'a str) -> Self {
        Self {
            initiator,
            endpoint,
        }
    }

    #[cfg(test)]
    pub(crate) const TEST: Self = Self {
        initiator: "test",
        endpoint: "test-runner",
    };

    fn is_background(self) -> bool {
        matches!(self.initiator, "health_probe" | "runner_status")
    }
}

#[derive(Default)]
enum EndpointReachability {
    #[default]
    Unknown,
    Reachable,
    Unreachable {
        since: Instant,
        failed_attempts: u64,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum HandshakeFailureLog {
    Warn,
    Debug,
}

#[derive(Debug, PartialEq, Eq)]
struct HandshakeRecovery {
    failed_attempts: u64,
    down_for_ms: u64,
}

/// Per-endpoint handshake reachability, shared by every connection in this
/// process. Background polls hit a down runner every few seconds, so only the
/// first failure of an outage warns and the first success after it logs the
/// recovery; handshakes for a specific job warn on every failure.
#[derive(Default)]
struct HandshakeReachability(HashMap<String, EndpointReachability>);

impl HandshakeReachability {
    fn failed(&mut self, context: HandshakeContext<'_>, now: Instant) -> HandshakeFailureLog {
        let state = self.0.entry(context.endpoint.to_owned()).or_default();
        match state {
            EndpointReachability::Unknown | EndpointReachability::Reachable => {
                *state = EndpointReachability::Unreachable {
                    since: now,
                    failed_attempts: 1,
                };
                HandshakeFailureLog::Warn
            }
            EndpointReachability::Unreachable {
                failed_attempts, ..
            } => {
                *failed_attempts += 1;
                if context.is_background() {
                    HandshakeFailureLog::Debug
                } else {
                    HandshakeFailureLog::Warn
                }
            }
        }
    }

    fn succeeded(&mut self, endpoint: &str, now: Instant) -> Option<HandshakeRecovery> {
        let state = self.0.entry(endpoint.to_owned()).or_default();
        match std::mem::replace(state, EndpointReachability::Reachable) {
            EndpointReachability::Unreachable {
                since,
                failed_attempts,
            } => Some(HandshakeRecovery {
                failed_attempts,
                down_for_ms: now.duration_since(since).as_millis() as u64,
            }),
            EndpointReachability::Unknown | EndpointReachability::Reachable => None,
        }
    }
}

fn handshake_reachability() -> &'static StdMutex<HandshakeReachability> {
    static REACHABILITY: OnceLock<StdMutex<HandshakeReachability>> = OnceLock::new();
    REACHABILITY.get_or_init(StdMutex::default)
}

struct HandshakeAttempt<'a> {
    id: Uuid,
    context: HandshakeContext<'a>,
    number: usize,
    step: UnreachableStep,
    hello_sent_at: Option<tokio::time::Instant>,
    in_flight: bool,
}

impl HandshakeAttempt<'_> {
    fn succeeded(&mut self) {
        self.in_flight = false;
        let recovery = handshake_reachability()
            .lock()
            .expect("handshake reachability lock poisoned")
            .succeeded(self.context.endpoint, Instant::now());
        if let Some(HandshakeRecovery {
            failed_attempts,
            down_for_ms,
        }) = recovery
        {
            tracing::info!(
                endpoint = self.context.endpoint,
                failed_attempts,
                down_for_ms,
                "runner handshake recovered"
            );
        }
    }

    fn failed(&mut self, cause: &dyn std::fmt::Display) {
        self.in_flight = false;
        let elapsed_ms = self
            .hello_sent_at
            .map(|sent| sent.elapsed().as_millis() as u64);
        let decision = handshake_reachability()
            .lock()
            .expect("handshake reachability lock poisoned")
            .failed(self.context, Instant::now());
        macro_rules! log_failure {
            ($level:expr) => {
                tracing::event!(
                    $level,
                    job_or_workspace_id = %self.id,
                    attempt = self.number,
                    step = self.step.label(),
                    cause = %cause,
                    initiator = self.context.initiator,
                    elapsed_ms,
                    endpoint = self.context.endpoint,
                    "runner handshake attempt failed"
                )
            };
        }
        match decision {
            HandshakeFailureLog::Warn => log_failure!(tracing::Level::WARN),
            HandshakeFailureLog::Debug => log_failure!(tracing::Level::DEBUG),
        }
    }
}

impl Drop for HandshakeAttempt<'_> {
    fn drop(&mut self) {
        // A caller can impose a shorter deadline than the hello exchange's
        // own timeout. Its cancellation still needs the active pipe's tail.
        if self.in_flight {
            self.failed(&"interrupted before completion");
        }
    }
}

impl Channel {
    /// Exchange hello once on a TLS connection already authenticated by its lease.
    /// Preserve explicit host refusals before starting the generic frame reader;
    /// retryable transport failures need a fresh lease, never SSH's retry loop.
    pub(crate) async fn from_hosted(mut pipe: Box<dyn Duplex>) -> io::Result<Self> {
        write_frame_async(
            &mut pipe,
            &Frame::Hello {
                return_paths: false,
                return_chunked_max_bytes: None,
                job_vm_memory_mib: None,
                return_chunked: false,
                queue_move: false,
                sibling_paths: false,
                dependency_deltas: false,
                // Every connection's reader below accepts payload records.
                payload_records: true,
                protocol_version: PROTOCOL_VERSION,
                started: true,
                default_branch_tip: false,
                gate_jobs: true,
                platforms: Vec::new(),
            },
        )
        .await?;
        pipe.flush().await?;
        loop {
            let length = pipe.read_u32().await? as usize;
            if length > MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "oversized hosted runner hello",
                ));
            }
            let mut bytes = vec![0; length];
            pipe.read_exact(&mut bytes).await?;
            let value: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(io::Error::other)?;
            if value["type"] == "lease_refused" {
                let reason = value["reason"]
                    .as_str()
                    .ok_or_else(|| io::Error::other("invalid hosted refusal"))?;
                return Err(io::Error::other(HostedHelloRefusal(reason.to_owned())));
            }
            let frame: Frame = serde_json::from_value(value).map_err(io::Error::other)?;
            match frame {
                Frame::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    platforms,
                    gate_jobs,
                    return_paths,
                    return_chunked,
                    return_chunked_max_bytes,
                    sibling_paths,
                    dependency_deltas,
                    payload_records,
                    ..
                } => {
                    let mut channel = Self::new(pipe);
                    channel.platforms = platforms;
                    channel.gate_jobs = gate_jobs;
                    channel.return_paths = return_paths;
                    channel.return_chunked = return_chunked;
                    channel.return_chunked_max_bytes = return_chunked_max_bytes
                        .unwrap_or(motor_protocol::RETURN_CHUNKED_MAX_BYTES_CAP);
                    channel.sibling_paths = sibling_paths;
                    channel.dependency_deltas = dependency_deltas;
                    channel.payload_records = payload_records;
                    channel.enable_heartbeats();
                    return Ok(channel);
                }
                Frame::Hello { .. } => {
                    return Err(io::Error::other("hosted runner protocol version mismatch"))
                }
                Frame::Heartbeat { .. } => continue,
                _ => return Err(io::Error::other("invalid hosted runner hello")),
            }
        }
    }
    pub async fn open(
        connector: &dyn Connector,
        id: Uuid,
        context: HandshakeContext<'_>,
    ) -> Result<Self, RefusalReason> {
        Self::open_with_cause(connector, id, context)
            .await
            .map_err(|(reason, _)| reason)
    }
    pub async fn open_with_cause(
        connector: &dyn Connector,
        id: Uuid,
        context: HandshakeContext<'_>,
    ) -> Result<Self, (RefusalReason, String)> {
        enum AttemptFailure {
            Step(UnreachableStep, String),
            UnexpectedFrame,
            VersionMismatch(u32),
        }

        // This bound includes connecting and the complete hello exchange,
        // rather than restarting a timer for every heartbeat before hello.
        let refuse = |step, cause: &dyn std::fmt::Display| {
            record_unreachable(id, step, cause);
            (
                RefusalReason::Unreachable,
                format!("{}: {cause}", step.label()),
            )
        };
        let mut attempt = HandshakeAttempt {
            id,
            context,
            number: 0,
            step: UnreachableStep::Connect,
            hello_sent_at: None,
            in_flight: false,
        };
        let mut last_failure = None;
        let started = tokio::time::Instant::now();
        let advance = |attempt: &mut HandshakeAttempt, step: UnreachableStep| {
            attempt.step = step;
            tracing::info!(job_or_workspace_id = %id, step = step.label(), elapsed_ms = started.elapsed().as_millis() as u64, "runner handshake advanced");
        };
        tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            let mut backoff = Duration::from_millis(250);
            loop {
                attempt.number += 1;
                attempt.step = UnreachableStep::Connect;
                attempt.hello_sent_at = None;
                attempt.in_flight = true;
                let result = async {
                    let pipe = connector.connect(id).await.map_err(|error| {
                        AttemptFailure::Step(UnreachableStep::Connect, error.to_string())
                    })?;
                    advance(&mut attempt, UnreachableStep::HelloSend);
                    let mut channel = Self::new(pipe);
                    channel
                        .send(Frame::Hello { return_paths: false, return_chunked_max_bytes: None, job_vm_memory_mib: None, return_chunked: false, queue_move: false, sibling_paths: false, dependency_deltas: false, payload_records: true, protocol_version: PROTOCOL_VERSION,
                        started: true,
                        default_branch_tip: false,
                        gate_jobs: true,
                        platforms: Vec::new(), })
                        .await
                        .map_err(|error| {
                            AttemptFailure::Step(UnreachableStep::HelloSend, error.to_string())
                        })?;
                    attempt.hello_sent_at = Some(tokio::time::Instant::now());
                    advance(&mut attempt, UnreachableStep::HelloRecv);
                    match channel.next().await.map_err(|error| {
                        AttemptFailure::Step(UnreachableStep::HelloRecv, error.to_string())
                    })? {
                        Incoming::Frame(Frame::Hello { protocol_version, platforms, gate_jobs, return_paths, return_chunked, return_chunked_max_bytes, sibling_paths, dependency_deltas, payload_records, .. })
                            if protocol_version == PROTOCOL_VERSION =>
                        {
                            channel.platforms = platforms;
                            channel.gate_jobs = gate_jobs;
                            channel.return_paths = return_paths;
                            channel.return_chunked = return_chunked;
                            channel.return_chunked_max_bytes = return_chunked_max_bytes.unwrap_or(motor_protocol::RETURN_CHUNKED_MAX_BYTES_CAP);
                            channel.sibling_paths = sibling_paths;
                            channel.dependency_deltas = dependency_deltas;
                            channel.payload_records = payload_records;
                            channel.enable_heartbeats();
                            tracing::info!(job_or_workspace_id = %id, elapsed_ms = started.elapsed().as_millis() as u64, "runner handshake complete");
                            Ok(channel)
                        }
                        Incoming::Frame(Frame::Hello { protocol_version, .. }) => {
                            Err(AttemptFailure::VersionMismatch(protocol_version))
                        }
                        _ => Err(AttemptFailure::UnexpectedFrame),
                    }
                }
                .await;

                match result {
                    Ok(channel) => {
                        attempt.succeeded();
                        return Ok(channel);
                    }
                    Err(AttemptFailure::VersionMismatch(protocol_version)) => {
                        let cause = format!(
                            "runner protocol version {protocol_version}, expected {PROTOCOL_VERSION}"
                        );
                        attempt.failed(&cause);
                        return Err((
                            RefusalReason::RunnerVersionMismatch,
                            cause,
                        ));
                    }
                    Err(AttemptFailure::UnexpectedFrame) => {
                        let cause = "runner sent a non-hello first frame";
                        attempt.failed(&cause);
                        return Err(refuse(UnreachableStep::UnexpectedFrame, &cause));
                    }
                    Err(AttemptFailure::Step(step, cause)) => {
                        attempt.failed(&cause);
                        last_failure = Some(format!("{}: {cause}", step.label()));
                        tracing::info!(
                            job_or_workspace_id = %id,
                            step = step.label(),
                            cause = %cause,
                            attempt = attempt.number,
                            backoff_ms = backoff.as_millis() as u64,
                            "retrying runner handshake"
                        );
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(2));
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            let stage = attempt.step.label();
            let mut cause = format!(
                "no runner hello within {}s; still waiting in {stage}",
                started.elapsed().as_secs()
            );
            if attempt.in_flight {
                attempt.failed(&cause);
            }
            if let Some(last_failure) = last_failure {
                cause.push_str(&format!("; last attempt failed at {last_failure}"));
            }
            Err(refuse(
                UnreachableStep::Timeout15s,
                &cause,
            ))
        })
    }
    fn new(pipe: Box<dyn Duplex>) -> Self {
        Self::for_caller(pipe, crate::caller_paths::CALLER)
    }
    /// All job frames pass through the two tasks below, so this is where a
    /// caller's folder gets the name that runners know, and gets its own back.
    fn for_caller(pipe: Box<dyn Duplex>, caller: crate::caller_paths::Caller) -> Self {
        let (mut read, mut write) = tokio::io::split(pipe);
        let (tx, mut writes) = mpsc::channel::<WriteRequest>(2);
        let (incoming, rx) = mpsc::channel(16);
        let (broken_tx, mut read_broken) = tokio::sync::watch::channel(false);
        let (heartbeat_enabled, mut heartbeat_state) = watch::channel(false);
        let (peer_activity, last_frame) = watch::channel(tokio::time::Instant::now());
        let reading = tokio::spawn(async move {
            loop {
                let mut frame_started = false;
                let result = async {
                    let mut first = [0; 1];
                    // A peer can finish its reply and close input while a
                    // heartbeat write fails. Drain readable frames before
                    // treating an outbound failure as an empty response stream.
                    tokio::select! {
                        biased;
                        result = read_exact_active(&mut read, &mut first) => result?,
                        _ = read_broken.wait_for(|failed| *failed) => return Err(io::Error::other("channel write failed")),
                    }
                    frame_started = true;
                    // Return the boundary byte to the shared reader. Once a
                    // frame starts, an outbound failure must not truncate it.
                    let mut prefixed = first.as_slice().chain(ActiveReader::new(&mut read));
                    let mut record = motor_protocol::read_record_async(&mut prefixed)
                        .await?
                        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated frame"))?;
                    if let Incoming::Frame(frame) = &mut record {
                        caller.incoming(frame)?;
                    }
                    Ok(record)
                }
                .await;
                match result {
                    Ok(frame) => {
                        peer_activity.send_replace(tokio::time::Instant::now());
                        if incoming.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::UnexpectedEof && !frame_started =>
                    {
                        tracing::debug!("runner closed stream at a frame boundary");
                        let _ = incoming.send(Err(error)).await;
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "runner frame read/decode failed; reconnecting job stream");
                        // Preserve the cause for the job owner, which can name
                        // the job and lifecycle step in its diagnostic.
                        let _ = incoming.send(Err(error)).await;
                        break;
                    }
                }
            }
        });
        let writing = tokio::spawn(async move {
            let mut heartbeat = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_secs(1),
                Duration::from_secs(1),
            );
            loop {
                let (mut frame, payload_records, ack) = tokio::select! {
                    request = writes.recv() => match request { Some((f, p, a)) => (f, p, Some(a)), None => break },
                    _ = heartbeat.tick(), if *heartbeat_state.borrow() => (Frame::Heartbeat { queue_wait_ms: None, queue_status: None, setup: None }, false, None),
                    changed = heartbeat_state.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        continue;
                    }
                };
                let result = match caller.outgoing(&mut frame) {
                    Ok(()) => {
                        write_active_with_peer(
                            &mut write,
                            &frame,
                            payload_records,
                            Some(&last_frame),
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                let failed = result.is_err();
                if let Some(ack) = ack {
                    let _ = ack.send(result);
                }
                if failed {
                    let _ = broken_tx.send(true);
                    break;
                }
            }
        });
        Self {
            gate_jobs: false,
            return_paths: false,
            return_chunked: false,
            return_chunked_max_bytes: motor_protocol::RETURN_CHUNKED_MAX_BYTES_CAP,
            sibling_paths: false,
            dependency_deltas: false,
            payload_records: false,
            platforms: Vec::new(),
            tx,
            rx,
            pending: VecDeque::new(),
            heartbeat_enabled,
            tasks: vec![reading, writing],
        }
    }
    fn enable_heartbeats(&self) {
        let _ = self.heartbeat_enabled.send(true);
    }
    pub async fn send(&self, frame: Frame) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send((frame, self.payload_records, tx))
            .await
            .map_err(|_| io::Error::other("channel detached"))?;
        rx.await.map_err(|_| io::Error::other("channel detached"))?
    }
    /// Finish dropping both transport halves before another connection takes over.
    pub async fn close(mut self) {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
    }
    /// Drain the bounded inbox while an upload is backpressured. Report live
    /// progress now, but retain every frame for `next_job` in wire order.
    pub async fn send_upload(
        &mut self,
        frame: Frame,
        mut progress: impl FnMut(&Incoming),
    ) -> io::Result<()> {
        let tx = self.tx.clone();
        let payload_records = self.payload_records;
        let sending = async move {
            let (ack, received) = oneshot::channel();
            tx.send((frame, payload_records, ack))
                .await
                .map_err(|_| io::Error::other("channel detached"))?;
            received
                .await
                .map_err(|_| io::Error::other("channel detached"))?
        };
        tokio::pin!(sending);
        let mut open = true;
        loop {
            tokio::select! {
                result = &mut sending => return result,
                incoming = self.rx.recv(), if open => match incoming {
                    Some(incoming) => {
                        if let Ok(frame) = &incoming {
                            progress(frame);
                        }
                        self.pending.push_back(incoming);
                    }
                    None => open = false,
                },
            }
        }
    }
    pub async fn next(&mut self) -> io::Result<Incoming> {
        loop {
            match self.next_job().await? {
                Incoming::Frame(Frame::Heartbeat { .. }) => continue,
                frame => return Ok(frame),
            }
        }
    }
    /// Job followers consume heartbeats too, since they carry queue lifecycle.
    pub async fn next_job(&mut self) -> io::Result<Incoming> {
        if let Some(frame) = self.pending.pop_front() {
            return frame;
        }
        self.rx
            .recv()
            .await
            .ok_or_else(|| io::Error::other("channel detached"))?
    }
}
#[cfg(test)]
#[path = "transport_retry_tests.rs"]
mod transport_retry_tests;

#[cfg(test)]
#[path = "transport_payload_tests.rs"]
mod transport_payload_tests;

#[cfg(test)]
mod hello_tests {
    use super::*;

    struct OneConnection(StdMutex<Option<tokio::io::DuplexStream>>);

    impl Connector for OneConnection {
        fn connect(
            &self,
            _: Uuid,
        ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn Duplex>>> + Send + '_>> {
            Box::pin(async {
                Ok(Box::new(self.0.lock().unwrap().take().unwrap()) as Box<dyn Duplex>)
            })
        }
    }

    #[tokio::test]
    async fn hosted_hello_offers_no_default_branch_tip_and_keeps_the_runners_capabilities() {
        for capable in [false, true] {
            let (client, mut peer) = tokio::io::duplex(4096);
            let server = async {
                let hello = read_frame_async(&mut peer).await.unwrap().unwrap();
                assert!(matches!(
                    hello,
                    Frame::Hello {
                        default_branch_tip: false,
                        gate_jobs: true,
                        ..
                    }
                ));
                write_frame_async(
                    &mut peer,
                    &Frame::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        started: true,
                        default_branch_tip: capable,
                        gate_jobs: true,
                        return_paths: false,
                        return_chunked_max_bytes: None,
                        job_vm_memory_mib: None,
                        return_chunked: false,
                        queue_move: false,
                        sibling_paths: true,
                        dependency_deltas: capable,
                        payload_records: false,
                        platforms: vec!["linux".into()],
                    },
                )
                .await
                .unwrap();
            };
            let (channel, ()) = tokio::join!(Channel::from_hosted(Box::new(client)), server);
            let channel = channel.unwrap();
            assert!(channel.sibling_paths);
            assert_eq!(channel.dependency_deltas, capable);
        }
    }

    #[tokio::test]
    async fn hello_leaves_out_default_branch_tip_on_the_wire() {
        let (client, mut peer) = tokio::io::duplex(4096);
        let connector = OneConnection(StdMutex::new(Some(client)));
        let read_hello = async {
            let mut header = [0; 4];
            peer.read_exact(&mut header).await.unwrap();
            let mut payload = vec![0; u32::from_be_bytes(header) as usize];
            peer.read_exact(&mut payload).await.unwrap();
            let hello: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(hello["type"], "hello");
            assert_eq!(hello["gate_jobs"], true);
            assert!(hello.get("default_branch_tip").is_none(), "{hello}");
            write_active(
                &mut peer,
                &Frame::Hello {
                    return_paths: false,
                    return_chunked_max_bytes: None,
                    job_vm_memory_mib: None,
                    return_chunked: false,
                    queue_move: false,
                    sibling_paths: false,
                    dependency_deltas: false,
                    payload_records: false,
                    protocol_version: PROTOCOL_VERSION,
                    started: true,
                    default_branch_tip: false,
                    gate_jobs: false,
                    platforms: Vec::new(),
                },
            )
            .await
            .unwrap();
        };
        let (channel, ()) = tokio::join!(
            Channel::open(&connector, Uuid::now_v7(), HandshakeContext::TEST),
            read_hello
        );
        assert!(channel.is_ok());
    }

    #[tokio::test]
    async fn gate_capability_requires_a_positive_runner_hello() {
        for capable in [false, true] {
            let (client, mut peer) = tokio::io::duplex(4096);
            let connector = OneConnection(StdMutex::new(Some(client)));
            let server = async {
                assert!(matches!(
                    read_frame_async(&mut peer).await.unwrap(),
                    Some(Frame::Hello {
                        gate_jobs: true,
                        ..
                    })
                ));
                write_frame_async(
                    &mut peer,
                    &Frame::Hello {
                        return_paths: false,
                        return_chunked_max_bytes: None,
                        job_vm_memory_mib: None,
                        return_chunked: false,
                        queue_move: false,
                        sibling_paths: capable,
                        dependency_deltas: capable,
                        payload_records: false,
                        protocol_version: PROTOCOL_VERSION,
                        started: true,
                        default_branch_tip: false,
                        gate_jobs: capable,
                        platforms: Vec::new(),
                    },
                )
                .await
                .unwrap();
            };
            let (channel, ()) = tokio::join!(
                Channel::open(&connector, Uuid::now_v7(), HandshakeContext::TEST),
                server
            );
            let channel = channel.unwrap();
            assert_eq!(channel.gate_jobs, capable);
            assert_eq!(channel.sibling_paths, capable);
            assert_eq!(channel.dependency_deltas, capable);
        }
    }
}

#[cfg(test)]
mod disconnect_tests {
    use super::*;

    #[tokio::test]
    async fn boundary_eof_is_not_reported_as_a_truncated_frame() {
        let (client, server) = tokio::io::duplex(64);
        drop(server);
        let mut channel = Channel::new(Box::new(client));
        let error = channel.next().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(error.to_string(), "EOF at frame boundary");
    }

    #[tokio::test]
    async fn partial_body_eof_still_reports_truncation() {
        let (client, mut server) = tokio::io::duplex(64);
        server.write_all(&[0, 0, 0, 12, b'{']).await.unwrap();
        drop(server);
        let mut channel = Channel::new(Box::new(client));
        let error = channel.next().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(error.to_string(), "truncated JSON frame");
    }
    use std::task::{Context, Poll};
    struct FailedWriter;
    impl AsyncRead for FailedWriter {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for FailedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    struct FinalResponse {
        bytes: Vec<u8>,
        offset: usize,
        readable: bool,
        waker: Option<std::task::Waker>,
    }
    struct ResponseOnWriteFailure(Arc<StdMutex<FinalResponse>>);
    impl AsyncRead for ResponseOnWriteFailure {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let mut state = self.0.lock().unwrap();
            if !state.readable {
                state.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            let end = (state.offset + buffer.remaining()).min(state.bytes.len());
            buffer.put_slice(&state.bytes[state.offset..end]);
            state.offset = end;
            Poll::Ready(Ok(()))
        }
    }
    impl AsyncWrite for ResponseOnWriteFailure {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            let mut state = self.0.lock().unwrap();
            state.readable = true;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
            Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    #[tokio::test]
    async fn readable_final_response_survives_concurrent_write_failure() {
        let expected = Frame::Prepared {
            transfer_id: Uuid::now_v7(),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &expected).unwrap();
        let mut channel = Channel::new(Box::new(ResponseOnWriteFailure(Arc::new(StdMutex::new(
            FinalResponse {
                bytes,
                offset: 0,
                readable: false,
                waker: None,
            },
        )))));
        assert!(channel.send(Frame::Status).await.is_err());
        let incoming = channel
            .next()
            .await
            .expect("a failed write must not discard a readable final response");
        assert!(matches!(incoming, Incoming::Frame(frame) if frame == expected));
        assert!(channel.next().await.is_err());
    }

    /// Every connection to a runner is a `Channel`, so translating here covers
    /// all of them: submission, relay, reattach and replay.
    #[tokio::test]
    async fn a_windows_caller_and_its_runner_each_see_their_own_paths() {
        let (client, mut peer) = tokio::io::duplex(4096);
        let mut channel =
            Channel::for_caller(Box::new(client), crate::caller_paths::Caller::Windows);
        let have = |repository: &str| Frame::Have {
            repositories: vec![RepositoryCandidates {
                repository: repository.into(),
                commits: Vec::new(),
            }],
            git_dependencies: Vec::new(),
        };
        channel.send(have(r"C:\Users\Ana\shop")).await.unwrap();
        assert_eq!(
            read_frame_async(&mut peer).await.unwrap(),
            Some(have("/Users/win-c/Users/Ana/shop"))
        );
        // An uploading connection keeps early answers and hands them out later.
        let output = |seq, text: &str| {
            Frame::Output(Output::new(
                seq,
                OutputStream::Stdout,
                BytePayload(text.as_bytes().to_vec()),
            ))
        };
        for seq in [7, 9] {
            write_frame_async(&mut peer, &output(seq, "/Users/win-c/Users/Ana/shop/a.rs"))
                .await
                .unwrap();
        }
        channel.send_upload(Frame::Status, |_| {}).await.unwrap();
        for seq in [7, 9] {
            let Incoming::Frame(frame) = channel.next_job().await.unwrap() else {
                panic!("expected a known frame");
            };
            assert_eq!(frame, output(seq, "C:/Users/Ana/shop/a.rs"));
        }
    }

    #[tokio::test]
    async fn write_failure_wakes_next_without_waiting_for_read_timeout() {
        let mut channel = Channel::new(Box::new(FailedWriter));
        assert!(channel.send(Frame::Status).await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(250), channel.next())
                .await
                .expect("write failure must wake the reader")
                .is_err()
        );
    }
}

// Bound silence between actual I/O advances, not the duration of a large frame.
struct ActiveReader<R> {
    read: R,
    deadline: Pin<Box<tokio::time::Sleep>>,
}

impl<R> ActiveReader<R> {
    fn new(read: R) -> Self {
        Self {
            read,
            deadline: Box::pin(tokio::time::sleep(Duration::from_secs(60))),
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for ActiveReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.read).poll_read(cx, buf) {
            std::task::Poll::Ready(result) => {
                if result.is_ok() && buf.filled().len() > before {
                    self.deadline
                        .as_mut()
                        .reset(tokio::time::Instant::now() + Duration::from_secs(60));
                }
                std::task::Poll::Ready(result)
            }
            std::task::Poll::Pending => {
                if self.deadline.as_mut().poll(cx).is_ready() {
                    std::task::Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "read inactivity",
                    )))
                } else {
                    std::task::Poll::Pending
                }
            }
        }
    }
}

async fn read_exact_active<R: AsyncRead + Unpin>(
    read: &mut R,
    mut bytes: &mut [u8],
) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = tokio::time::timeout(Duration::from_secs(60), read.read(bytes))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "read inactivity"))??;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF at frame boundary",
            ));
        }
        bytes = &mut bytes[n..];
    }
    Ok(())
}
#[cfg(test)]
async fn write_active<W: AsyncWrite + Unpin>(write: &mut W, frame: &Frame) -> io::Result<()> {
    write_active_with_peer(write, frame, false, None).await
}

/// `payload_records` says that the peer reads file chunks as payload records.
async fn write_active_with_peer<W: AsyncWrite + Unpin>(
    write: &mut W,
    frame: &Frame,
    payload_records: bool,
    peer: Option<&watch::Receiver<tokio::time::Instant>>,
) -> io::Result<()> {
    let bytes = if payload_records && matches!(frame, Frame::BundleChunk { .. }) {
        motor_protocol::encode_payload_record(frame)?
    } else {
        let mut bytes = Vec::new();
        motor_protocol::write_frame(&mut bytes, frame)?;
        bytes
    };
    let mut offset = 0;
    while offset < bytes.len() {
        let n = wait_write_active(write.write(&bytes[offset..]), peer, "write inactivity").await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "frame write made no progress",
            ));
        }
        offset += n;
    }
    wait_write_active(write.flush(), peer, "flush inactivity").await
}

async fn wait_write_active<T>(
    operation: impl Future<Output = io::Result<T>>,
    peer: Option<&watch::Receiver<tokio::time::Instant>>,
    cause: &'static str,
) -> io::Result<T> {
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    // A full host spool can pause reads until an earlier checkout user exits.
    // Complete inbound frames keep the transport alive; the peer owns the
    // queue deadline and can refuse the job while the upload is still blocked.
    tokio::pin!(operation);
    loop {
        if let Ok(result) = tokio::time::timeout_at(deadline, &mut operation).await {
            return result;
        }
        if let Some(peer) = peer {
            deadline = *peer.borrow() + Duration::from_secs(60);
        }
        if deadline <= tokio::time::Instant::now() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, cause));
        }
    }
}

#[cfg(test)]
mod transfer_io_tests {
    use super::*;

    struct DelayedFlush(Pin<Box<tokio::time::Sleep>>);
    impl AsyncWrite for DelayedFlush {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            std::task::Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            self.0.as_mut().poll(cx).map(|()| Ok(()))
        }
        fn poll_shutdown(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn live_peer() -> (watch::Receiver<tokio::time::Instant>, JoinHandle<()>) {
        let (tx, rx) = watch::channel(tokio::time::Instant::now());
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if tx.send(tokio::time::Instant::now()).is_err() {
                    break;
                }
            }
        });
        (rx, task)
    }

    #[tokio::test(start_paused = true)]
    async fn live_peer_keeps_a_blocked_flush_alive() {
        let (peer, heartbeats) = live_peer();
        let mut write = DelayedFlush(Box::pin(tokio::time::sleep(Duration::from_secs(65))));
        write_active_with_peer(
            &mut write,
            &Frame::Heartbeat {
                queue_wait_ms: None,
                queue_status: None,
                setup: None,
            },
            false,
            Some(&peer),
        )
        .await
        .unwrap();
        heartbeats.abort();
        let _ = heartbeats.await;
    }

    #[tokio::test(start_paused = true)]
    async fn live_peer_keeps_a_blocked_write_alive_until_it_reads() {
        let (peer, heartbeats) = live_peer();
        let (mut write, mut read) = tokio::io::duplex(1);
        let receiver = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(85)).await;
            motor_protocol::read_frame_async(&mut read).await.unwrap()
        });
        let started = tokio::time::Instant::now();
        let frame = Frame::Heartbeat {
            queue_wait_ms: None,
            queue_status: None,
            setup: None,
        };
        write_active_with_peer(&mut write, &frame, false, Some(&peer))
            .await
            .unwrap();
        assert!(matches!(
            receiver.await.unwrap(),
            Some(Frame::Heartbeat { .. })
        ));
        assert_eq!(started.elapsed(), Duration::from_secs(85));
        heartbeats.abort();
        let _ = heartbeats.await;
    }

    #[tokio::test(start_paused = true)]
    async fn peer_silence_after_heartbeats_restores_the_inactivity_bound() {
        let (tx, peer) = watch::channel(tokio::time::Instant::now());
        let updates = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            tx.send_replace(tokio::time::Instant::now());
        });
        let (mut write, _unread) = tokio::io::duplex(1);
        let started = tokio::time::Instant::now();
        let error = write_active_with_peer(
            &mut write,
            &Frame::Heartbeat {
                queue_wait_ms: None,
                queue_status: None,
                setup: None,
            },
            false,
            Some(&peer),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(started.elapsed(), Duration::from_secs(90));
        updates.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn slow_reads_count_each_byte_not_total_frame_duration() {
        let (mut read, mut write) = tokio::io::duplex(1);
        let sender = tokio::spawn(async move {
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_secs(30)).await;
                write.write_all(&[42]).await.unwrap();
            }
        });
        let mut bytes = [0; 20];
        let start = tokio::time::Instant::now();
        read_exact_active(&mut read, &mut bytes).await.unwrap();
        assert_eq!(bytes, [42; 20]);
        assert_eq!(start.elapsed(), Duration::from_secs(600));
        sender.await.unwrap();
    }
    #[tokio::test(start_paused = true)]
    async fn slow_writes_count_each_byte_not_total_frame_duration() {
        let (mut write, mut read) = tokio::io::duplex(1);
        let mut expected = Vec::new();
        write_frame(
            &mut expected,
            &Frame::Heartbeat {
                queue_wait_ms: None,
                queue_status: None,
                setup: None,
            },
        )
        .unwrap();
        let receiver = tokio::spawn(async move {
            let mut bytes = Vec::new();
            while bytes.len() < expected.len() {
                tokio::time::sleep(Duration::from_secs(30)).await;
                bytes.push(read.read_u8().await.unwrap());
            }
            assert_eq!(bytes, expected);
        });
        let start = tokio::time::Instant::now();
        write_active(
            &mut write,
            &Frame::Heartbeat {
                queue_wait_ms: None,
                queue_status: None,
                setup: None,
            },
        )
        .await
        .unwrap();
        assert!(start.elapsed() > Duration::from_secs(300));
        receiver.await.unwrap();
    }
}
