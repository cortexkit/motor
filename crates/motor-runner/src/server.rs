#[path = "server_activity.rs"]
mod activity;
use crate::local_transport::Listener as UnixListener;
use crate::{
    engine::{
        transfer_refusal, transfer_refusal_detail, workspace_setup_detail, Admission, QueueProgress,
    },
    spool::Upload,
    Runner,
};
use activity::{Activity, ActivityRead};
use motor_protocol::*;
use std::{io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch, Notify},
};
use tracing::Instrument;

fn unix_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The runner's Hello, also recorded by image builders before publishing an
/// image. Keep capability negotiation here so manifests cannot drift from the
/// response the same runner sends after boot.
pub fn runner_hello(
    config: &crate::Config,
    started: bool,
    default_branch_tip: bool,
    gate_jobs: bool,
) -> Frame {
    Frame::Hello {
        job_vm_memory_mib: config
            .windows
            .as_ref()
            .filter(|_| config.windows_instance())
            .map(|vm| vm.memory_mib),
        return_paths: config.supports_returns(),
        return_chunked_max_bytes: config.return_chunked_max_bytes,
        return_chunked: config.supports_returns(),
        queue_move: config.supports_queue_move(),
        sibling_paths: config.sibling_snapshot_mode(),
        dependency_deltas: true,
        protocol_version: PROTOCOL_VERSION,
        started,
        default_branch_tip: default_branch_tip && !config.per_job,
        gate_jobs,
        platforms: match config.served_platform() {
            Platform::Windows => vec!["windows".into()],
            Platform::Macos => vec!["macos".into()],
            _ => Vec::new(),
        },
    }
}

#[cfg(test)]
mod hello_tests {
    use super::*;
    use crate::{BackendKind, Config};

    #[test]
    fn hello_reports_fixed_windows_job_vm_memory_only() {
        let mut config = Config::new("state", "hello-memory");
        config.backend = BackendKind::WindowsVm;
        // The Windows target uses Hyper-V; Unix uses QEMU. Neither needs a
        // running VM to advertise the memory from its parsed configuration.
        let native_fields = if cfg!(windows) {
            "parent_sha256 = 'parent'\nprep_cargo_sha256 = 'cargo'\n"
        } else {
            ""
        };
        for memory in [8192, 16384] {
            let vm = toml::from_str(&format!(
                "layout_root = 'vm'\nbaseline = 'base'\ncpu_set = [0, 1, 2, 3]\n\
                 toolchain_version = 'test'\nmemory_mib = {memory}\n{native_fields}"
            ))
            .unwrap();
            config.windows = Some(Arc::new(vm));
            let hello = serde_json::to_value(runner_hello(&config, true, false, false)).unwrap();
            assert_eq!(hello["job_vm_memory_mib"], memory);
        }
        for backend in [BackendKind::Host, BackendKind::Vm, BackendKind::MacosVm] {
            config.backend = backend;
            let hello = serde_json::to_value(runner_hello(&config, true, false, false)).unwrap();
            assert!(hello.get("job_vm_memory_mib").is_none(), "{hello}");
        }
    }
}

struct TenantState {
    admitted: bool,
    closed: bool,
    created_record: bool,
    cause: RefusedCause,
    refusal_detail: Option<&'static str>,
    terminal_written: bool,
    terminal_stored: bool,
}

struct TenantConnection {
    runner: Runner,
    lease: VerifiedLease,
    state: tokio::sync::Mutex<TenantState>,
    changed: tokio::sync::Notify,
    stop_write: tokio::sync::Notify,
}

