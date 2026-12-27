//! One host-owned runner connection feeds durable replay, independently of any
//! caller socket. Callers read committed frames and submit input to that owner.
use super::*;
use crate::replay::Store;
use crate::state::jobs::storage::ReplayCompletion;
use serde::Deserialize;
use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;

/// Longest gap between host writes to a job VM's runner channel, well inside
/// the runner's 60-second wire inactivity limit.
pub(super) const GUEST_HEARTBEAT: Duration = Duration::from_secs(5);

/// Longest gap between host writes to an attached caller, inside ck-motor's
/// 60-second read inactivity limit. Heartbeats are live-only, not replay records.
pub(super) const CLIENT_HEARTBEAT: Duration = Duration::from_secs(10);

// A lost client must not keep its connection and the returned files it reads.
// It counts as lost when it takes no byte for this long. A slow one may finish its
// frame: after a reconnect the frame starts over, and would never get through.
const REPLAY_STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Limit for one frame to a client that keeps taking bytes.
const REPLAY_FRAME_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Report a stalled spool handover before the runner's 60-second timeout.
const LIVE_UPLOAD_NOTICE: Duration = Duration::from_secs(10);
/// How often a running upload is checked against the time its job has left.
const UPLOAD_TIME_CHECK: Duration = Duration::from_secs(1);
const TERMINAL_ACK_TIMEOUT: Duration = Duration::from_secs(300);

/// Returned files come in chunks of up to 1 MiB. Up to four chunks, or 4 MiB,
/// are stored with one wait for the disk.
const CHUNKS_PER_COMMIT: usize = 4;
const CHUNK_BYTES_PER_COMMIT: usize = 4 * 1024 * 1024;
/// How long chunks may wait for more to join them. No caller can read a chunk
/// before the manifest that follows the last one.
const CHUNK_WAIT: Duration = Duration::from_millis(50);

// A liveness frame may wait for the caller without holding up input reads.
// Once a frame is partly written, finish it before any other frame, and keep
// only the latest liveness update behind it.
#[derive(Default)]
struct LivenessWrite {
    bytes: Vec<u8>,
    written: usize,
    latest: Option<Vec<u8>>,
}
impl LivenessWrite {
    fn queue(&mut self, bytes: Vec<u8>) {
        if self.written == 0 {
            self.bytes = bytes;
        } else {
            self.latest = Some(bytes);
        }
    }

    fn queue_frame(&mut self, frame: &Value) -> Result<()> {
        let body = serde_json::to_vec(frame)?;
        ensure!(body.len() <= FRAME_LIMIT, "frame too large");
        self.queue([(body.len() as u32).to_be_bytes().as_slice(), &body].concat());
        Ok(())
    }

    fn pending(&self) -> bool {
        !self.bytes.is_empty()
    }

    async fn send(&mut self, write: &mut (impl AsyncWrite + Unpin)) -> std::io::Result<()> {
        // `write` is cancellation-safe in select; retain its progress so a
        // read winning the select cannot truncate the frame.
        while self.written < self.bytes.len() {
            let n = write.write(&self.bytes[self.written..]).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            self.written += n;
        }
        write.flush().await?;
        self.written = 0;
        self.bytes = self.latest.take().unwrap_or_default();
        Ok(())
    }

    async fn before_ordered(&mut self, write: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        // The caller must get ordered output even if liveness updates were
        // queued. Only bytes already on the wire need to be completed first.
        self.latest = None;
        if self.written != 0 {
            self.send(write)
                .await
                .map_err(anyhow::Error::from)
                .map_err(client_io)?;
        }
        self.bytes.clear();
        Ok(())
    }
}

struct Input {
    frame: Raw,
    reply: Option<oneshot::Sender<Vec<u8>>>,
}

/// One request of a caller. `reply` is set once the runner has been asked.
struct Request {
    frame: Raw,
    reply: Option<oneshot::Receiver<Vec<u8>>>,
}

/// Requests that arrived while the host was still writing replay to their
/// caller. A slow caller can take minutes to read it all, and its cancel must
/// not wait for that.
#[derive(Default)]
pub(super) struct Intake {
    requests: std::collections::VecDeque<Request>,
    failed: Option<anyhow::Error>,
}
impl Intake {
    /// Reading stops at this many. They are answered after the current frame.
    pub(super) const LIMIT: usize = 4;

    async fn next(
        &mut self,
        reader: &mut Reader,
        read: &mut (impl AsyncRead + Unpin),
    ) -> Result<Request> {
        if let Some(request) = self.requests.pop_front() {
            return Ok(request);
        }
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        let frame = reader.next(read).await?;
        Ok(Request { frame, reply: None })
    }

    /// Runs `write`, and meanwhile reads requests. One for which `runner` names
    /// the runner's input is passed on at once; its answer waits its turn.
    async fn during<T>(
        &mut self,
        reader: &mut Reader,
        read: &mut (impl AsyncRead + Unpin),
        runner: impl Fn(&Value) -> Option<mpsc::Sender<Input>>,
        write: impl Future<Output = T>,
    ) -> T {
        tokio::select! {
            biased;
            never = self.fill(reader, read, runner) => match never {},
            result = write => result,
        }
    }

    /// Never returns, and can be dropped at any await without losing a request.
    async fn fill(
        &mut self,
        reader: &mut Reader,
        read: &mut (impl AsyncRead + Unpin),
        runner: impl Fn(&Value) -> Option<mpsc::Sender<Input>>,
    ) -> std::convert::Infallible {
        while self.failed.is_none() && self.requests.len() < Self::LIMIT {
            let frame = match reader.next(read).await {
                Ok(frame) => frame,
                Err(error) => {
                    // A caller may close its side and still read.
                    self.failed = Some(error);
                    break;
                }
            };
            if frame.value["type"] == "heartbeat" {
                continue;
            }
            let runner = runner(&frame.value);
            self.requests.push_back(Request { frame, reply: None });
            let Some(runner) = runner else { continue };
            if let Ok(slot) = runner.reserve().await {
                let request = self.requests.back_mut().expect("queued request");
                let (reply, response) = oneshot::channel();
                slot.send(Input {
                    frame: request.frame.clone(),
                    reply: Some(reply),
                });
                request.reply = Some(response);
            };
        }
        std::future::pending().await
    }
}

#[derive(Clone, Copy)]
struct CallerUpload {
    waiting_on: &'static str,
    liveness_pending: bool,
}