/// The wire `type` tag of a frame, for logs. Only refused frames reach this,
/// and the connection closes right after, so serializing the frame is cheap
/// enough here.
fn frame_type(frame: &Frame) -> String {
    serde_json::to_value(frame)
        .ok()
        .and_then(|value| value["type"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

impl TenantConnection {
    fn checks_expiry(&self) -> bool {
        // Per-job mode comes from the helper's boot arguments, not the peer.
        // The host checked expiry at admission and allows disk/memory waits
        // past it, while bounding never-started work from VM boot. This guest
        // admits only one execution per boot; Run claims must still match the
        // host's VerifiedLease.
        !self.runner.config().per_job
    }
    async fn admitted(&self) -> bool {
        self.state.lock().await.admitted
    }
    fn deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_secs(self.lease.exp.saturating_sub(unix_s()))
    }
    async fn expire(&self) -> bool {
        let mut state = self.state.lock().await;
        if state.admitted {
            return false;
        }
        state.closed = true;
        state.cause = RefusedCause::Expired;
        state.refusal_detail = Some("lease expired before runner admission");
        self.changed.notify_one();
        true
    }
    /// Logs why this tenant connection is being closed. `frame` names the
    /// refused frame's type (or why no frame could be decoded), never its
    /// contents, so a refusal names itself without copying peer data.
    /// `reason` is a snake_case label, so the tenant diagnostics journal
    /// filter can pass it through.
    fn operation_refused(&self, frame: &str, reason: &'static str) {
        tracing::warn!(jti = %self.lease.jti, frame, reason, "operation_refused");
    }
    fn allowed(&self, frame: &Frame, hello: &mut bool, ran: &mut bool) -> bool {
        if !*hello {
            *hello = matches!(frame, Frame::Hello { .. });
            return *hello;
        }
        let run = self.lease.purpose == LeasePurpose::Run;
        match frame {
            // ck-motor's hosted channel writes a heartbeat every second after
            // hello on run and attach connections alike. It carries no
            // authority and the session skips it, so it must not close the
            // connection.
            Frame::Heartbeat { .. } => true,
            Frame::Have { .. } | Frame::BundleChunk { .. } => run,
            Frame::Run(request) if run && !*ran && request.job_id == self.lease.jti => {
                if self.runner.has_job_record(self.lease.jti) {
                    return false;
                }
                *ran = true;
                true
            }
            Frame::Attach(request) => request.job_id == self.lease.jti,
            Frame::TerminalStored { jti } => self.runner.config().per_job && *jti == self.lease.jti,
            Frame::Cancel(request) => request.job_id == self.lease.jti,
            Frame::Withdraw { job_id, .. } | Frame::JobStatus { job_id } => {
                *job_id == self.lease.jti
            }
            _ => false,
        }
    }
}

pub(crate) async fn tenant_channel<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    runner: Runner,
    mut socket: S,
) -> io::Result<()> {
    let accepted = std::time::Instant::now();
    // Do not use read_frame_async here: it skips unknown records for SSH's
    // additive compatibility, whereas this boundary must fail closed.
    let lease =
        match tokio::time::timeout(Duration::from_secs(60), read_record_async(&mut socket)).await {
            Ok(Ok(Some(DecodedFrame::Frame(Frame::VerifiedLease(lease))))) => lease,
            _ => return Ok(()),
        };
    if let Some(events) = runner.tenant_events() {
        events.enable_reports(runner.config().per_job, lease.mirror_reports)?;
    }
    let ctx = Arc::new(TenantConnection {
        runner: runner.clone(),
        lease,
        state: tokio::sync::Mutex::new(TenantState {
            admitted: false,
            closed: false,
            created_record: false,
            cause: RefusedCause::Disconnect,
            refusal_detail: None,
            terminal_written: false,
            terminal_stored: false,
        }),
        changed: tokio::sync::Notify::new(),
        stop_write: tokio::sync::Notify::new(),
    });
    channel_stream(runner, socket, accepted, Some(ctx), false).await
}

/// The daemon owns no TCP listener. Connections use the pinned framed protocol;
/// heartbeats are transport-only and never enter retained job history.
pub async fn serve(runner: Runner, listener: UnixListener) -> io::Result<()> {
    #[cfg(windows)]
    let qualification = listener.is_qualification();
    #[cfg(unix)]
    let qualification = false;
    let mut channels = tokio::task::JoinSet::new();
    let mut poll = tokio::time::interval(Duration::from_millis(25));
    let mut service_stop = runner.service_stop_signal();
    loop {
        if *service_stop.borrow() {
            break;
        }
        let (socket, _) = tokio::select! {
            biased;
            _ = service_stop.changed() => break,
            _ = poll.tick() => {
                if !runner.config().per_job && runner.is_draining() && runner.drain_should_exit() { break; }
                continue;
            },
            Some(_) = channels.join_next(), if !channels.is_empty() => continue,
            socket = listener.accept() => socket?,
        };
        if *service_stop.borrow() {
            break;
        }
        let accepted = std::time::Instant::now();
        let connection_id = Uuid::now_v7();
        let span = tracing::info_span!("runner connection", %connection_id);
        tracing::info!(%connection_id, "runner connection accepted");
        let runner = runner.clone();
        channels.spawn(
            async move {
                if let Err(error) = local_channel(runner, socket, accepted, qualification).await {
                    tracing::warn!(%error, "runner channel detached");
                }
            }
            .instrument(span),
        );
    }
    // Close both the owner and qualification listeners before waiting on jobs
    // or clients. Health probes must not prolong a service stop.
    drop(listener);
    // Let terminal and drain acknowledgements flush before closing connections.
    if tokio::time::timeout(Duration::from_secs(2), async {
        while channels.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tracing::warn!(
            wait = "connections",
            count = channels.len(),
            grace_ms = 2000,
            "runner stop closing connections after grace period"
        );
        channels.abort_all();
    }
    // A drain deadline (including a previously completed hold-only drain) is
    // not permission to abandon an unrecoverable Windows execution or an
    // in-flight record save. Only client connections have a fixed stop grace.
    let started = std::time::Instant::now();
    let mut next_log = started + Duration::from_secs(5);
    while *service_stop.borrow() {
        let waits = runner.service_stop_blockers();
        if waits.is_empty() {
            break;
        }
        if std::time::Instant::now() >= next_log {
            tracing::warn!(
                wait = "engine",
                ?waits,
                elapsed_ms = started.elapsed().as_millis(),
                "runner service stop waiting for accepted work"
            );
            next_log = std::time::Instant::now() + Duration::from_secs(5);
        }
        poll.tick().await;
    }
    Ok(())
}

async fn reader<R: AsyncRead + Unpin>(
    read: R,
    tx: mpsc::Sender<Frame>,
    activity: watch::Sender<Activity>,
    tenant: Option<Arc<TenantConnection>>,
    drain_waiting: Arc<Notify>,
) {
    let mut trace = ChannelTrace::new(tenant.as_deref(), "read");
    let mut read = ActivityRead {
        read,
        activity,
        idle: Box::pin(tokio::time::sleep(Duration::from_secs(60))),
    };
    let mut hello = false;
    let mut ran = false;
    loop {
        let result = if let Some(ctx) = &tenant {
            tokio::select! {
                result = read_record_async(&mut read) => match result {
                    Ok(Some(DecodedFrame::Frame(frame))) => Ok(Some(frame)),
                    Ok(None) => Ok(None),
                    Ok(Some(DecodedFrame::Unknown(_))) => { trace.reason = "unknown_frame"; ctx.operation_refused("unknown", "unknown_frame_type"); break; }
                    Err(error) => {
                        // The decode error text can quote peer bytes; log its kind only.
                        tracing::warn!(jti = %ctx.lease.jti, kind = ?error.kind(), "tenant frame read failed");
                        ctx.operation_refused("undecodable", "frame_read_failed");
                        trace.reason = "read_error";
                        trace.error_kind = Some(error.kind());
                        break;
                    }
                },
                _ = tokio::time::sleep_until(ctx.deadline()), if ctx.checks_expiry() && ctx.lease.purpose == LeasePurpose::Run && !ctx.admitted().await => {
                    if ctx.expire().await { trace.reason = "lease_expired"; break; }
                    continue;
                }
            }
        } else {
            tokio::select! {
                biased;
                () = drain_waiting.notified() => {
                    // Drain is the last request on this connection. Drop any partial
                    // frame and watch for EOF without requiring the client to send bytes.
                    tokio::io::copy(&mut read.read, &mut tokio::io::sink()).await.map(|_| None)
                }
                result = read_frame_async(&mut read) => result,
            }
        };
        let frame = match result {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                trace.reason = "eof";
                break;
            }
            Err(error) => {
                tracing::warn!(%error, "runner frame read/decode failed");
                trace.reason = "read_error";
                trace.error_kind = Some(error.kind());
                break;
            }
        };
        trace.frame(&frame);
        if let Some(ctx) = &tenant {
            if !ctx.allowed(&frame, &mut hello, &mut ran) {
                ctx.operation_refused(&frame_type(&frame), "not_allowed_on_tenant_connection");
                trace.reason = "operation_refused";
                break;
            }
            if let Frame::TerminalStored { jti } = &frame {
                let mut state = ctx.state.lock().await;
                if !state.terminal_written || !ctx.runner.terminal_stored(*jti) {
                    ctx.operation_refused("terminal_stored", "terminal_not_written");
                    break;
                }
                state.terminal_stored = true;
                ctx.changed.notify_one();
                continue;
            }
        }
        read.activity.send_modify(|p| {
            p.partial_at = None;
            if matches!(&frame, Frame::BundleChunk { data, .. } if !data.0.is_empty()) {
                p.chunk_at = Some(tokio::time::Instant::now());
            }
        });
        if tx.send(frame).await.is_err() {
            trace.reason = "session_input_closed";
            break;
        }
    }
    if let Some(ctx) = tenant {
        ctx.state.lock().await.closed = true;
        ctx.changed.notify_one();
        ctx.stop_write.notify_one();
    }
}

async fn writer<W: AsyncWrite + Unpin>(
    mut write: W,
    mut rx: mpsc::Receiver<Frame>,
    accepted: std::time::Instant,
    job: watch::Receiver<Option<QueueProgress>>,
    tenant: Option<Arc<TenantConnection>>,
) {
    let mut trace = ChannelTrace::new(tenant.as_deref(), "write");
    let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
    let mut queue_updates = motor_protocol::QueueStatusUpdates::default();
    let status_started = tokio::time::Instant::now();
    loop {
        let mut frame = tokio::select! {
            frame = rx.recv() => match frame { Some(f) => f, None => { trace.reason = "session_output_closed"; break; } },
            _ = heartbeat.tick() => {
                let (queue_status, setup) = job.borrow().as_ref().and_then(QueueProgress::status).unwrap_or_default();
                let queue_status = queue_updates.update(queue_status, u64::try_from(status_started.elapsed().as_millis()).unwrap_or(u64::MAX));
                Frame::Heartbeat {
                    queue_wait_ms: job.borrow().as_ref().and_then(QueueProgress::elapsed_ms),
                    queue_status,
                    setup,
                }
            },
        };
        trace.frame(&frame);
        if let Some(ctx) = &tenant {
            if ctx.state.lock().await.closed {
                trace.reason = "reader_closed";
                break;
            }
        }
        let bounded = if let Frame::Terminal(terminal) = &mut frame {
            crate::terminal_record::bound(terminal)
        } else {
            Ok(())
        };
        let result =
            if let Err(error) = bounded {
                Err(error)
            } else if let (Some(ctx), Frame::Accepted(_)) = (&tenant, &frame) {
                let mut state = ctx.state.lock().await;
                if state.closed || (ctx.checks_expiry() && unix_s() >= ctx.lease.exp) {
                    state.cause = RefusedCause::Expired;
                    state.refusal_detail = Some("lease expired before runner admission");
                    state.closed = true;
                    ctx.changed.notify_one();
                    trace.reason = "lease_expired";
                    break;
                }
                let deadline = if ctx.checks_expiry() {
                    ctx.deadline()
                } else {
                    // Transport backpressure is still bounded independently of
                    // the host's already-checked token expiry.
                    tokio::time::Instant::now() + Duration::from_secs(60)
                };
                let result =
                    match tokio::time::timeout_at(deadline, write_frame_async(&mut write, &frame))
                        .await
                    {
                        Ok(result) => result,
                        Err(_) => {
                            if ctx.checks_expiry() {
                                state.cause = RefusedCause::Expired;
                            }
                            Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "tenant admission timed out during accepted write",
                            ))
                        }
                    };
                if result.is_ok() {
                    // Upload and execution wait for this write and the durable event,
                    // so detached work cannot outrun its admission record.
                    state.admitted = true;
                    if let Err(error) = ctx.runner.tenant_admitted(ctx.lease.jti) {
                        tracing::error!(%error, "cannot persist tenant admission");
                        state.closed = true;
                        ctx.changed.notify_one();
                        break;
                    }
                } else {
                    state.closed = true;
                }
                ctx.changed.notify_one();
                result
            } else if let (Some(ctx), Frame::Terminal(terminal)) = (&tenant, &frame) {
                // Hold the same lock as the reader through the flush so an ack
                // arriving immediately cannot race terminal_written publication.
                let mut state = ctx.state.lock().await;
                let result = if ctx.runner.config().per_job {
                    write_terminal_with_memory_async(
                        &mut write,
                        terminal,
                        &ctx.runner.terminal_memory(ctx.lease.jti),
                    )
                    .await
                } else {
                    write_frame_async(&mut write, &frame).await
                };
                if result.is_ok() {
                    state.terminal_written = true;
                }
                ctx.changed.notify_one();
                result
            } else if let Some(ctx) = &tenant {
                tokio::select! {
                    result = write_frame_async(&mut write, &frame) => result,
                    _ = ctx.stop_write.notified() => { trace.reason = "reader_closed"; break; },
                }
            } else {
                write_frame_async(&mut write, &frame).await
            };
        if let Err(error) = result {
            let frame_type = match &frame {
                Frame::Hello { .. } => "hello",
                Frame::Started { .. } => "started",
                Frame::Output(_) => "output",
                Frame::Terminal(_) => "terminal",
                _ => "control",
            };
            tracing::warn!(%error, frame_type, "runner frame write failed");
            trace.reason = "write_error";
            trace.error_kind = Some(error.kind());
            break;
        }
        if matches!(frame, Frame::Hello { .. }) {
            tracing::info!(
                elapsed_ms = accepted.elapsed().as_millis() as u64,
                "runner hello written"
            );
        }
        // Record when these frames are written to the connection, to help
        // diagnose slow cancels.
        match &frame {
            Frame::Terminal(terminal) => {
                tracing::info!(job_id = %terminal.job_id, outcome = ?terminal.outcome, "runner terminal written to client")
            }
            Frame::CancelReply(reply) => {
                tracing::info!(job_id = %reply.job_id, "runner cancel reply written to client")
            }
            _ => {}
        }
    }
    if let Some(ctx) = &tenant {
        let state = ctx.state.lock().await;
        if let Some(detail) = state.refusal_detail.filter(|_| !state.admitted) {
            let refusal = Frame::Refusal(Refusal {
                job_id: Some(ctx.lease.jti),
                transfer_id: None,
                reason: RefusalReason::RequestRejected,
                disk_full: None,
                retry_after_ms: None,
                detail: Some(detail.into()),
            });
            drop(state);
            // A peer that stopped reading must not hold channel cleanup open.
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                write_frame_async(&mut write, &refusal),
            )
            .await;
        }
    }
}

struct ChannelTrace {
    jti: Option<Uuid>,
    direction: &'static str,
    reason: &'static str,
    error_kind: Option<io::ErrorKind>,
    frames: u64,
    frame_type: &'static str,
    seq: Option<u64>,
    started: std::time::Instant,
}
impl ChannelTrace {
    fn new(tenant: Option<&TenantConnection>, direction: &'static str) -> Self {
        Self {
            jti: tenant.map(|ctx| ctx.lease.jti),
            direction,
            reason: "cancelled",
            error_kind: None,
            frames: 0,
            frame_type: "none",
            seq: None,
            started: std::time::Instant::now(),
        }
    }
    fn frame(&mut self, frame: &Frame) {
        self.frames += 1;
        self.seq = match frame {
            Frame::Output(output) => Some(output.seq),
            Frame::Started { seq, .. } => Some(*seq),
            _ => None,
        };
        self.frame_type = frame_kind(frame);
    }
}

/// A frame's type for logs and diagnostics, without its contents.
fn frame_kind(frame: &Frame) -> &'static str {
    match frame {
        Frame::Hello { .. } => "hello",
        Frame::Run(_) => "run",
        Frame::Attach(_) => "attach",
        Frame::Heartbeat { .. } => "heartbeat",
        Frame::BundleChunk { .. } => "bundle_chunk",
        Frame::Accepted(_) => "accepted",
        Frame::Started { .. } => "started",
        Frame::Output(_) => "output",
        Frame::Terminal(_) => "terminal",
        _ => "control",
    }
}
impl Drop for ChannelTrace {
    fn drop(&mut self) {
        tracing::info!(jti = ?self.jti, direction = self.direction, reason = self.reason,
            error_kind = ?self.error_kind, frames = self.frames, frame_type = self.frame_type,
            seq = self.seq, elapsed_ms = self.started.elapsed().as_millis() as u64, "runner_channel_closed");
    }
}