pub(crate) struct Stream {
    job: String,
    host: Arc<HostMutex>,
    store: Mutex<std::result::Result<Store, String>>,
    input: Mutex<Option<mpsc::Sender<Input>>>,
    runner_heartbeat: watch::Sender<Option<Vec<u8>>>,
    /// Wakes callers that have read everything when the store changes.
    store_changed: watch::Sender<()>,
    running: AtomicBool,
    upload_detached: AtomicBool,
    caller_upload: Mutex<CallerUpload>,
    terminal_delivered: AtomicBool,
    /// Held to choose what a caller gets next, and to replace an interrupted
    /// upload's terminal by a cancelled one. Never held while writing to a
    /// caller, who may be slow.
    terminal_delivery: tokio::sync::Mutex<()>,
    /// Connections that are reading returned files. Changed under the store
    /// lock when one begins, so that an expiry sees every reader before it
    /// decides.
    return_readers: AtomicUsize,
    #[cfg(test)]
    crash: AtomicBool,
}
/// Keeps the returned files of a replay for one connection, from the first
/// frame it reads until it ends. Files that disappeared halfway through would
/// leave the caller with some chunks and a manifest that says none are left.
struct ReturnsReader(Arc<Stream>);
impl ReturnsReader {
    /// The caller holds the store lock.
    fn begin(stream: &Arc<Stream>) -> Self {
        stream.return_readers.fetch_add(1, Ordering::AcqRel);
        Self(stream.clone())
    }
}
impl Drop for ReturnsReader {
    fn drop(&mut self) {
        self.0.return_readers.fetch_sub(1, Ordering::AcqRel);
    }
}
impl Stream {
    #[cfg(test)]
    pub(super) async fn enqueue_for_test(&self, value: &Value) {
        let body = serde_json::to_vec(value).unwrap();
        let bytes = [(body.len() as u32).to_be_bytes().as_slice(), &body].concat();
        let sender = self.input.lock().unwrap().as_ref().unwrap().clone();
        let frame = Raw {
            bytes,
            value: value.clone(),
            chunk: None,
        };
        sender.send(Input { frame, reply: None }).await.unwrap();
    }
    /// Returns whether this replay needs no further expiry in this process.
    pub(super) fn expire_chunks(&self, now_ms: u64) -> Result<bool> {
        let (due, overdue) = {
            let store = self.store.lock().expect("replay store");
            if store.is_err() {
                return Ok(true);
            }
            // A quarantined replay keeps its files as evidence and has no
            // open store to expire. Reporting that as an error would fail
            // every host tick for as long as the stream stays loaded.
            //
            // Retention starts only once the replay holds its terminal: until
            // then return chunks may still be arriving, and discarding the ones
            // already stored would leave a sequence gap in front of the later
            // ones. A stored terminal is final, and the host records the job's
            // end before it appends that terminal, so the end read here,
            // under the store lock and after the check, is the settled one.
            // The lock order, store then host, is the one appends use.
            if !store.as_ref().is_ok_and(Store::ended) {
                return Ok(false);
            }
            let host = self.host.lock().expect("host lock");
            let over =
                |now_ms| crate::billing::chunk_retention_over(&host.snapshot, &self.job, now_ms);
            // A reader that began in time gets the whole retention period
            // once more, so that a stuck one cannot hold the space for good.
            (
                over(now_ms),
                over(now_ms.saturating_sub(crate::billing::RECORD_RETENTION_MS)),
            )
        };
        if !due {
            return Ok(false);
        }
        self.with_store(|store| {
            if !overdue && self.return_readers.load(Ordering::Acquire) > 0 {
                return Ok(false);
            }
            store.expire_chunks()?;
            Ok(true)
        })
    }
    /// Whether this replay still holds returned files to expire.
    pub(super) fn holds_returned_files(&self) -> bool {
        self.store
            .lock()
            .expect("replay store")
            .as_ref()
            .is_ok_and(Store::holds_returned_files)
    }
    pub(super) fn with_store<T>(&self, f: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
        let mut store = self.store.lock().expect("replay store");
        let already_quarantined = store.is_err();
        let before = store.as_ref().ok().map(Store::revision);
        let result = match &mut *store {
            Ok(store) => f(store),
            Err(error) => Err(anyhow::anyhow!("quarantined job replay: {error}")),
        };
        let completion = if let Err(error) = &result {
            if !already_quarantined {
                *store = Err(error.to_string());
            }
            Some(ReplayCompletion::Quarantined)
        } else if store.as_ref().is_ok_and(|store| store.ended()) {
            Some(ReplayCompletion::Terminal)
        } else {
            None
        };
        if store.as_ref().ok().map(Store::revision) != before {
            self.store_changed.send_replace(());
        }
        if let Some(completion) = completion {
            self.host
                .lock()
                .expect("host lock")
                .job_replay_closed(&self.job, completion)?;
        }
        result
    }
    #[cfg(test)]
    /// Stands in for the runner's connection: yields each control request with
    /// the channel for its answer.
    pub(super) fn runner_for_test(
        &self,
    ) -> mpsc::UnboundedReceiver<(Value, oneshot::Sender<Vec<u8>>)> {
        let (sender, mut requests) = mpsc::channel::<Input>(1);
        *self.input.lock().unwrap() = Some(sender);
        let (forward, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(Input { frame, reply }) = requests.recv().await {
                if let Some(reply) = reply {
                    let _ = forward.send((frame.value, reply));
                }
            }
        });
        received
    }
    #[cfg(test)]
    pub(super) fn crash_for_test(&self) {
        self.crash.store(true, Ordering::Release);
    }
    #[cfg(test)]
    pub(super) fn running_for_test(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

impl Runtime {
    pub(crate) fn erase_closed_job_replay(&self, job: &str) -> Result<()> {
        // Under this lock no reader can be opening the replay, and none opens
        // it later: the quarantine below is saved before the lock is given up.
        self.replay_opens
            .with(job, || self.erase_unopened_job_replay(job))
    }

    /// The caller holds the job's `replay_opens` lock.
    fn erase_unopened_job_replay(&self, job: &str) -> Result<()> {
        let stream = self.loaded_job_stream(job);
        // Existing readers and writers of an open replay wait here, or find it
        // closed.
        let mut store = stream
            .as_ref()
            .map(|stream| stream.store.lock().expect("replay store"));
        let mut host = self.host.lock().expect("host lock");
        // If deletion is interrupted, the durable quarantine prevents Attach
        // from reopening a partial store; the removal worker can retry it.
        host.job_replay_closed(job, ReplayCompletion::Quarantined)?;
        if let Some(store) = store.as_deref_mut() {
            *store = Err("closed account replay expired".into());
        }
        if let Some(stream) = &stream {
            stream.store_changed.send_replace(());
        }
        if let Some(directory) = host.journal_directory() {
            crate::replay::erase(&directory, job)?;
        }
        Ok(())
    }

    fn loaded_job_stream(&self, job: &str) -> Option<Arc<Stream>> {
        self.job_streams
            .lock()
            .expect("job streams")
            .get(job)
            .cloned()
    }

    /// The job's replay, opened from the disk if no one has it open. That reads
    /// all of its stored output, so an async task must call this through
    /// `spawn_blocking`. Readers of other jobs do not wait for it.
    pub(super) fn job_stream(&self, job: &str) -> Result<Arc<Stream>> {
        if let Some(stream) = self.loaded_job_stream(job) {
            return Ok(stream);
        }
        self.replay_opens.with(job, || {
            // Another reader may have opened it while this one waited.
            match self.loaded_job_stream(job) {
                Some(stream) => Ok(stream),
                None => self.open_job_stream(job),
            }
        })
    }

    /// The caller holds the job's `replay_opens` lock.
    fn open_job_stream(&self, job: &str) -> Result<Arc<Stream>> {
        let directory = self
            .host
            .lock()
            .expect("host lock")
            .journal_directory()
            .context("job replay requires a journal directory")?;
        let quarantined = self
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .per_job
            .executions[job]
            .replay_completion
            == Some(ReplayCompletion::Quarantined);
        let store = (if quarantined {
            Err(anyhow::anyhow!("job replay is durably quarantined"))
        } else {
            #[cfg(test)]
            {
                let hook = self.on_replay_open.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook(job);
                }
            }
            Store::open(&directory, job)
        })
        .and_then(|mut store| {
            publish_to_store(self, job, &mut store)?;
            let host = self.host.lock().expect("host lock");
            ensure!(
                store.ended()
                    || !host.snapshot.per_job.executions[job].ended
                    || host.host_settled_frames(job, 0).is_some(),
                "finished job is missing its replay terminal"
            );
            // A Run the host relayed without return paths can never produce
            // returned chunks, so a reopened store accepts none.
            if host.snapshot.per_job.executions[job].relayed_return_paths == Some(false) {
                store.set_return_limit(0)?;
            }
            drop(host);
            // A file commit can outlive its following state transaction. Restore
            // observations and the watermark before exposing any committed bytes.
            if store.ended() {
                self.host
                    .lock()
                    .expect("host lock")
                    .job_replay_closed(job, ReplayCompletion::Terminal)?;
            }
            for position in store.lifecycle_positions() {
                let frame =
                    crate::replay::decode(&store.frame(position)?.context("replay frame")?)?;
                self.observe_job_frame(job, &frame)?;
            }
            if let Some(seq) = store.last_seq() {
                self.host.lock().expect("host lock").watermark(job, seq)?;
            }
            Ok(store)
        })
        .map_err(|error| {
            tracing::error!(jti = job, cause = %error_cause(&error), "job_replay_quarantined");
            error.to_string()
        });
        let completion = match &store {
            Err(_) => Some(ReplayCompletion::Quarantined),
            Ok(store) if store.ended() => Some(ReplayCompletion::Terminal),
            _ => None,
        };
        if let Some(completion) = completion {
            self.host
                .lock()
                .expect("host lock")
                .job_replay_closed(job, completion)?;
        }
        let stream = Arc::new(Stream {
            job: job.to_owned(),
            host: self.host.clone(),
            store: Mutex::new(store),
            input: Mutex::new(None),
            runner_heartbeat: watch::channel(None).0,
            store_changed: watch::channel(()).0,
            running: AtomicBool::new(false),
            upload_detached: AtomicBool::new(false),
            caller_upload: Mutex::new(CallerUpload {
                waiting_on: "handover",
                liveness_pending: false,
            }),
            terminal_delivered: AtomicBool::new(false),
            terminal_delivery: tokio::sync::Mutex::new(()),
            return_readers: AtomicUsize::new(0),
            #[cfg(test)]
            crash: AtomicBool::new(false),
        });
        self.job_streams
            .lock()
            .expect("job streams")
            .insert(job.to_owned(), stream.clone());
        Ok(stream)
    }

    pub(super) fn resume_job_stream(self: &Arc<Self>, execution: &Execution) -> Result<()> {
        let stream = self.job_stream(&execution.claims.jti)?;
        // An unreadable replay belongs to this job, not to host startup. Never
        // restart its command or authorize a second VM to repair missing output.
        if stream.with_store(|s| Ok(s.ended())).is_err() {
            return Ok(());
        }
        self.launch_job_stream_inner(execution.claims.clone(), None, None)
    }

    pub(super) fn launch_job_stream(
        self: &Arc<Self>,
        claims: Claims,
        guest: std::os::unix::net::UnixStream,
        prelude: Option<(u64, Replay)>,
    ) -> Result<()> {
        self.launch_job_stream_inner(claims, Some(guest), prelude)
    }

    fn launch_job_stream_inner(
        self: &Arc<Self>,
        claims: Claims,
        guest: Option<std::os::unix::net::UnixStream>,
        prelude: Option<(u64, Replay)>,
    ) -> Result<()> {
        let stream = self.job_stream(&claims.jti)?;
        if stream.running.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel(1);
        *stream.input.lock().expect("job input") = Some(tx);
        let runtime = self.clone();
        // Keep this job's relay logs on the caller's subscriber, as the
        // other host worker threads do.
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        std::thread::spawn(move || {
            let _dispatch = tracing::dispatcher::set_default(&dispatch);
            let result = (|| -> Result<()> {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(collect(
                        &runtime, &claims, &stream, guest, prelude, rx, unix_ms,
                    ))
            })();
            if let Err(error) = result {
                tracing::warn!(jti = claims.jti, cause = %error_cause(&error), "job_runner_channel_failed");
                let timeout = match &runtime.host.lock().expect("host lock").settings {
                    crate::config::HostSettings::PerJob(s) => s.teardown_timeout_ms,
                    _ => unreachable!(),
                };
                let grace = Duration::from_millis(timeout);
                let began = std::time::Instant::now();
                super::runner_diagnostics::collect(runtime.control.clone(), &claims.jti, grace);
                std::thread::sleep(grace.saturating_sub(began.elapsed()));
                if let Err(error) = runtime.stop_job(&claims.jti, true, true) {
                    tracing::error!(jti = claims.jti, cause = %error_cause(&error), "job_teardown_failed");
                }
                if let Err(error) = publish_settlement(&runtime, &claims.jti, &stream) {
                    tracing::error!(jti = claims.jti, cause = %error_cause(&error), "job_settlement_replay_failed");
                }
            }
            stream.running.store(false, Ordering::Release);
            *stream.input.lock().expect("job input") = None;
        });
        Ok(())
    }
}