async fn send(tx: &mpsc::Sender<Frame>, frame: Frame) -> io::Result<()> {
    tx.send(frame)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "channel closed"))
}

/// Run a `Runner` call that takes the runner's state lock on the blocking pool.
/// Long filesystem and git work (materializing or deleting a workspace,
/// reflinking a warm target, fetching a bundle) runs outside that lock, but it
/// is still a blocking mutex that persists state with fsync. Waiting for it on
/// an async worker parks the worker; with every worker parked the runtime
/// stops serving other connections, and a new channel's Hello then goes
/// unanswered until ck-motor gives up after its 15-second handshake bound.
async fn locked<T: Send + 'static>(
    runner: &Runner,
    call: impl FnOnce(Runner) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let runner = runner.clone();
    tokio::task::spawn_blocking(move || call(runner))
        .await
        .map_err(io::Error::other)?
}

async fn next(rx: &mut mpsc::Receiver<Frame>) -> Option<Frame> {
    while let Some(frame) = rx.recv().await {
        if !matches!(frame, Frame::Heartbeat { .. }) {
            return Some(frame);
        }
    }
    None
}

pub(crate) async fn local_channel<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    runner: Runner,
    socket: S,
    accepted: std::time::Instant,
    qualification: bool,
) -> io::Result<()> {
    channel_stream(runner, socket, accepted, None, qualification).await
}

async fn channel_stream<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    runner: Runner,
    socket: S,
    accepted: std::time::Instant,
    tenant: Option<Arc<TenantConnection>>,
    qualification: bool,
) -> io::Result<()> {
    let (read, write) = tokio::io::split(socket);
    let (in_tx, mut rx) = mpsc::channel(8);
    let (tx, out_rx) = mpsc::channel(16);
    let mut tasks = tokio::task::JoinSet::new();
    let (activity, mut progress) = watch::channel(Activity::default());
    let drain_waiting = Arc::new(Notify::new());
    let reading = tasks.spawn(reader(
        read,
        in_tx,
        activity,
        tenant.clone(),
        drain_waiting.clone(),
    ));
    let (live_job, job) = watch::channel(None);
    tasks.spawn(writer(write, out_rx, accepted, job, tenant.clone()).in_current_span());
    let result = session(
        runner,
        &mut rx,
        &tx,
        accepted,
        &mut progress,
        &live_job,
        Peer {
            tenant: tenant.as_ref(),
            qualification,
            drain_waiting: &drain_waiting,
        },
    )
    .await;
    if let Some(ctx) = &tenant {
        if ctx.runner.config().per_job && result.is_ok() {
            loop {
                let changed = ctx.changed.notified();
                let state = ctx.state.lock().await;
                if state.closed || state.terminal_stored {
                    break;
                }
                // Only a completed job stream drains for durable replay. A
                // pre-admission refusal must still close promptly.
                if !ctx.runner.terminal_ready(ctx.lease.jti) {
                    break;
                }
                drop(state);
                changed.await;
            }
        }
    }
    if let Some(ctx) = &tenant {
        // The session's own end, beside the reader's and writer's
        // runner_channel_closed: "returned" covers a delivered terminal, a
        // refusal and the reader closing first. The error text can quote peer
        // data, so only its kind is logged.
        let (reason, error_kind) = match &result {
            Ok(()) => ("returned", None),
            Err(error) => ("error", Some(error.kind())),
        };
        tracing::info!(jti = %ctx.lease.jti, reason, error_kind = ?error_kind, "tenant_job_stream_ended");
    }
    reading.abort();
    drop(tx);
    while tasks.join_next().await.is_some() {}
    if let Some(ctx) = tenant {
        let state = ctx.state.lock().await;
        if !state.admitted && ctx.lease.purpose == LeasePurpose::Run {
            if state.created_record {
                ctx.runner.forget_unadmitted(ctx.lease.jti)?;
            }
            ctx.runner
                .tenant_events()
                .ok_or_else(|| io::Error::other("tenant event log is not configured"))?
                .refused(ctx.lease.jti, state.cause)?;
        }
    }
    result
}

struct Peer<'a> {
    tenant: Option<&'a Arc<TenantConnection>>,
    qualification: bool,
    drain_waiting: &'a Notify,
}

async fn session(
    runner: Runner,
    rx: &mut mpsc::Receiver<Frame>,
    tx: &mpsc::Sender<Frame>,
    accepted: std::time::Instant,
    progress: &mut watch::Receiver<Activity>,
    live_job: &watch::Sender<Option<QueueProgress>>,
    Peer {
        tenant,
        qualification,
        drain_waiting,
    }: Peer<'_>,
) -> io::Result<()> {
    let Some(Frame::Hello {
        protocol_version,
        started: supports_started,
        default_branch_tip: supports_default_branch_tip,
        gate_jobs: supports_gate_jobs,
        ..
    }) = next(rx).await
    else {
        return Ok(());
    };
    tracing::info!(
        elapsed_ms = accepted.elapsed().as_millis() as u64,
        protocol_version,
        supports_started,
        supports_default_branch_tip,
        "runner hello received"
    );
    send(
        tx,
        runner_hello(
            runner.config(),
            supports_started,
            supports_default_branch_tip,
            supports_gate_jobs,
        ),
    )
    .await?;
    if protocol_version != PROTOCOL_VERSION {
        return Ok(());
    }
    while let Some(frame) = next(rx).await {
        if let Some(ctx) = tenant {
            if ctx.state.lock().await.closed {
                return Ok(());
            }
        }
        match frame {
            Frame::Have {
                repositories,
                git_dependencies,
            } => {
                let r = runner.clone();
                let (held, dependencies) = tokio::task::spawn_blocking(move || {
                    Ok::<_, io::Error>((
                        r.have(repositories),
                        r.have_dependencies(git_dependencies)?,
                    ))
                })
                .await
                .map_err(io::Error::other)??;
                send(
                    tx,
                    Frame::HaveReply {
                        repositories: held,
                        git_dependencies: Some(dependencies),
                    },
                )
                .await?;
            }
            Frame::Run(mut request) => {
                if let Some(ctx) = tenant {
                    if !crate::tenant::matches(
                        runner.config().tenant_platform(),
                        &ctx.lease,
                        &request,
                    ) {
                        ctx.state.lock().await.cause = RefusedCause::Mismatch;
                        send(
                            tx,
                            Frame::Refusal(Refusal {
                                job_id: Some(request.job_id),
                                transfer_id: None,
                                reason: RefusalReason::RequestRejected,
                                disk_full: None,
                                retry_after_ms: None,
                                detail: None,
                            }),
                        )
                        .await?;
                        return Ok(());
                    }
                }
                request.gate_job &= supports_gate_jobs;
                let admitted = request.clone();
                let lease = tenant.map(|ctx| ctx.lease.clone());
                match locked(&runner, move |r| {
                    if qualification {
                        r.accept_for_qualification(admitted)
                    } else if let Some(lease) = lease {
                        r.accept_tenant(admitted, &lease)
                    } else {
                        r.accept(admitted)
                    }
                })
                .await?
                {
                    Admission::Duplicate => {
                        if let Some(ctx) = tenant {
                            ctx.operation_refused("run", "job_already_has_record");
                        }
                        return Ok(());
                    }
                    Admission::Refused(reason) => {
                        if let Some(ctx) = tenant {
                            ctx.state.lock().await.cause = RefusedCause::Rejected;
                        }
                        let id = request.job_id;
                        // The detail only helps the caller: if the record can't
                        // be read, the refusal still goes out without it.
                        let detail = locked(&runner, move |r| {
                            Ok(r.job_status(id).ok().and_then(|status| {
                                status.terminal.and_then(|terminal| {
                                    terminal.refusal_detail().map(str::to_owned)
                                })
                            }))
                        })
                        .await?;
                        send(
                            tx,
                            Frame::Refusal(Refusal {
                                job_id: Some(request.job_id),
                                transfer_id: None,
                                retry_after_ms: (reason == RefusalReason::RunnerDraining)
                                    .then(|| runner.drain_retry_after_ms()),
                                reason,
                                disk_full: None,
                                detail,
                            }),
                        )
                        .await?;
                        return Ok(());
                    }
                    Admission::Accepted(queue_position) => {
                        if let Some(ctx) = tenant {
                            ctx.state.lock().await.created_record = true;
                        }
                        let id = request.job_id;
                        let progress = locked(&runner, move |r| Ok(r.queue_progress(id))).await?;
                        live_job.send_replace(Some(progress));
                        // A lost acknowledgement is still an interrupted upload,
                        // not an unrecorded run which could later be replayed.
                        let mut accepted = Accepted::new(request.job_id, queue_position)
                            .with_platform(runner.config().served_platform());
                        if let Some(network) = &request.network {
                            accepted = accepted.with_network(network.clone());
                        }
                        if let Err(e) = send(tx, Frame::Accepted(accepted)).await {
                            let id = request.job_id;
                            let error = e.to_string();
                            locked(&runner, move |r| {
                                r.refuse(id, RefusalReason::TransferInterrupted, error)
                            })
                            .await?;
                            return Err(e);
                        }
                        if let Some(ctx) = tenant {
                            loop {
                                let notified = ctx.changed.notified();
                                let state = ctx.state.lock().await;
                                if state.closed {
                                    return Ok(());
                                }
                                if state.admitted {
                                    break;
                                }
                                drop(state);
                                notified.await;
                            }
                        }
                    }
                    Admission::DiskFull(full) => {
                        if let Some(ctx) = tenant {
                            ctx.state.lock().await.cause = RefusedCause::Rejected;
                        }
                        send(
                            tx,
                            Frame::Refusal(Refusal {
                                job_id: Some(request.job_id),
                                transfer_id: None,
                                reason: RefusalReason::RunnerDiskFull,
                                disk_full: Some(full.clone()),
                                retry_after_ms: None,
                                detail: Some(full.diagnostic()),
                            }),
                        )
                        .await?;
                        return Ok(());
                    }
                }
                let _transfer = runner.transfer(request.job_id);
                let started = std::time::Instant::now();
                let manifests = all_bundles(&request.bundles, &request.git_dependencies);
                match upload(&runner, request.job_id, &manifests, rx, Some(progress)).await {
                    Ok(upload) => {
                        tracing::info!(
                            job_id = %request.job_id,
                            bytes = manifests.iter().map(|b| b.length).sum::<u64>(),
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "bundle upload complete"
                        );
                        let r = runner.clone();
                        let req = request.clone();
                        // The task is not tied to the socket writer. Once all
                        // digests pass, EOF cannot invalidate this job's proof.
                        tokio::task::spawn_blocking(move || {
                            let result =
                                r.fetch_run(&req, &upload.directory, supports_default_branch_tip);
                            drop(upload);
                            result
                        })
                        .await
                        .map_err(io::Error::other)??;
                    }
                    Err((reason, error)) => {
                        let id = request.job_id;
                        locked(&runner, move |r| r.refuse(id, reason, error)).await?;
                    }
                }
                return attach(
                    &runner,
                    request.job_id,
                    0,
                    supports_started,
                    rx,
                    tx,
                    tenant.is_some(),
                )
                .await;
            }
            Frame::Prepare(request) => {
                let req = request.clone();
                let _transfer = match locked(&runner, move |r| {
                    if !qualification {
                        if let Some(detail) = r.admission_blocked() {
                            return Ok(Err(Refusal {
                                job_id: None,
                                transfer_id: Some(req.transfer_id),
                                reason: RefusalReason::RunnerFull,
                                disk_full: None,
                                retry_after_ms: None,
                                detail: Some(detail),
                            }));
                        }
                    }
                    r.admit_prepare(&req)
                })
                .await?
                {
                    Ok(guard) => guard,
                    Err(refusal) => {
                        tracing::warn!(
                            transfer_id = %request.transfer_id,
                            reason = ?refusal.reason,
                            detail = ?refusal.detail,
                            "prepare refused"
                        );
                        send(tx, Frame::Refusal(refusal)).await?;
                        return Ok(());
                    }
                };
                send(
                    tx,
                    Frame::PrepareAccepted {
                        transfer_id: request.transfer_id,
                    },
                )
                .await?;
                let started = std::time::Instant::now();
                let manifests = all_bundles(&request.bundles, &request.git_dependencies);
                let result = match upload(
                    &runner,
                    request.transfer_id,
                    &manifests,
                    rx,
                    Some(progress),
                )
                .await
                {
                    Ok(upload) => {
                        tracing::info!(
                            transfer_id = %request.transfer_id,
                            workspace = %crate::caller_path::request(&request).caller_workspace_key.text(),
                            bytes = manifests.iter().map(|b| b.length).sum::<u64>(),
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "prepare upload complete"
                        );
                        let r = runner.clone();
                        let req = request.clone();
                        tokio::task::spawn_blocking(move || {
                            let result = r.fetch_prepare(&req, &upload.directory);
                            drop(upload);
                            result
                        })
                        .await
                        .map_err(io::Error::other)?
                        .map_err(|error| {
                            let detail = runner.safe_refusal_detail(
                                transfer_refusal_detail(&error),
                                std::iter::empty(),
                            );
                            (transfer_refusal(&error), detail)
                        })
                    }
                    Err((reason, error)) => {
                        let detail = runner.safe_refusal_detail(&error, std::iter::empty());
                        tracing::warn!(transfer_id = %request.transfer_id, ?reason, %error, detail, "prepare upload failed");
                        Err((reason, detail))
                    }
                };
                let result = if result.is_ok() {
                    loop {
                        let r = runner.clone();
                        let req = request.clone();
                        match tokio::task::spawn_blocking(move || {
                            r.prepare(&req, supports_default_branch_tip)
                        })
                        .await
                        .map_err(io::Error::other)?
                        {
                            Ok(()) => break Ok(()),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                tokio::time::sleep(Duration::from_millis(25)).await
                            }
                            Err(error) => {
                                let detail = runner.safe_refusal_detail(
                                    workspace_setup_detail("prepare workspace", &error),
                                    std::iter::empty(),
                                );
                                break Err((RefusalReason::WorkspaceSetupFailed, detail));
                            }
                        }
                    }
                } else {
                    result
                };
                let frame = match result {
                    Ok(()) => Frame::Prepared {
                        transfer_id: request.transfer_id,
                    },
                    Err((reason, detail)) => {
                        tracing::warn!(transfer_id = %request.transfer_id, ?reason, detail, "prepare refused");
                        Frame::Refusal(Refusal {
                            job_id: None,
                            transfer_id: Some(request.transfer_id),
                            reason,
                            disk_full: None,
                            retry_after_ms: None,
                            detail: Some(detail),
                        })
                    }
                };
                send(tx, frame).await?;
                return Ok(());
            }
            Frame::Attach(request) => {
                let id = request.job_id;
                let progress = locked(&runner, move |r| Ok(r.queue_progress(id))).await?;
                live_job.send_replace(Some(progress));
                return attach(
                    &runner,
                    request.job_id,
                    request.from_seq,
                    supports_started,
                    rx,
                    tx,
                    tenant.is_some(),
                )
                .await;
            }
            Frame::Cancel(request) => {
                cancel_job(&runner, request.job_id, tx, true).await?;
                if tenant.is_some() {
                    continue;
                }
                return Ok(());
            }
            Frame::Withdraw {
                job_id,
                reason,
                spill,
            } => {
                let outcome =
                    locked(&runner, move |r| r.withdraw_for(job_id, reason, spill)).await?;
                send(tx, Frame::WithdrawReply { outcome }).await?;
                if tenant.is_some() {
                    continue;
                }
                return Ok(());
            }
            Frame::Status => {
                let status = locked(&runner, |r| Ok(r.runner_status())).await?;
                send(tx, Frame::StatusReply(status)).await?;
                return Ok(());
            }
            Frame::JobStatus { job_id } => {
                let status = locked(&runner, move |r| r.job_status(job_id)).await?;
                send(tx, Frame::JobStatusReply(status)).await?;
                if tenant.is_some() {
                    continue;
                }
                return Ok(());
            }
            Frame::Resume => {
                let resumed = locked(&runner, move |r| {
                    if qualification {
                        r.resume_qualification()?;
                    }
                    r.try_resume()?;
                    Ok(!r.qualification_required())
                })
                .await?;
                send(tx, Frame::ResumeReply { resumed }).await?;
                return Ok(());
            }
            Frame::RemoteCacheCreateOnlyProbe { account } if tenant.is_none() => {
                let report = runner.remote_cache_create_only_probe(&account).await;
                send(tx, Frame::RemoteCacheCreateOnlyProbeReply(report)).await?;
                return Ok(());
            }
            Frame::SetRemoteCacheWriteBlock { blocked } if tenant.is_none() => {
                runner.set_remote_cache_write_block(blocked).await;
                send(tx, Frame::SetRemoteCacheWriteBlockReply { blocked }).await?;
                return Ok(());
            }
            Frame::DrainForActivation => {
                let caller_work =
                    locked(&runner, |runner| Ok(runner.drain_for_activation())).await?;
                send(
                    tx,
                    Frame::DrainReply {
                        timed_out: caller_work != 0,
                        restart_recoverable_jobs: Some(0),
                    },
                )
                .await?;
                return Ok(());
            }
            Frame::DrainIfIdle => {
                let (blocked_by, count) =
                    locked(&runner, |runner| Ok(runner.drain_if_idle())).await?;
                send(tx, Frame::DrainIfIdleReply { blocked_by, count }).await?;
                return Ok(());
            }
            Frame::Drain {
                deadline_s,
                exit_after,
            } => {
                drain_waiting.notify_one();
                let waiter = locked(&runner, move |r| {
                    r.try_begin_drain_request(
                        Duration::from_secs(deadline_s.min(86400)),
                        exit_after,
                    )
                })
                .await?;
                return tokio::select! {
                    result = async {
                        loop {
                            let waiter = waiter.clone();
                            if let Some((timed_out, jobs)) =
                                locked(&runner, move |r| Ok(r.drain_reply_for(&waiter))).await?
                            {
                                break send(tx, Frame::DrainReply {
                                    timed_out,
                                    restart_recoverable_jobs: Some(jobs),
                                }).await;
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    } => result,
                    // Detach the waiter, not the drain episode. A reconnect may
                    // still wait for the same deadline, and admission stays closed.
                    () = async { while rx.recv().await.is_some() {} } => Ok(()),
                    () = tx.closed() => Ok(()),
                };
            }
            Frame::Drop(request) => {
                send(
                    tx,
                    Frame::DropReply(
                        runner
                            .drop_workspace(
                                crate::caller_path::drop_request(&request).caller.text(),
                            )
                            .await?,
                    ),
                )
                .await?;
                return Ok(());
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected frame",
                ))
            }
        }
    }
    Ok(())
}