/// Stores the chunks read so far. Nothing that follows them on the connection
/// is stored before this returns.
async fn store_chunks(
    runtime: &Arc<Runtime>,
    stream: &Arc<Stream>,
    chunks: &mut Vec<Raw>,
) -> Result<()> {
    if chunks.is_empty() {
        return Ok(());
    }
    let chunks = std::mem::take(chunks);
    let runtime = runtime.clone();
    let stream = stream.clone();
    tokio::task::spawn_blocking(move || {
        stream.with_store(|store| {
            store.append_chunks(chunks.iter().map(|chunk| chunk.bytes.as_slice()))?;
            let seq = chunks.iter().filter_map(|c| c.value["seq"].as_u64()).max();
            if let Some(seq) = seq {
                runtime
                    .host
                    .lock_for("record replay watermark")
                    .expect("host lock")
                    .watermark(&stream.job, seq)
                    .context("record replay watermark")?;
            }
            Ok(())
        })
    })
    .await?
}

async fn collect(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    store: &Arc<Stream>,
    guest: Option<std::os::unix::net::UnixStream>,
    mut prelude: Option<(u64, Replay)>,
    mut commands: mpsc::Receiver<Input>,
    now_ms: impl Fn() -> u64,
) -> Result<()> {
    let resume = guest.is_none();
    if resume {
        let runtime = runtime.clone();
        let job = claims.jti.clone();
        tokio::task::spawn_blocking(move || runtime.sync_remote_cache_write_block(&job, true))
            .await?
            .context("sync cache write block before resuming relay")?;
    }
    let guest = match guest {
        Some(guest) => guest,
        None => runtime.control.job_relay(&claims.jti, 52)?,
    };
    guest.set_nonblocking(true)?;
    let mut guest = tokio::net::UnixStream::from_std(guest)?;
    if resume {
        let mut lease = verified_lease(claims, true);
        lease["mirror_reports"] = json!(true);
        write_frame(&mut guest, &lease).await?;
        write_frame(&mut guest, &json!({"type":"hello","protocol_version":1,"started":true,"return_paths":true,"return_chunked":true})).await?;
        loop {
            if read_frame(&mut guest).await?["type"] == "hello" {
                break;
            }
        }
        // Resume inclusively from the last stored sequence so duplicate removal
        // also covers a crash after storage but before the watermark transaction.
        let from = store.with_store(|s| Ok(s.last_seq().unwrap_or(0)))?;
        write_frame(
            &mut guest,
            &json!({"type":"attach","job_id":claims.jti,"from_seq":from}),
        )
        .await?;
    }
    let (mut read, write) = guest.split();
    let write = tokio::sync::Mutex::new(write);
    let mut have_replies = prelude.as_ref().map_or(0, |(_, p)| p.have_replies);
    let mut withdraw_replies = prelude.as_ref().map_or(0, |(_, p)| p.withdraw_replies);
    let pending = Mutex::new(BTreeMap::<
        String,
        std::collections::VecDeque<oneshot::Sender<Vec<u8>>>,
    >::new());
    let (replay_finished, watch_handover) = oneshot::channel();
    let first_live_forwarded = Cell::new(false);
    let guest_write_pending = Cell::new(false);
    let upload = async {
        let mut upload = Upload::default();
        if let Some((id, p)) = &mut prelude {
            // These lines, with the live ones below, show where an upload
            // stopped: before the host spooled it, during this replay, or
            // while the caller was still sending.
            let replay_started = std::time::Instant::now();
            tracing::info!(
                jti = claims.jti,
                spooled_bytes = p.spool.bytes,
                "job_upload_replay_started"
            );
            p.spool.file.flush().await?;
            p.spool
                .file
                .seek(std::io::SeekFrom::Start(p.hello_len))
                .await?;
            let mut remaining = p.spool.bytes.saturating_sub(p.hello_len);
            while remaining > 0 {
                let frame = raw(&mut p.spool.file).await?;
                remaining = remaining
                    .checked_sub(frame.bytes.len() as u64)
                    .context("corrupt queued spool")?;
                if frame.value["type"] == "run" {
                    let motor_protocol::Frame::Run(run) =
                        serde_json::from_value(frame.value.clone())?
                    else {
                        unreachable!()
                    };
                    let refused = {
                        let mut host = runtime
                            .host
                            .lock_for("authorize relay Run")
                            .expect("host lock");
                        if runtime.refuse_job_past_billing_window(
                            &mut host,
                            &claims.jti,
                            now_ms(),
                        )? {
                            true
                        } else {
                            host.note_job_repository(&claims.jti, &run.repository_root)?;
                            host.job_relayed_run(&claims.jti, !run.return_paths.is_empty())
                                .context("record relayed Run")?;
                            host.delivered(*id)
                                .context("authorize queued Run delivery")?;
                            false
                        }
                    };
                    if refused {
                        let runtime = runtime.clone();
                        let job = claims.jti.clone();
                        tokio::task::spawn_blocking(move || runtime.stop_job(&job, false, true))
                            .await??;
                        return Ok(());
                    }
                }
                let moved = upload.observe(&frame.value)?;
                write.lock().await.write_all(&frame.bytes).await?;
                if moved {
                    runtime.note_upload_moved(&claims.jti, now_ms());
                }
            }
            remove_spool(&p.spool.path)?;
            let (received, expected) = upload.bytes();
            tracing::info!(
                jti = claims.jti,
                chunk_frames = upload.chunk_frames,
                received_bytes = received,
                expected_bytes = expected,
                elapsed_ms = replay_started.elapsed().as_millis() as u64,
                "job_upload_replay_finished"
            );
            if !upload.complete() {
                let _ = replay_finished.send((received, expected));
            }
        }
        let mut forwarded_logged = upload.complete();
        // The guest runner closes its channel after 60 s without a byte from
        // the host ("wire inactivity"). The host answers client
        // heartbeats itself and the client may detach, so the host keeps the guest channel alive on its
        // own. A failed heartbeat only stops heartbeats: a guest that closed
        // its input must not fail the stream before its terminal is read.
        let mut last_write = tokio::time::Instant::now();
        let mut heartbeats = true;
        let mut time_checked: Option<tokio::time::Instant> = None;
        loop {
            if !upload.complete() && time_checked.is_none_or(|at| at.elapsed() >= UPLOAD_TIME_CHECK)
            {
                time_checked = Some(tokio::time::Instant::now());
                if runtime.end_unfinished_upload(&claims.jti, now_ms())? {
                    // From here on nothing more is passed on. What the caller
                    // still sends is taken and dropped, so that it goes on to
                    // read the result.
                    let r = runtime.clone();
                    let stream = store.clone();
                    let job = claims.jti.clone();
                    let mut stop = tokio::task::spawn_blocking(move || -> Result<()> {
                        publish_settlement(&r, &job, &stream)?;
                        r.stop_job(&job, false, true)
                    });
                    let mut stopped = false;
                    loop {
                        tokio::select! {
                            result = &mut stop, if !stopped => {
                                result??;
                                stopped = true;
                            }
                            Some(_) = commands.recv() => {}
                            _ = tokio::time::sleep(Duration::from_millis(20)), if stopped => {
                                if store.upload_detached.load(Ordering::Acquire) {
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
            if store.upload_detached.load(Ordering::Acquire)
                && !upload.complete()
                && commands.is_empty()
            {
                // The upload owner has gone and every queued chunk has been
                // forwarded. This is the only writer of Run and bundle frames;
                // it will forward no more. The runner cannot fetch or execute
                // the command without all the declared bundle bytes.
                let runtime = runtime.clone();
                let store = store.clone();
                let job = claims.jti.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    {
                        let mut host = runtime.host.lock().expect("host lock");
                        if host.snapshot.leases[&job].started_at_ms.is_none() {
                            let terminal = refusal(
                                &job,
                                "transfer_interrupted",
                                "caller disconnected before bundle upload completed",
                            );
                            host.receive_terminal_observed(&job, terminal, unix_ms(), false)?;
                        }
                    }
                    publish_settlement(&runtime, &job, &store)
                })
                .await??;
                // Let the guest finish closing its stream. The caller can
                // already replay the terminal even if the guest sends none.
                write.lock().await.shutdown().await?;
                return std::future::pending::<Result<()>>().await;
            }
            tokio::select! {
                biased;
                Some(Input { frame: Raw { bytes, value: frame, chunk }, reply }) = commands.recv() => {
                    if frame["type"] == "run" {
                        if let Ok(motor_protocol::Frame::Run(run)) = motor_protocol::Frame::deserialize(&frame) {
                            let mut host = runtime.host.lock().expect("host lock");
                            host.note_job_repository(&claims.jti, &run.repository_root)?;
                        }
                    }
                    let moved = match chunk {
                        Some(chunk) => upload.chunk(chunk),
                        None => upload.observe(&frame)?,
                    };
                    if let Some(reply) = reply {
                        let kind = format!("{}_reply", frame["type"].as_str().context("control type")?);
                        pending.lock().expect("pending replies").entry(kind).or_default().push_back(reply);
                    }
                    guest_write_pending.set(true);
                    write.lock().await.write_all(&bytes).await?;
                    guest_write_pending.set(false);
                    if moved {
                        runtime.note_upload_moved(&claims.jti, now_ms());
                    }
                    last_write = tokio::time::Instant::now();
                    if frame["type"] == "bundle_chunk" && !first_live_forwarded.replace(true) {
                        let (received, expected) = upload.bytes();
                        tracing::info!(jti = claims.jti, received_bytes = received, expected_bytes = expected, "job_upload_first_live_chunk");
                    }
                    if !forwarded_logged && upload.complete() {
                        forwarded_logged = true;
                        tracing::info!(jti = claims.jti, bytes = upload.bytes().1, "job_upload_forwarded");
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            if heartbeats && last_write.elapsed() >= GUEST_HEARTBEAT {
                guest_write_pending.set(true);
                let beat =
                    write_frame(&mut *write.lock().await, &json!({"type":"heartbeat"})).await;
                guest_write_pending.set(false);
                if let Err(error) = beat {
                    tracing::info!(jti = claims.jti, cause = %error_cause(&error), "guest_heartbeat_stopped");
                    heartbeats = false;
                }
                last_write = tokio::time::Instant::now();
            }
        }
    };
    let handover_notice = async {
        if let Ok((replayed_bytes, expected_bytes)) = watch_handover.await {
            tokio::time::sleep(LIVE_UPLOAD_NOTICE).await;
            if !first_live_forwarded.get() {
                let caller = *store.caller_upload.lock().expect("caller upload");
                tracing::info!(
                    jti = claims.jti,
                    replayed_bytes,
                    expected_bytes,
                    live_bytes = 0,
                    caller_waiting_on = if store.upload_detached.load(Ordering::Acquire) {
                        "detached"
                    } else {
                        caller.waiting_on
                    },
                    caller_liveness_pending = caller.liveness_pending,
                    collector_waiting_on = if guest_write_pending.get() {
                        "guest_write"
                    } else {
                        "input_mailbox"
                    },
                    "job_upload_live_waiting"
                );
            }
        }
        std::future::pending::<Result<()>>().await
    };
    let receive = async {
        // Whether this connection's runner has answered the Run with
        // `accepted`. A fresh connection is the only one that ever carries
        // this execution's Run, so a refusal read before it is the runner's
        // admission answer and proves the command never started.
        let mut runner_accepted = false;
        let mut chunks = Vec::new();
        loop {
            let frame = {
                let mut reading = std::pin::pin!(raw(&mut read));
                loop {
                    tokio::select! {
                        biased;
                        frame = &mut reading => break frame,
                        _ = tokio::time::sleep(CHUNK_WAIT), if !chunks.is_empty() => {
                            store_chunks(runtime, store, &mut chunks).await?;
                        }
                    }
                }
            };
            let mut frame = match frame {
                Ok(frame) => frame,
                Err(error) => {
                    store_chunks(runtime, store, &mut chunks).await?;
                    return Err(error);
                }
            };
            let mut refused_before_start = false;
            match frame.value["type"].as_str() {
                Some("have_reply") if have_replies > 0 => {
                    have_replies -= 1;
                    continue;
                }
                Some("withdraw_reply") if withdraw_replies > 0 => {
                    withdraw_replies -= 1;
                    continue;
                }
                Some("accepted") => {
                    runner_accepted = true;
                    let limit = runtime
                        .host
                        .lock()
                        .expect("host lock")
                        .job_run_accepted(&claims.jti)
                        .context("record runner Run acceptance")?;
                    store.with_store(|s| s.set_return_limit(limit))?;
                    continue;
                }
                Some("hello") => continue,
                Some("heartbeat") => {
                    store.runner_heartbeat.send_replace(Some(frame.bytes));
                    continue;
                }
                // The host already told the caller its Run was accepted and
                // queued while the VM booted. A runner that then refuses the
                // Run at admission answers with a bare `refusal`, which replay
                // does not store, and keeps its channel open. Without a stored
                // terminal the caller would wait on queued heartbeats forever.
                Some("refusal") if !resume && !runner_accepted => {
                    if let Some(terminal) = admission_refusal(runtime, &claims.jti, &frame.value) {
                        tracing::warn!(
                            jti = claims.jti,
                            reason = terminal["outcome"]["reason"].as_str(),
                            "job_runner_refused_before_start"
                        );
                        let data = serde_json::to_vec(&terminal)?;
                        frame = Raw {
                            bytes: [(data.len() as u32).to_be_bytes().as_slice(), &data].concat(),
                            value: terminal,
                            chunk: None,
                        };
                        refused_before_start = true;
                    }
                }
                _ => {}
            }
            if frame.value["type"] == "return_chunk" {
                chunks.push(frame);
                let bytes: usize = chunks.iter().map(|chunk: &Raw| chunk.bytes.len()).sum();
                if chunks.len() >= CHUNKS_PER_COMMIT || bytes >= CHUNK_BYTES_PER_COMMIT {
                    store_chunks(runtime, store, &mut chunks).await?;
                }
                continue;
            }
            store_chunks(runtime, store, &mut chunks).await?;
            let terminal = frame.value["type"] == "terminal";
            let response = is_reply(&frame.value).then(|| frame.clone());
            let s = store.clone();
            let r = runtime.clone();
            let job = claims.jti.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let seq = frame.value["seq"].as_u64();
                s.with_store(|s| {
                    let delivery = if frame.value["type"] == "terminal" && !s.ended() {
                        r.observe_job_frame(&job, &frame.value)
                            .context("record runner terminal")?
                            .map(|terminal| host_terminal_delivery(terminal, s.last_seq()))
                            .filter(|terminal| *terminal != frame.value)
                            .map(|terminal| -> Result<Vec<u8>> {
                                let data = serde_json::to_vec(&terminal)?;
                                Ok([(data.len() as u32).to_be_bytes().as_slice(), &data].concat())
                            })
                            .transpose()?
                    } else {
                        None
                    };
                    let appended = s.append_delivery(&frame.bytes, delivery.as_deref())?;
                    let mut host = r
                        .host
                        .lock_for("record replay watermark")
                        .expect("host lock");
                    if let Some(seq) = seq {
                        host.watermark(&job, seq)
                            .context("record replay watermark")?;
                    }
                    drop(host);
                    if appended && frame.value["type"] != "terminal" {
                        r.observe_job_frame(&job, &frame.value)?;
                    }
                    Ok(())
                })?;
                Ok(())
            })
            .await??;
            if let Some(response) = response {
                let reply = pending
                    .lock()
                    .expect("pending replies")
                    .get_mut(response.value["type"].as_str().context("reply type")?)
                    .and_then(std::collections::VecDeque::pop_front);
                if let Some(reply) = reply {
                    let _ = reply.send(response.bytes);
                }
            }
            if refused_before_start {
                // Pre-admission refusals leave no terminal for the runner to
                // acknowledge, so the host must stop the VM.
                let runtime = runtime.clone();
                let job = claims.jti.clone();
                tokio::task::spawn_blocking(move || runtime.stop_job(&job, false, true))
                    .await?
                    .context("stop job VM after runner admission refusal")?;
                return Ok::<bool, anyhow::Error>(false);
            }
            if terminal {
                // Once acknowledged, the guest drains its reports, unmounts
                // its disks and ends the VM. Record the clean stop before the
                // guest can exit; a forced stop later upgrades it to unclean.
                runtime
                    .host
                    .lock()
                    .expect("host lock")
                    .job_stop_intent(&claims.jti, false)
                    .context("record clean job VM stop before terminal acknowledgement")?;
                let ack_written = tokio::time::timeout(TERMINAL_ACK_TIMEOUT, async {
                    write_frame(
                        &mut *write.lock().await,
                        &json!({"type":"terminal_stored","jti":claims.jti}),
                    )
                    .await
                })
                .await
                .is_ok_and(|result| result.is_ok());
                if !ack_written {
                    // The committed terminal still wins; a hard stop only
                    // quarantines the unfinished disk cleanup.
                    let runtime = runtime.clone();
                    let job = claims.jti.clone();
                    tokio::task::spawn_blocking(move || runtime.stop_job(&job, false, true))
                        .await?
                        .context("stop job VM after terminal acknowledgement failed")?;
                } else {
                    // Writing it can have taken minutes.
                    runtime
                        .guest_ends
                        .lock()
                        .expect("guest ends")
                        .insert(claims.jti.clone(), now_ms());
                }
                return Ok(ack_written);
            }
        }
    };
    #[cfg(test)]
    let crashed = async {
        while !store.crash.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    #[cfg(not(test))]
    let crashed = std::future::pending::<()>();
    let ack_written = tokio::select! {
        result = upload => return result,
        result = receive => result?,
        result = handover_notice => return result,
        _ = crashed => return Ok(()),
    };
    if ack_written {
        drop(commands);
        drop(pending);
        // A successful Unix socket write only queues TerminalStored for
        // Firecracker. If we close now, an in-flight guest heartbeat can hit
        // EPIPE and reset the vsock before the acknowledgement reaches the
        // runner. Let the runner close the stream after it reads the ack.
        let _ = tokio::io::copy(&mut read, &mut tokio::io::sink()).await;
    }
    Ok(())
}

#[cfg(test)]
pub(super) async fn collect_for_test(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    guest: std::os::unix::net::UnixStream,
    prelude: Option<(u64, Replay)>,
    now_ms: impl Fn() -> u64,
) -> Result<()> {
    let store = runtime.job_stream(&claims.jti)?;
    let (_tx, rx) = mpsc::channel(1);
    collect(runtime, claims, &store, Some(guest), prelude, rx, now_ms).await
}

// Host settlement can be committed before the collector drains its final
// output. Freeze the delivered watermark only when committing the terminal to
// replay, using the host's own cursor rather than the guest's terminal claims.
fn host_terminal_delivery(mut terminal: Value, last_seq: Option<u64>) -> Value {
    if terminal["outcome"]["type"] == "outcome_unknown"
        || matches!(
            terminal["oom_kill"]["cause"].as_str(),
            Some("host_pressure" | "host_oom")
        )
    {
        let fields = terminal.as_object_mut().expect("terminal object");
        if let Some(seq) = last_seq {
            fields.insert("last_seq".into(), seq.into());
        } else {
            fields.remove("last_seq");
        }
    }
    terminal
}

/// The stored terminal for a runner's admission `refusal` of this job's Run:
/// `refused_before_start` with the runner's reason and detail and `ran: none`,
/// the shape a runner gives its own no-start terminals. `None` when the frame
/// is not a well-formed refusal of this job, or the host has recorded a start,
/// so those keep their existing handling.
fn admission_refusal(runtime: &Runtime, job: &str, frame: &Value) -> Option<Value> {
    let motor_protocol::Frame::Refusal(refusal) =
        serde_json::from_value::<motor_protocol::Frame>(frame.clone()).ok()?
    else {
        return None;
    };
    if refusal.job_id.map(|id| id.to_string()).as_deref() != Some(job) {
        return None;
    }
    let started = runtime
        .host
        .lock()
        .expect("host lock")
        .snapshot
        .leases
        .get(job)
        .is_none_or(|lease| lease.started_at_ms.is_some());
    if started {
        return None;
    }
    let reason = serde_json::to_value(refusal.reason).ok()?;
    let mut terminal = super::refusal(job, reason.as_str()?, "");
    match refusal.detail {
        Some(detail) => terminal["refusal_detail"] = detail.into(),
        None => {
            terminal
                .as_object_mut()
                .expect("terminal object")
                .remove("refusal_detail");
        }
    }
    Some(terminal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_terminal_watermark_distinguishes_unknown_from_sequence_zero() {
        for cause in ["host_pressure", "host_oom"] {
            let terminal = json!({"type":"terminal","oom_kill":{"cause":cause},"last_seq":123});
            assert!(host_terminal_delivery(terminal.clone(), None)
                .get("last_seq")
                .is_none());
            assert_eq!(host_terminal_delivery(terminal, Some(0))["last_seq"], 0);
        }
        let terminal = json!({"type":"terminal","last_seq":123});
        assert_eq!(host_terminal_delivery(terminal.clone(), Some(5)), terminal);
    }

    #[test]
    fn upload_progress_counts_only_contiguous_bundle_bytes() {
        let chunk = |index: u32, offset: u64, data: &str| json!({"type":"bundle_chunk","index":index,"offset":offset,"data":data});
        let mut upload = Upload {
            expected: vec![6, 3],
            received: vec![0, 0],
            chunk_frames: 0,
        };
        for (index, offset, received) in [(0, 0, 3), (0, 9, 3), (0, 0, 3), (1, 0, 6), (0, 3, 9)] {
            assert!(!upload.complete());
            upload.observe(&chunk(index, offset, "YWJj")).unwrap();
            assert_eq!(upload.bytes(), (received, 9));
        }
        assert!(upload.complete());
        assert_eq!(upload.chunk_frames, 5);
        assert!(upload.observe(&chunk(0, 6, "not base64")).is_err());
        assert!(upload
            .observe(&json!({"type":"bundle_chunk","index":0}))
            .is_err());
    }
}

pub(super) fn publish_settlement(runtime: &Runtime, job: &str, stream: &Stream) -> Result<()> {
    stream.with_store(|store| publish_to_store(runtime, job, store))
}

fn is_interrupted_upload_terminal(terminal: &Value) -> bool {
    terminal["type"] == "terminal"
        && terminal["ran"] == "none"
        && terminal["outcome"]["type"] == "refused_before_start"
        && terminal["outcome"]["reason"] == "transfer_interrupted"
}

fn publish_to_store(runtime: &Runtime, job: &str, store: &mut Store) -> Result<()> {
    if store.ended() {
        // The host saves the cancellation first. Reconcile a replay index
        // left behind by a crash between that commit and the replay update.
        if let Some(terminal) = runtime
            .host
            .lock()
            .expect("host lock")
            .snapshot
            .billing
            .get(job)
            .and_then(|b| b.terminal.clone())
        {
            store.cancel_interrupted_upload(&terminal)?;
        }
        return Ok(());
    }
    let (frames, vm_gone) = {
        let mut host = runtime.host.lock().expect("host lock");
        let vm_gone = host
            .snapshot
            .per_job
            .executions
            .get(job)
            .and_then(|e| e.evidence.as_ref())
            .is_some_and(|e| e.exit.is_some() || e.gone_at_ms.is_some());
        let frames = if let Some(frames) =
            host.host_settled_frames(job, store.last_seq().unwrap_or(0).saturating_add(1))
        {
            // These frames already encode proven queued-job withdrawals or
            // outcomes selected by the host's settlement evidence.
            frames
        } else if let Some(terminal) = host
            .snapshot
            .billing
            .get(job)
            .and_then(|b| b.terminal.as_ref())
            .filter(|terminal| is_interrupted_upload_terminal(terminal))
        {
            // The terminal is already durable, even if the VM is still
            // stopping or the host crashed before indexing the replay.
            vec![terminal.clone()]
        } else {
            let execution = &host.snapshot.per_job.executions[job];
            if !execution.ended
                || !execution
                    .evidence
                    .as_ref()
                    .is_some_and(|e| e.exit.is_some() || e.evidence_expired)
            {
                return Ok(());
            }
            // Queued-job withdrawal ends an undelivered lease with zero usage,
            // so no Run can later be delivered. Missing Started proves nothing.
            let lease = &host.snapshot.leases[job];
            let never_started = !lease.delivered
                && lease.started_at_ms.is_none()
                && host.snapshot.zero_usage.contains_key(job);
            let terminal = if never_started {
                host.snapshot
                    .billing
                    .get(job)
                    .and_then(|b| b.terminal.clone())
                    .unwrap_or_else(|| {
                        refusal(
                            job,
                            "internal_failure",
                            "execution ended before Run delivery",
                        )
                    })
            } else {
                // An ended VM proves no more output can arrive, not that its
                // delivered Run never started. Missing history stays unknown.
                host_terminal_delivery(
                    json!({"type":"terminal","job_id":job,"outcome":{"type":"outcome_unknown"},"wall_ms":0,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null}),
                    store.last_seq(),
                )
            };
            let mut next = host.snapshot.clone();
            next.billing.entry(job.into()).or_default().terminal = Some(terminal.clone());
            host.save(next)?;
            vec![terminal]
        };
        (frames, vm_gone)
    };
    for frame in frames {
        if frame["type"] == "hosted_terminal" {
            continue;
        }
        let mut frame = host_terminal_delivery(frame, store.last_seq());
        // The whole job ran inside its VM. Once that is gone, a caller whose
        // result was lost may start the job again without a second one running.
        if vm_gone && frame["outcome"]["type"] == "outcome_unknown" {
            frame["execution_ended"] = true.into();
        }
        let data = serde_json::to_vec(&frame)?;
        let bytes = [(data.len() as u32).to_be_bytes().as_slice(), &data].concat();
        store.append(&bytes)?;
        if let Some(seq) = frame["seq"].as_u64() {
            runtime
                .host
                .lock()
                .expect("host lock")
                .watermark(job, seq)?;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct ReplayProgress {
    pub attached: bool,
    pub position: u64,
    pub last_delivered_seq: Option<u64>,
    pub timeout_bytes: Option<(usize, usize)>,
}

/// Counts the bytes that the client takes, and ends a write with an error when it
/// takes none for `REPLAY_STALL_TIMEOUT`.
struct ReplayWrite<'a, W> {
    inner: &'a mut W,
    accepted: usize,
    stall: Pin<Box<tokio::time::Sleep>>,
    stalled: bool,
}

impl<'a, W: AsyncWrite + Unpin> ReplayWrite<'a, W> {
    fn new(inner: &'a mut W) -> Self {
        Self {
            inner,
            accepted: 0,
            stall: Box::pin(tokio::time::sleep(REPLAY_STALL_TIMEOUT)),
            stalled: false,
        }
    }

    /// What `result` of writing `length` bytes here says: false if the client was
    /// too slow.
    fn finished(
        &self,
        result: Result<Result<()>, tokio::time::error::Elapsed>,
        length: usize,
        progress: &mut ReplayProgress,
    ) -> Result<bool> {
        match result {
            Ok(Ok(())) => return Ok(true),
            Ok(Err(error)) if !self.stalled => return Err(error),
            Ok(Err(_)) | Err(_) => {}
        }
        progress.timeout_bytes = Some((length, self.accepted));
        Ok(false)
    }

    fn watched<T>(
        &mut self,
        cx: &mut TaskContext<'_>,
        poll: Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        if poll.is_ready() {
            self.stall
                .as_mut()
                .reset(tokio::time::Instant::now() + REPLAY_STALL_TIMEOUT);
            return poll;
        }
        if self.stall.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.stalled = true;
        Poll::Ready(Err(std::io::ErrorKind::TimedOut.into()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ReplayWrite<'_, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut *self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &poll {
            self.accepted += n;
        }
        self.watched(cx, poll)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        let poll = Pin::new(&mut *self.inner).poll_flush(cx);
        self.watched(cx, poll)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        let poll = Pin::new(&mut *self.inner).poll_shutdown(cx);
        self.watched(cx, poll)
    }
}

async fn replay_frame<W: AsyncWrite + Unpin>(
    write: &mut W,
    bytes: &[u8],
    progress: &mut ReplayProgress,
) -> Result<bool> {
    let mut write = ReplayWrite::new(write);
    let result = tokio::time::timeout(REPLAY_FRAME_TIMEOUT, async {
        write
            .write_all(bytes)
            .await
            .map_err(anyhow::Error::from)
            .map_err(client_io)
    })
    .await;
    write.finished(result, bytes.len(), progress)
}

/// A stored `return_chunk` frame as a payload record, for a client that asked for
/// them. The replay itself keeps the JSON frame, so another client, or an
/// earlier version of this host, reads it as before. A stored frame that is no
/// valid chunk is sent as it is, and the client judges it.
fn returned_chunk_record(stored: Vec<u8>) -> Vec<u8> {
    match motor_protocol::decode_frame(&stored[4..]) {
        Ok(motor_protocol::DecodedFrame::Frame(frame)) => {
            motor_protocol::encode_payload_record(&frame).unwrap_or(stored)
        }
        _ => stored,
    }
}

async fn replay_json_frame<W: AsyncWrite + Unpin>(
    write: &mut W,
    frame: &Value,
    progress: &mut ReplayProgress,
) -> Result<bool> {
    let length = serde_json::to_vec(frame)?.len() + 4;
    let mut write = ReplayWrite::new(write);
    let result = tokio::time::timeout(REPLAY_FRAME_TIMEOUT, write_frame(&mut write, frame)).await;
    write.finished(result, length, progress)
}

async fn replay_before_ordered<W: AsyncWrite + Unpin>(
    liveness: &mut LivenessWrite,
    write: &mut W,
    progress: &mut ReplayProgress,
) -> Result<bool> {
    match tokio::time::timeout(REPLAY_STALL_TIMEOUT, liveness.before_ordered(write)).await {
        Ok(result) => result.map(|()| true),
        Err(_) => {
            progress.timeout_bytes = Some((liveness.bytes.len(), liveness.written));
            Ok(false)
        }
    }
}

#[cfg(test)]
pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    client: &mut S,
    hello: bool,
    reader: Reader,
    attached: bool,
) -> Result<ConnectionEnd> {
    serve_with_progress(
        runtime,
        claims,
        client,
        hello,
        reader,
        attached,
        &mut ReplayProgress::default(),
    )
    .await
}

pub(super) async fn serve_with_progress<S: AsyncRead + AsyncWrite + Unpin>(
    runtime: &Arc<Runtime>,
    claims: &Claims,
    client: &mut S,
    hello: bool,
    mut reader: Reader,
    mut attached: bool,
    progress: &mut ReplayProgress,
) -> Result<ConnectionEnd> {
    let stream = match runtime.loaded_job_stream(&claims.jti) {
        Some(stream) => stream,
        None => {
            let runtime = runtime.clone();
            let job = claims.jti.clone();
            tokio::task::spawn_blocking(move || runtime.job_stream(&job)).await??
        }
    };
    // Subscribing starts after the latest heartbeat: only a new runner frame
    // can describe the queue state of this caller's live attachment.
    let mut heartbeats = stream.runner_heartbeat.subscribe();
    let mut store_changed = stream.store_changed.subscribe();
    let status_started = tokio::time::Instant::now();
    let mut queue_updates = motor_protocol::QueueStatusUpdates::default();
    stream.expire_chunks(unix_ms())?;
    let _owner = (!hello).then(|| UploadOwner(stream.clone()));
    let _ = publish_settlement(runtime, &claims.jti, &stream);
    let mut position = if attached {
        0
    } else {
        stream.with_store(|s| Ok(s.next_id())).unwrap_or(0)
    };
    let mut minimum = 0;
    progress.attached = attached;
    progress.position = position;
    if hello {
        let hello = reader.next(client).await?.value;
        ensure!(hello["type"] == "hello", "expected reconnect hello");
        reader.note_hello(&hello);
        write_frame(
            client,
            &json!({"type":"hello","protocol_version":1,"started":true,"payload_records":true}),
        )
        .await?;
    }
    let (mut read, mut write) = tokio::io::split(client);
    let mut liveness = LivenessWrite::default();
    let note_input = |waiting_on, liveness: &LivenessWrite| {
        if !hello {
            *stream.caller_upload.lock().expect("caller upload") = CallerUpload {
                waiting_on,
                liveness_pending: liveness.pending(),
            };
        }
    };
    let mut last_write = tokio::time::Instant::now();
    let mut last_runner_heartbeat = None;
    // Bare host heartbeats tell ck-motor to stop timing a queue; send those
    // only once the runner has started the command. Every sequenced record
    // (started, output, returned files) comes after that.
    let mut started = false;
    let mut returns_reader: Option<ReturnsReader> = None;
    let mut intake = Intake::default();
    // The runner's input for a control request that it answers itself, as the
    // handling of requests below decides too.
    let runner = |request: &Value| {
        if !matches!(
            request["type"].as_str(),
            Some("cancel" | "withdraw" | "job_status")
        ) || request["job_id"] != claims.jti
        {
            return None;
        }
        {
            let host = runtime.host.lock().expect("host lock");
            let ended = host
                .snapshot
                .billing
                .get(&claims.jti)
                .is_some_and(|b| b.terminal.is_some());
            if ended || !host.snapshot.leases[&claims.jti].delivered {
                return None;
            }
        }
        stream.input.lock().expect("job input").clone()
    };
    loop {
        note_input("terminal_delivery", &liveness);
        let delivery = stream.terminal_delivery.lock().await;
        note_input("replay_cursor", &liveness);
        // Before the read: a frame stored during it then ends the wait below.
        store_changed.mark_unchanged();
        let s = stream.clone();
        let reading_returns = returns_reader.is_some();
        // Requests that came during the last write go before the next frame.
        let requested = !intake.requests.is_empty();
        let payload_records = reader.payload_records;
        let frame = tokio::task::spawn_blocking(move || {
            let (frame, begun, expired) = s.with_store(|store| {
                if reading_returns && store.returns_expired() {
                    return Ok((None, None, true));
                }
                if requested {
                    return Ok((None, None, false));
                }
                let frame = store.cursor_value(position, minimum)?;
                let begun = (frame.is_some() && !reading_returns && store.returns_readable())
                    .then(|| ReturnsReader::begin(&s));
                Ok((frame, begun, false))
            })?;
            let frame = frame.map(|(next, bytes, value)| {
                if payload_records && value["type"] == "return_chunk" {
                    (next, returned_chunk_record(bytes), value)
                } else {
                    (next, bytes, value)
                }
            });
            Ok::<_, anyhow::Error>((frame, begun, expired))
        })
        .await?;
        let frame = match frame {
            // This connection held the files for as long as it may. What is
            // left can no longer complete the part that it has already sent.
            Ok((_, _, true)) => return Ok(ConnectionEnd::ReplayWriteTimedOut),
            Ok((frame, begun, false)) => {
                returns_reader = returns_reader.or(begun);
                frame
            }
            Err(_) if !attached => None,
            Err(_) => {
                drop(delivery);
                note_input("caller_output", &liveness);
                if !replay_before_ordered(&mut liveness, &mut write, progress).await?
                    || !replay_json_frame(
                        &mut write,
                        &json!({"type":"terminal","job_id":claims.jti,"outcome":{"type":"outcome_unknown"},"wall_ms":0,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote","tree_hash":null,"workspace_changes":null}),
                        progress,
                    )
                    .await?
                {
                    return Ok(ConnectionEnd::ReplayWriteTimedOut);
                }
                return Ok(ConnectionEnd::SentFinalFrames);
            }
        };
        if let Some((next, bytes, value)) = frame {
            position = next;
            progress.position = position;
            started |= value["seq"].is_u64();
            if attached
                && !is_reply(&value)
                && value["seq"].as_u64().is_none_or(|seq| seq >= minimum)
            {
                if !hello && is_internal_failure_refusal(&value) && {
                    let host = runtime.host.lock().expect("host lock");
                    host.snapshot.per_job.executions[&claims.jti].boot_started
                        && !host.snapshot.leases[&claims.jti].delivered
                } {
                    // Replay may commit a boot failure before boot returns its
                    // error. After boot starts, failed() owns the live internal
                    // failure reply; before boot, the stored terminal does.
                    // Reconnects still receive the durable terminal unchanged.
                    anyhow::bail!("execution ended before Run delivery");
                }
                if is_interrupted_upload_terminal(&value) {
                    // Mark the interrupted terminal as delivered before replay
                    // can escape, even if the host restarts during the write.
                    runtime
                        .host
                        .lock()
                        .expect("host lock")
                        .terminal_delivered(&claims.jti, unix_ms())?;
                }
                if value["type"] == "terminal" {
                    // From here on this terminal stands, so no cancel has to
                    // wait until the caller has read it.
                    stream.terminal_delivered.store(true, Ordering::Release);
                }
                drop(delivery);
                note_input("caller_output", &liveness);
                let sending = async {
                    Ok::<_, anyhow::Error>(
                        replay_before_ordered(&mut liveness, &mut write, progress).await?
                            && replay_frame(&mut write, &bytes, progress).await?,
                    )
                };
                if !intake
                    .during(&mut reader, &mut read, runner, sending)
                    .await?
                {
                    return Ok(ConnectionEnd::ReplayWriteTimedOut);
                }
                last_write = tokio::time::Instant::now();
                if let Some(seq) = value["seq"].as_u64() {
                    minimum = seq.saturating_add(1);
                    progress.last_delivered_seq = Some(seq);
                }
                if value["type"] == "terminal" {
                    // Billing acknowledgements are host metadata, not runner
                    // output. Reuse their durable record after the stored
                    // terminal on live streams and reattached streams alike.
                    let hosted = runtime
                        .host
                        .lock()
                        .expect("host lock")
                        .snapshot
                        .billing
                        .get(&claims.jti)
                        .and_then(|billing| billing.hosted_terminal.clone());
                    if let Some(hosted) = hosted {
                        if !replay_json_frame(&mut write, &hosted, progress).await? {
                            return Ok(ConnectionEnd::ReplayWriteTimedOut);
                        }
                    }
                    return Ok(ConnectionEnd::SentFinalFrames);
                }
            }
            continue;
        }
        drop(delivery);
        note_input("caller_read", &liveness);
        tokio::select! {
            request = intake.next(&mut reader, &mut read) => {
                let Request { frame: request, reply: asked } = match request {
                    Ok(request) => request,
                    Err(error) if hello && error.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof) => return Ok(ConnectionEnd::Disconnected),
                    Err(error) => {
                        if !hello {
                            // The uploading caller's own connection ended. With
                            // the replay lines this tells a caller that stopped
                            // sending apart from one the host stopped reading.
                            tracing::info!(
                                jti = claims.jti,
                                clean = error.downcast_ref::<CleanClientEof>().is_some(),
                                cause = %error_cause(&error),
                                "job_caller_input_closed"
                            );
                        }
                        return Err(client_io(error));
                    }
                };
                if request.value["type"] == "heartbeat" { continue; }
                // Bundle chunks carry no job id: they continue this connection's
                // own upload, which outlasts the VM boot for a large history.
                if request.value["type"] != "bundle_chunk" {
                    ensure!(request.value["job_id"] == claims.jti, "foreign job request");
                }
                match request.value["type"].as_str() {
                    Some("attach") => {
                        minimum = request.value["from_seq"].as_u64().context("attach cursor")?;
                        position = 0;
                        attached = true;
                        progress.position = position;
                        progress.attached = attached;
                        heartbeats.mark_unchanged();
                        last_runner_heartbeat = None;
                    }
                    Some("cancel" | "withdraw" | "job_status") => {
                        note_input("caller_control", &liveness);
                        if request.value["type"] == "cancel" {
                            let _delivery = stream.terminal_delivery.lock().await;
                            if !stream.terminal_delivered.load(Ordering::Acquire) {
                                stream.with_store(|store| {
                                    let mut host = runtime.host.lock().expect("host lock");
                                    if host.cancel_interrupted_upload(&claims.jti)? {
                                        let terminal = host.snapshot.billing[&claims.jti].terminal.clone().context("cancelled terminal")?;
                                        drop(host);
                                        store.cancel_interrupted_upload(&terminal)?;
                                    }
                                    Ok(())
                                })?;
                            }
                        }
                        let kind = request.value["type"].as_str().context("control type")?.to_owned();
                        if hello && claims.purpose == Purpose::Attach && kind == "cancel" {
                            liveness.before_ordered(&mut write).await?;
                            if super::cancel(runtime, claims, &mut write, &request.value, 0, None).await? {
                                return Ok(ConnectionEnd::SentFinalFrames);
                            }
                        }
                        let (ended, delivered) = {
                            let host = runtime.host.lock().expect("host lock");
                            (
                                host.snapshot.billing.get(&claims.jti).and_then(|b| b.terminal.clone()),
                                host.snapshot.leases[&claims.jti].delivered,
                            )
                        };
                        let tx = if delivered {
                            stream.input.lock().expect("job input").clone()
                        } else {
                            None
                        };
                        if let Some(terminal) = ended {
                            let reply = stored_reply(&kind, &claims.jti, terminal)?;
                            liveness.before_ordered(&mut write).await?;
                            write_frame(&mut write, &reply).await?;
                        } else if asked.is_some() || tx.is_some() {
                            let response = match (asked, tx) {
                                (Some(response), _) => response,
                                (None, Some(tx)) => {
                                    let (reply, response) = oneshot::channel();
                                    tx.send(Input { frame: request, reply: Some(reply) }).await?;
                                    response
                                }
                                (None, None) => unreachable!(),
                            };
                            let response = response.await;
                            liveness.before_ordered(&mut write).await?;
                            match response {
                                Ok(bytes) => write.write_all(&bytes).await?,
                                Err(_) => {
                                    let terminal = runtime.host.lock().expect("host lock").snapshot.billing.get(&claims.jti).and_then(|b| b.terminal.clone()).context("runner disconnected")?;
                                    write_frame(&mut write, &stored_reply(&kind, &claims.jti, terminal)?).await?;
                                }
                            }
                        } else {
                            let status = (kind == "job_status").then(|| queue_status(runtime, claims)).flatten();
                            let reply = if let Some(status) = status {
                                let reply = motor_protocol::JobStatusReply {
                                    job_id: claims.jti.parse()?, state: status.state,
                                    waiting_on: status.waiting_on, blocker: status.blocker,
                                    queue_wait_ms: Some(0), terminal: None, unit: None, unit_alive: None,
                                };
                                serde_json::to_value(motor_protocol::Frame::JobStatusReply(reply))?
                            } else {
                                json!({"type":"refusal","job_id":claims.jti,
                                    "reason":"request_rejected","detail":"job control is not available"})
                            };
                            liveness.before_ordered(&mut write).await?;
                            write_frame(&mut write, &reply).await?;
                        }
                    }
                    Some("bundle_chunk") if attached && !hello => {
                        let tx = stream.input.lock().expect("job input").clone().context("runner disconnected")?;
                        note_input("input_mailbox", &liveness);
                        tx.send(Input { frame: request, reply: None }).await?;
                    }
                    _ => anyhow::bail!("operation_refused"),
                }
            }
            _ = heartbeats.changed(), if attached => {
                let bytes = heartbeats.borrow_and_update().clone();
                if let Some(bytes) = bytes {
                    // Repeated keepalives must not replay a change notification.
                    let mut sample: Value = serde_json::from_slice(&bytes[4..])?;
                    let sample_fields = sample.as_object_mut().context("runner heartbeat object")?;
                    let queued = sample_fields.remove("queue_status").is_some();
                    let removed = sample_fields.remove("setup").is_some() || queued;
                    last_runner_heartbeat = Some(if removed {
                        let payload = serde_json::to_vec(&sample)?;
                        let mut clean = Vec::with_capacity(payload.len() + 4);
                        clean.extend_from_slice(&u32::try_from(payload.len())?.to_be_bytes());
                        clean.extend_from_slice(&payload);
                        clean
                    } else { bytes.clone() });
                    liveness.queue(bytes);
                    last_write = tokio::time::Instant::now();
                }
            }
            result = liveness.send(&mut write), if liveness.pending() => {
                result.map_err(anyhow::Error::from).map_err(client_io)?;
                last_write = tokio::time::Instant::now();
            }
            _ = store_changed.changed() => {}
            _ = tokio::time::sleep_until(last_write + CLIENT_HEARTBEAT), if attached => {
                if started {
                    liveness.queue_frame(&json!({"type":"heartbeat"}))?;
                } else if let Some(bytes) = &last_runner_heartbeat {
                    liveness.queue(bytes.clone());
                } else {
                    // No live runner queue sample has reached this attachment.
                    // Keep the caller's capacity-queue budget paused rather
                    // than clearing its deadline with a bare heartbeat.
                    let mut frame = json!({"type":"heartbeat","queue_wait_ms":0});
                    if let Some(status) = queue_updates.update(queue_status(runtime, claims), u64::try_from(status_started.elapsed().as_millis()).unwrap_or(u64::MAX)) {
                        frame["queue_status"] = serde_json::to_value(status)?;
                    }
                    liveness.queue_frame(&frame)?;
                }
                last_write = tokio::time::Instant::now();
            }
        }
    }
}

fn is_reply(frame: &Value) -> bool {
    matches!(
        frame["type"].as_str(),
        Some("cancel_reply" | "withdraw_reply" | "job_status_reply")
    )
}

fn stored_reply(kind: &str, job: &str, mut terminal: Value) -> Result<Value> {
    Ok(match kind {
        "cancel" => json!({"type":"cancel_reply","job_id":job}),
        "withdraw" => {
            json!({"type":"withdraw_reply","outcome":if terminal["ran"] == "none" { "withdrawn" } else { "started" }})
        }
        _ => {
            terminal
                .as_object_mut()
                .context("stored terminal")?
                .remove("type");
            json!({"type":"job_status_reply","job_id":job,"state":"ended","terminal":terminal,"unit":null,"unit_alive":false})
        }
    })
}

struct UploadOwner(Arc<Stream>);
impl Drop for UploadOwner {
    fn drop(&mut self) {
        self.0.upload_detached.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct Upload {
    expected: Vec<u64>,
    received: Vec<u64>,
    /// Bundle chunk frames seen, for the upload progress log lines.
    chunk_frames: u64,
}
impl Upload {
    fn complete(&self) -> bool {
        // Extra chunks cannot undo a complete upload the runner may already
        // have accepted. Count overruns as possibly complete, not no-start.
        self.expected
            .iter()
            .zip(&self.received)
            .all(|(expected, received)| received >= expected)
    }
    /// Contiguous bytes received and bytes the Run declared, over all bundles.
    fn bytes(&self) -> (u64, u64) {
        (self.received.iter().sum(), self.expected.iter().sum())
    }
    /// Returns whether the frame brought declared bytes that were missing.
    fn observe(&mut self, frame: &Value) -> Result<bool> {
        match frame["type"].as_str() {
            Some("run") => {
                let motor_protocol::Frame::Run(run) = motor_protocol::Frame::deserialize(frame)?
                else {
                    unreachable!()
                };
                self.expected = run
                    .bundles
                    .iter()
                    .chain(
                        run.git_dependencies
                            .iter()
                            .filter_map(|dependency| dependency.bundle.as_ref()),
                    )
                    .map(|bundle| bundle.length)
                    .collect();
                self.received = vec![0; self.expected.len()];
            }
            Some("bundle_chunk") => {
                let motor_protocol::Frame::BundleChunk {
                    index,
                    offset,
                    data,
                } = motor_protocol::Frame::deserialize(frame)?
                else {
                    unreachable!()
                };
                return Ok(self.chunk(UploadChunk {
                    index,
                    offset,
                    length: data.0.len() as u64,
                }));
            }
            _ => {}
        }
        Ok(false)
    }
    /// `observe` for a chunk whose length is known.
    fn chunk(&mut self, chunk: UploadChunk) -> bool {
        self.chunk_frames += 1;
        let index = chunk.index as usize;
        match self.received.get_mut(index) {
            Some(received) if *received == chunk.offset => {
                let missing = *received < self.expected[index];
                *received = received.saturating_add(chunk.length);
                missing && chunk.length > 0
            }
            _ => false,
        }
    }
}