async fn upload(
    runner: &Runner,
    id: Uuid,
    manifest: &[BundleManifest],
    rx: &mut mpsc::Receiver<Frame>,
    mut wire_progress: Option<&mut watch::Receiver<Activity>>,
) -> Result<Upload, (RefusalReason, io::Error)> {
    let mut upload = Upload::new(runner.spool_dir(id), manifest)
        .map_err(|error| (RefusalReason::BundleRejected, error))?;
    let mut progress_at = tokio::time::Instant::now();
    // What this loop has seen, named in a stall refusal: a job VM's logs stay
    // inside the VM, so the caller's terminal is where a stall gets explained.
    let expected: u64 = manifest.iter().map(|bundle| bundle.length).sum();
    let mut received = 0u64;
    let mut last_frame = None;
    while !upload.complete() {
        let active_at = wire_progress
            .as_ref()
            .map(|rx| *rx.borrow())
            .map(|p| {
                p.chunk_at
                    .into_iter()
                    .chain(p.partial_at)
                    .fold(progress_at, std::cmp::max)
            })
            .unwrap_or(progress_at);
        let frame = tokio::select! {
            frame = tokio::time::timeout_at(active_at + Duration::from_secs(60), next_seen(rx, &mut last_frame)) => frame,
            _ = async { if let Some(rx) = wire_progress.as_mut() { let _ = rx.changed().await; } else { std::future::pending::<()>().await; } } => continue,
        };
        let frame = frame.map_err(|_| {
            (
                RefusalReason::TransferInterrupted,
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    stall_detail(received, expected, last_frame),
                ),
            )
        })?;
        let Some(frame) = frame else {
            return Err((
                RefusalReason::TransferInterrupted,
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    if tokio::time::Instant::now().duration_since(active_at)
                        >= Duration::from_secs(60)
                    {
                        "transfer_stalled: bundle upload stream ended before completion"
                    } else {
                        "bundle upload stream ended before completion"
                    },
                ),
            ));
        };
        let size = match &frame {
            Frame::BundleChunk { data, .. } => data.0.len() as u64,
            _ => 0,
        };
        upload
            .chunk(frame)
            .map_err(|error| (RefusalReason::BundleRejected, error))?;
        if size > 0 {
            received += size;
            progress_at = tokio::time::Instant::now();
        }
    }
    Ok(upload)
}

/// Like `next`, but records the type and arrival of every frame, heartbeats
/// included, for the stall refusal.
async fn next_seen(
    rx: &mut mpsc::Receiver<Frame>,
    last: &mut Option<(&'static str, tokio::time::Instant)>,
) -> Option<Frame> {
    while let Some(frame) = rx.recv().await {
        *last = Some((frame_kind(&frame), tokio::time::Instant::now()));
        if !matches!(frame, Frame::Heartbeat { .. }) {
            return Some(frame);
        }
    }
    None
}

/// The refusal detail for an upload that made no progress for 60 seconds. It
/// says how much arrived and what the runner last read, which tells a sender
/// that went quiet (only heartbeats) apart from input that stopped altogether.
fn stall_detail(
    received: u64,
    expected: u64,
    last_frame: Option<(&'static str, tokio::time::Instant)>,
) -> String {
    let last = match last_frame {
        Some((kind, at)) => format!(
            "last frame {kind} {}s ago",
            tokio::time::Instant::now().duration_since(at).as_secs()
        ),
        None => "no frame since the upload began".into(),
    };
    format!(
        "transfer_stalled: no bundle data for 60s; received {received} of {expected} bytes; {last}"
    )
}

async fn cancel_job(
    runner: &Runner,
    id: Uuid,
    tx: &mpsc::Sender<Frame>,
    reply: bool,
) -> io::Result<()> {
    let received = std::time::Instant::now();
    tracing::info!(job_id = %id, "runner cancel frame received");
    match locked(runner, move |r| r.cancel(id)).await {
        Ok(()) => {
            tracing::info!(job_id = %id, elapsed_ms = received.elapsed().as_millis() as u64, "runner cancel handled");
            if reply {
                send(tx, Frame::CancelReply(CancelReply::new(id))).await?;
            }
        }
        Err(error) => {
            tracing::warn!(job_id = %id, %error, "runner cancel failed");
            // Refusing the operation is not a job terminal. In particular a
            // failed unit stop must leave an attached stream able to deliver
            // the eventual terminal after the scheduler retries the stop.
            let detail =
                runner.safe_refusal_detail(format!("cancel failed: {error}"), std::iter::empty());
            send(
                tx,
                Frame::Refusal(Refusal {
                    job_id: Some(id),
                    transfer_id: None,
                    reason: RefusalReason::RequestRejected,
                    disk_full: None,
                    retry_after_ms: None,
                    detail: Some(detail),
                }),
            )
            .await?;
        }
    }
    Ok(())
}

pub(crate) async fn attach(
    runner: &Runner,
    id: Uuid,
    mut from: u64,
    started: bool,
    rx: &mut mpsc::Receiver<Frame>,
    tx: &mpsc::Sender<Frame>,
    tenant: bool,
) -> io::Result<()> {
    tracing::info!(job_id = %id, from_seq = from, supports_started = started, "runner job stream attached");
    let mut memory_deadline = None;
    let mut caller_sends = true;
    'pages: loop {
        let r = runner.clone();
        let (frames, more) = tokio::task::spawn_blocking(move || r.replay_page(id, from, started))
            .await
            .map_err(io::Error::other)??;
        for frame in frames {
            let terminal = matches!(frame, Frame::Terminal(_));
            if terminal && tenant && runner.config().per_job {
                // Accounting normally arrives with the launcher exit. A stuck
                // launcher must not hold the caller's result for its longer
                // lifecycle-accounting grace period.
                let (first_seen, deadline) = *memory_deadline.get_or_insert_with(|| {
                    let now = tokio::time::Instant::now();
                    (now, now + Duration::from_secs(2))
                });
                let timed_out = tokio::time::Instant::now() >= deadline;
                if !runner.terminal_memory_ready(id, timed_out) {
                    break;
                }
                // How long the caller's result waited for memory accounting.
                // The host log keeps this, so the wait on ordinary exits can be
                // measured live rather than assumed.
                tracing::info!(
                    job_id = %id,
                    wait_ms = first_seen.elapsed().as_millis() as u64,
                    timed_out,
                    "runner terminal memory wait"
                );
            }
            // A page can take long to send to a slow caller. A cancel must not
            // wait for that, so control frames go before each frame sent.
            let room = loop {
                tokio::select! {
                    biased;
                    control = next(rx), if caller_sends => match control {
                        // The rest of this page still belongs to the caller.
                        None => caller_sends = false,
                        Some(control) => {
                            if let Some(cursor) = stream_control(runner, id, control, tx, tenant).await? {
                                from = cursor;
                                continue 'pages;
                            }
                        }
                    },
                    room = tx.reserve() => break room.map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "channel closed")
                    })?,
                }
            };
            match &frame {
                Frame::Output(output) => from = output.seq + 1,
                Frame::Started { seq, .. } => from = seq + 1,
                Frame::ReturnResult(result) => from = result.seq + 1,
                Frame::ReturnChunk(chunk) => from = chunk.seq + 1,
                Frame::ReturnManifest(manifest) => from = manifest.seq + 1,
                _ => {}
            }
            room.send(frame);
            if terminal {
                return Ok(());
            }
        }
        tokio::select! {
            biased;
            control = next(rx) => match control {
                None => return Ok(()),
                Some(control) => {
                    if let Some(cursor) = stream_control(runner, id, control, tx, tenant).await? {
                        from = cursor;
                    }
                }
            },
            // Records left over from a full page are ready now; new ones are
            // looked for after a pause.
            _ = async {
                if !more {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            } => {},
        }
    }
}

/// Handle a frame the caller sent while its job's records are streamed.
/// Returns the position to go on from when the caller asked for another one.
async fn stream_control(
    runner: &Runner,
    id: Uuid,
    frame: Frame,
    tx: &mpsc::Sender<Frame>,
    tenant: bool,
) -> io::Result<Option<u64>> {
    match frame {
        Frame::Cancel(_) => {
            cancel_job(runner, id, tx, tenant).await?;
        }
        Frame::Attach(request) if tenant => return Ok(Some(request.from_seq)),
        Frame::JobStatus { .. } if tenant => {
            let status = locked(runner, move |r| r.job_status(id)).await?;
            send(tx, Frame::JobStatusReply(status)).await?;
        }
        Frame::Withdraw { reason, spill, .. } => {
            let outcome = locked(runner, move |r| r.withdraw_for(id, reason, spill)).await?;
            send(tx, Frame::WithdrawReply { outcome }).await?;
        }
        other => {
            // Name the frame's type, never its contents, so the
            // tenant's journal says which frame ended the stream.
            tracing::warn!(job_id = %id, frame = %frame_type(&other), "runner job stream refused frame");
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected attach frame",
            ));
        }
    }
    Ok(None)
}

fn all_bundles(
    workspace: &[BundleManifest],
    dependencies: &[GitDependency],
) -> Vec<BundleManifest> {
    workspace
        .iter()
        .chain(dependencies.iter().filter_map(|d| d.bundle.as_ref()))
        .cloned()
        .collect()
}

#[cfg(test)]
#[path = "server_transfer_tests.rs"]
mod transfer_tests;

#[cfg(test)]
mod terminal_tests {
    use super::*;

    #[tokio::test]
    async fn writer_drops_oversized_diagnostics_but_preserves_exit_and_accounting() {
        let terminal = TerminalRecord::new(Uuid::now_v7(), Outcome::Exit { code: 23 }, 7, 8, 9)
            .with_ran(Ran::Remote)
            .with_execution_ended()
            .with_pipestatus(vec![0, 23])
            .with_last_seq(12)
            .with_memory_stated_mib(4096)
            .with_memory_peak_working_mib(123)
            .with_hosted(HostedUsage::new("test").with_billed_vcpu_ms(456))
            .with_workspace_changes(vec!["changed.rs".into()])
            .with_untracked_files(UntrackedFiles::new(vec!["u".repeat(MAX_FRAME_BYTES)]))
            .with_ignored_writes(
                IgnoredWrites::new(99).with_sample_paths(vec!["i".repeat(MAX_FRAME_BYTES)]),
            )
            .with_git_state_changed(
                GitStateChange::new(0, 1).with_ref_after("r".repeat(MAX_FRAME_BYTES)),
            )
            .with_tree_hash("t".repeat(MAX_FRAME_BYTES))
            .with_oom_kill(OomKill::new("o".repeat(MAX_FRAME_BYTES)))
            .with_refusal_detail("d".repeat(MAX_FRAME_BYTES));
        let mut expected = terminal.clone();
        expected.workspace_changes = None;
        expected.untracked_files = None;
        expected.ignored_writes = None;
        expected.git_state_changed = None;
        expected.tree_hash = None;
        expected.oom_kill = None;
        expected.refusal_detail = None;
        let (tx, rx) = mpsc::channel(1);
        let (_job_tx, job_rx) = watch::channel(None);
        let (write, mut read) = tokio::io::duplex(MAX_FRAME_BYTES * 2);
        tx.send(Frame::Terminal(terminal)).await.unwrap();
        drop(tx);
        writer(write, rx, std::time::Instant::now(), job_rx, None).await;
        loop {
            match read_frame_async(&mut read).await.unwrap().unwrap() {
                Frame::Terminal(actual) => {
                    assert_eq!(actual, expected);
                    assert!(
                        serde_json::to_vec(&Frame::Terminal(actual)).unwrap().len()
                            < MAX_FRAME_BYTES
                    );
                    break;
                }
                Frame::Heartbeat { .. } => {}
                frame => panic!("unexpected frame: {frame:?}"),
            }
        }
    }
}
