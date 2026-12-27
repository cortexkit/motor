#[cfg(windows)]
use super::hvsock::Stream as UnixStream;
use super::*;
use crate::backend;
use crate::channel_reader::reader;
use crate::setup_control;
use motor_winagent::{Bounds, Frame, Peer, Phase, Protocol, State, Stream};
#[cfg(not(windows))]
use std::os::unix::net::UnixStream;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct Runtime {
    // Config clones share this guard, so service and qualification lifetimes
    // deny parent writes/deletion even between their individual control calls.
    #[cfg(windows)]
    pub(super) parent_guard: Mutex<Option<(PathBuf, fs::File)>>,
    #[cfg(windows)]
    reuse_parent_verification: AtomicBool,
    jobs: Mutex<std::collections::BTreeMap<Uuid, Arc<Control>>>,
    cleanups: Mutex<VecDeque<super::vm::Resources>>,
    cleanup_ids: Mutex<std::collections::BTreeSet<Uuid>>,
    guest_evidence: super::evidence::GuestEvidence,
    pub(super) slot_owners: super::slot::Owners,
    guest_agent_readiness: Mutex<Option<WindowsGuestAgentReadiness>>,
    returns: Mutex<std::collections::BTreeMap<Uuid, crate::return_paths::Collection>>,
    #[cfg(test)]
    pub(crate) available_memory_probe: Mutex<Option<super::memory::Probe>>,
    #[cfg(not(windows))]
    pub(crate) cache_timings: Mutex<std::collections::BTreeMap<Uuid, motor_winagent::CacheTimings>>,
}
impl Runtime {
    pub(crate) fn take_returns(&self, id: Uuid) -> Option<crate::return_paths::Collection> {
        self.returns.lock().unwrap().remove(&id)
    }
    pub(super) fn finish_prepare<T>(
        &self,
        id: Uuid,
        prepare: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let prepared = prepare();
        setup_control::check()?;
        let prepared = prepared?;
        if self.setup_aborted(id) {
            return Err(invalid("Windows setup cancelled after Hyper-V Prepare"));
        }
        Ok(prepared)
    }
    // Only the Hyper-V host path sets readiness, and it is Windows-only.
    #[cfg(windows)]
    pub(crate) fn set_guest_agent_readiness(&self, readiness: WindowsGuestAgentReadiness) {
        *self.guest_agent_readiness.lock().unwrap() = Some(readiness);
    }
    pub(crate) fn guest_agent_readiness(&self) -> Option<WindowsGuestAgentReadiness> {
        self.guest_agent_readiness.lock().unwrap().clone()
    }
    #[cfg(windows)]
    pub(crate) fn reuse_parent_verification_for_qualification(&self) {
        self.reuse_parent_verification
            .store(true, Ordering::Release);
    }
    #[cfg(windows)]
    pub(crate) fn reuses_parent_verification(&self) -> bool {
        self.reuse_parent_verification.load(Ordering::Acquire)
    }
    #[cfg(test)]
    pub(crate) fn output_blocked(&self, id: Uuid) -> bool {
        self.jobs
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|control| control.output_blocked.load(Ordering::Acquire))
    }
    pub(super) fn cleanup_failed(&self, id: Uuid, error: &io::Error) {
        self.cleanup_ids.lock().unwrap().insert(id);
        if let Some(reason) = self.slot_owners.lock().unwrap().get_mut(&id) {
            *reason = format!("cleanup pending: {error}");
        }
    }
    pub(super) fn slot_busy(&self) -> io::Error {
        let owners = self.slot_owners.lock().unwrap();
        let detail = owners
            .iter()
            .map(|(id, reason)| format!("held by {id} ({reason})"))
            .collect::<Vec<_>>()
            .join("; ");
        invalid(format!(
            "windows_slot_busy: {}",
            if detail.is_empty() {
                "held by another runner (host slot lock)"
            } else {
                &detail
            }
        ))
    }
    pub(super) fn defer_cleanup(&self, resources: super::vm::Resources) {
        tracing::info!(job_id = %resources.id, "Windows VM cleanup queued for maintenance");
        self.cleanup_ids.lock().unwrap().insert(resources.id);
        self.cleanups.lock().unwrap().push_back(resources);
    }
    pub(crate) fn cleanup_pending(&self, id: Uuid) -> bool {
        self.cleanup_ids.lock().unwrap().contains(&id)
    }
    pub(crate) fn cleanup_in_progress(&self) -> bool {
        !self.cleanup_ids.lock().unwrap().is_empty()
    }
    /// Mark `id`'s cleanup pending, or done, as a failed VM stop would.
    #[cfg(test)]
    pub(crate) fn set_cleanup_pending(&self, id: Uuid, pending: bool) {
        let mut ids = self.cleanup_ids.lock().unwrap();
        if pending {
            ids.insert(id);
        } else {
            ids.remove(&id);
        }
    }
    pub(crate) fn retry_cleanups(&self) {
        super::bun::log_pin_usage();
        // Give each queued job at most one attempt per pass, and cap the work
        // so a broken unit cannot monopolize maintenance or starve later jobs.
        let attempts = self.cleanups.lock().unwrap().len().min(8);
        for _ in 0..attempts {
            let Some(mut resources) = self.cleanups.lock().unwrap().pop_front() else {
                break;
            };
            tracing::info!(job_id = %resources.id, "retrying Windows VM cleanup");
            match resources.finalize() {
                Ok(()) => {
                    self.cleanup_ids.lock().unwrap().remove(&resources.id);
                    tracing::info!(job_id = %resources.id, "Windows VM cleanup completed; slot released");
                }
                Err(error) => {
                    self.cleanup_failed(resources.id, &error);
                    tracing::warn!(job_id = %resources.id, %error, "Windows VM cleanup retry failed");
                    self.cleanups.lock().unwrap().push_back(resources);
                }
            }
        }
    }
    pub(crate) fn reconcile_terminal(&self, terminal: &std::collections::BTreeSet<Uuid>) {
        let mut jobs = self.jobs.lock().unwrap();
        // A cancel before preparation leaves an entry that no setup ever took
        // over. Every setup and VM holds its own reference to its entry.
        jobs.retain(|id, control| !terminal.contains(id) || Arc::strong_count(control) > 1);
        // A terminal record need not have a process identity: setup can still
        // own a VM while waiting for the guest or for the execution gate.
        for (id, control) in jobs.iter() {
            if terminal.contains(id) && !control.done.load(Ordering::Acquire) {
                tracing::warn!(job_id = %id, "reconciling Windows VM owned by terminal job");
                if let Some(reason) = self.slot_owners.lock().unwrap().get_mut(id) {
                    *reason = "cleanup pending: terminal job owner stopping".into();
                }
                control.cancel.store(2, Ordering::Release);
                control.abandon();
            }
        }
    }
    pub(crate) fn prune_guest_evidence(
        &self,
        layout_root: &Path,
        held: &std::collections::BTreeSet<Uuid>,
    ) {
        self.guest_evidence
            .prune(layout_root, held, std::time::SystemTime::now());
    }
    pub(super) fn cancel(&self, id: Uuid, hard: bool) -> bool {
        if let Some(control) = self.jobs.lock().unwrap().get(&id) {
            control
                .cancel
                .fetch_max(if hard { 2 } else { 1 }, Ordering::Release);
            control.wake();
            true
        } else {
            false
        }
    }
    pub(super) fn alive(&self, id: Uuid) -> Option<bool> {
        if self.cleanup_pending(id) {
            return Some(true);
        }
        self.jobs
            .lock()
            .unwrap()
            .get(&id)
            .map(|c| !c.done.load(Ordering::Acquire))
    }
    pub(super) fn command_ended(&self, id: Uuid) -> bool {
        self.jobs
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|c| c.command_ended.load(Ordering::Acquire))
    }
    pub(super) fn abort_setup(&self, id: Uuid) {
        let mut jobs = self.jobs.lock().unwrap();
        let control = jobs.entry(id).or_default();
        control.cancel.store(2, Ordering::Release);
        control.wake();
    }
    pub(super) fn setup_aborted(&self, id: Uuid) -> bool {
        self.jobs
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|c| c.cancel.load(Ordering::Acquire) > 0)
    }
}
pub(super) fn fresh_hyperv_nonce() -> String {
    // The baked guest's DVD reader accepts exactly 32 hexadecimal bytes. Keep
    // this value unchanged in both the media and the host protocol expectation.
    Uuid::now_v7().simple().to_string()
}
pub(super) fn qualification_io_is_quiet(elapsed_ms: u64, quiet_ms: u64, available: bool) -> bool {
    available && elapsed_ms >= 15_000 && quiet_ms >= 5_000
}
pub(super) fn qualification_json(bytes: &[u8], source: &str) -> io::Result<serde_json::Value> {
    let payload = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    serde_json::from_slice(payload).map_err(|error| {
        io::Error::other(format!("Invalid qualification JSON from {source}: {error}"))
    })
}
pub(super) fn qualification_disconnect_proof(
    log: &str,
    nonce: &str,
    written: usize,
) -> Option<&'static str> {
    fn number(line: &str, marker: &str) -> Option<usize> {
        line.split_once(marker)?
            .1
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    }
    fn timed_message(line: &str) -> Option<&str> {
        let (timestamp, rest) = line.split_once(" elapsed_ms=")?;
        let (elapsed, message) = rest.split_once(' ')?;
        timestamp.parse::<u64>().ok()?;
        elapsed.parse::<u64>().ok()?;
        Some(message)
    }
    let mut episode = log.lines().map(|line| timed_message(line).unwrap_or(line));
    episode.find(|line| line.strip_prefix("boot nonce=") == Some(nonce))?;
    if episode.clone().any(|line| {
        line.starts_with("boot nonce=")
            || line.starts_with("reader frame ")
            || line.starts_with("reader unexpected host frame")
            || line.starts_with("Dismount received")
            || line.starts_with("staging ")
    }) {
        return None;
    }

    if episode
        .clone()
        .any(|line| line.starts_with("reader ended:") || line.starts_with("session ended:"))
    {
        // The host received Hello before sending the partial frame. Any bytes
        // beyond that one guest frame would be a successful reply to the probe.
        let mut hello = Vec::new();
        motor_winagent::write_frame(
            &mut hello,
            &Frame::Hello {
                version: motor_winagent::PROTOCOL_VERSION,
                nonce: nonce.into(),
            },
        )
        .ok()?;
        let expected = format!(
            "read_total={written} write_total={} frame_handed_off=false",
            hello.len()
        );
        let mut terminal = None;
        let mut session_ended = false;
        for line in episode {
            if let Some(record) = line.strip_prefix("reader ended:") {
                if terminal.is_some() || session_ended {
                    return None;
                }
                let (fields, _) = record.strip_prefix(' ')?.split_once("; ")?;
                terminal = Some(
                    match fields.strip_prefix(&expected)?.strip_prefix(" terminal=")? {
                        "clean-eof" => "clean-eof",
                        "reader-aborted-10053" => "reader-aborted-10053",
                        "reader-reset-10054" => "reader-reset-10054",
                        _ => return None,
                    },
                );
            } else if let Some(record) = line.strip_prefix("session ended:") {
                let (fields, _) = record.strip_prefix(' ')?.split_once("; ")?;
                if session_ended || terminal.is_none() || fields != expected {
                    return None;
                }
                session_ended = true;
            } else if line.starts_with("io read failed:") || line.starts_with("io write failed:") {
                if number(line, "read_total=")? > written
                    || number(line, "write_total=")? > hello.len()
                    || (terminal.is_some() && line.starts_with("io read failed:"))
                {
                    return None;
                }
            } else if line.starts_with("io read start ")
                || line.starts_with("io read done ")
                || line.starts_with("io write done ")
                || line.starts_with("reader error:")
            {
                return None;
            }
        }
        return terminal;
    }

    // Older images record each successful transfer instead of terminal totals.
    let mut total = 0usize;
    let mut last_success = None;
    let mut pending_read = None;
    let mut inbound_started = false;
    let mut terminal = None;
    let mut reported_eof = false;
    for line in episode {
        if inbound_started
            && line.contains("io write done bytes=")
            && number(line, "io write done bytes=")? > 0
        {
            return None;
        }
        if line.contains("io read start requested=") {
            let requested = number(line, "io read start requested=")?;
            if terminal.is_some() || pending_read.is_some() || requested == 0 {
                return None;
            }
            pending_read = Some(requested);
        } else if line.contains("io read done bytes=") {
            if terminal.is_some() {
                return None;
            }
            let requested = pending_read.take()?;
            let bytes = number(line, "io read done bytes=")?;
            let observed = number(line, " total=")?;
            if bytes > requested || total.checked_add(bytes)? != observed || observed > written {
                return None;
            }
            total = observed;
            if bytes == 0 {
                if last_success != Some(written) || total != written {
                    return None;
                }
                terminal = Some("clean-eof");
            } else {
                inbound_started = true;
                last_success = Some(total);
            }
        } else if line.contains("reader error:") {
            if terminal == Some("clean-eof")
                && !reported_eof
                && line.ends_with("reader error: failed to fill whole buffer")
            {
                reported_eof = true;
                continue;
            }
            if terminal.is_some()
                || pending_read.take().is_none()
                || last_success != Some(written)
                || total != written
            {
                return None;
            }
            terminal = if line.contains("(os error 10053)") {
                Some("reader-aborted-10053")
            } else if line.contains("(os error 10054)") {
                Some("reader-reset-10054")
            } else {
                return None;
            };
        }
    }
    terminal
}
struct Registration {
    runtime: Arc<Runtime>,
    id: Uuid,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.runtime.jobs.lock().unwrap().remove(&self.id);
    }
}

// Atomic flags record start, cancellation and owner-drop requests without
// waiting for the guest socket. Repeated requests update the same flags instead
// of growing a queue. The I/O thread checks them while socket writes or output
// forwarding are blocked.
#[derive(Default)]
struct Control {
    release: AtomicBool,
    cancel: AtomicU8,
    abandoned: AtomicBool,
    done: AtomicBool,
    /// Set when the agent's `Exit` frame arrives. The VM still runs then, to
    /// hand over the job's files.
    command_ended: AtomicBool,
    /// The pipeline report from the agent's `Exit` frame.
    pipestatus: Mutex<Option<Vec<i32>>>,
    worker: Mutex<Option<std::thread::Thread>>,
    #[cfg(test)]
    output_blocked: AtomicBool,
}
impl Control {
    fn wake(&self) {
        if let Some(worker) = self.worker.lock().unwrap().as_ref() {
            worker.unpark();
        }
    }
    fn abandon(&self) {
        self.abandoned.store(true, Ordering::Release);
        self.wake();
    }
}

pub(crate) struct PreparedVm {
    _registration: Option<Registration>,
    control: Arc<Control>,
    output: Mutex<Option<backend::Output>>,
    completion: mpsc::Receiver<io::Result<ExecutionOutcome>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    source_read_only: bool,
}
impl Drop for PreparedVm {
    fn drop(&mut self) {
        self.control.abandon();
    }
}
impl Execution for PreparedVm {
    fn source_read_only(&self) -> bool {
        // materialize_attempt returns only after a matching SourceSealed frame.
        self.source_read_only
    }
    fn release(&mut self) -> io::Result<()> {
        self.control.release.store(true, Ordering::Release);
        Ok(())
    }
    fn output(&self) -> io::Result<backend::Output> {
        Ok(self
            .output
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| backend::Output {
                stdout: Box::new(io::empty()),
                stderr: Box::new(io::empty()),
            }))
    }
    fn wait(&mut self) -> io::Result<ExecutionOutcome> {
        self.completion
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("Windows I/O thread stopped")))
    }
    fn pipestatus(&self) -> Option<Vec<i32>> {
        self.control.pipestatus.lock().unwrap().take()
    }
    fn reap(&self) {
        self.control.abandon();
        if let Some(thread) = self.thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }
}

pub(super) struct Clock {
    origin: Instant,
    #[cfg(test)]
    fake: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
}
impl Clock {
    fn new(config: &Config) -> Self {
        let _ = config;
        Self {
            origin: Instant::now(),
            #[cfg(test)]
            fake: config.windows_clock.clone(),
        }
    }
    fn now(&self) -> u64 {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            return fake();
        }
        self.origin.elapsed().as_millis() as u64
    }
}

struct Transport {
    stream: UnixStream,
    agent_path: PathBuf,
    input: Vec<u8>,
    protocol: Protocol,
    bounds: Bounds,
    clock: Clock,
    control: Arc<Control>,
    cancelled: bool,
    pending_cache: Option<motor_winagent::CacheTimings>,
    #[cfg(test)]
    phase_hook: Option<Arc<dyn Fn(Phase) + Send + Sync>>,
    #[cfg(test)]
    blocked_write: Option<Arc<AtomicBool>>,
}
impl Transport {
    fn into_protocol_progress(self) -> (State, usize) {
        (self.protocol.state(), self.protocol.collected_bytes())
    }

    fn check(&self) -> io::Result<()> {
        if self.control.abandoned.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "Windows VM destroyed by cancellation or owner drop",
            ));
        }
        if self.control.cancel.load(Ordering::Acquire) == 2 {
            return Err(io::Error::other(backend::VmInterruption::WindowsHardStop));
        }
        self.bounds.check(self.clock.now())
    }
    fn idle(&self) -> io::Result<()> {
        self.check()?;
        std::thread::park_timeout(Duration::from_millis(5));
        Ok(())
    }
    fn enter(&mut self, phase: Phase) -> io::Result<()> {
        self.bounds.enter(phase, self.clock.now())?;
        #[cfg(test)]
        if let Some(hook) = &self.phase_hook {
            hook(phase);
        }
        Ok(())
    }
    fn send(&mut self, frame: &Frame) -> io::Result<()> {
        self.protocol.accept(Peer::Host, frame)?;
        let mut bytes = Vec::new();
        motor_winagent::write_frame(&mut bytes, frame)?;
        let mut at = 0;
        while at < bytes.len() {
            self.check()?;
            if matches!(frame, Frame::ReceiveTree { .. } | Frame::TreeEnd { .. }) {
                // Mounting precedes extraction. Read diagnostics even when the
                // guest is not consuming upload bytes, so a setup failure cannot
                // be hidden behind a full socket's transfer deadline.
                while let Some(frame) = self.receive()? {
                    self.cache_diagnostic(frame)?;
                }
            }
            match self.stream.write(&bytes[at..]) {
                Ok(0) => {
                    return Err(super::vm::path_error(
                        "write agent socket",
                        &self.agent_path,
                        io::Error::new(io::ErrorKind::WriteZero, "agent write returned zero"),
                    ))
                }
                Ok(n) => at += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    #[cfg(test)]
                    if let Some(blocked) = &self.blocked_write {
                        blocked.store(true, Ordering::Release);
                    }
                    self.idle()?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    return Err(super::vm::path_error(
                        "write agent socket",
                        &self.agent_path,
                        e,
                    ))
                }
            }
        }
        // Completed chunks refresh upload inactivity, rather than imposing one
        // 60-second limit on the entire snapshot. Cache heartbeats do not refresh it.
        if matches!(frame, Frame::ReceiveTree { .. }) {
            self.bounds.received(self.clock.now())?;
        }
        Ok(())
    }
    fn receive(&mut self) -> io::Result<Option<Frame>> {
        loop {
            self.check()?;
            // Read the four-byte length header and reject lengths above 1 MiB
            // before allocating space for the payload. Read only that frame's
            // bytes; receiving part of a frame does not extend the reply deadline,
            // so a guest cannot keep the host waiting by trickling out bytes.
            let wanted = if self.input.len() < 4 {
                4
            } else {
                let len = u32::from_be_bytes(self.input[..4].try_into().unwrap()) as usize;
                if len == 0 || len > motor_winagent::MAX_FRAME_BYTES {
                    return Err(invalid("frame length must be between 1 byte and 1 MiB"));
                }
                len + 4
            };
            if self.input.len() == wanted && wanted > 4 {
                let frame = motor_winagent::read_frame(&mut io::Cursor::new(&self.input))?.unwrap();
                self.protocol.accept(Peer::Agent, &frame)?;
                if !matches!(
                    frame,
                    Frame::CacheProgress { .. } | Frame::CacheFailed { .. }
                ) {
                    self.bounds.received(self.clock.now())?;
                }
                self.input.clear();
                return Ok(Some(frame));
            }
            let mut buffer = [0; 16384];
            let count = (wanted - self.input.len()).min(buffer.len());
            match self.stream.read(&mut buffer[..count]) {
                Ok(0) => {
                    return Err(super::vm::path_error(
                        "read agent socket",
                        &self.agent_path,
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "agent closed before dismount",
                        ),
                    ))
                }
                Ok(n) => self.input.extend_from_slice(&buffer[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    return Err(super::vm::path_error(
                        "read agent socket",
                        &self.agent_path,
                        e,
                    ))
                }
            }
        }
    }
    fn cache_diagnostic(&mut self, frame: Frame) -> io::Result<()> {
        match frame {
            Frame::CacheProgress { step, elapsed_ms } => {
                tracing::info!(?step, elapsed_ms, "Windows guest cache mount progress");
                Ok(())
            }
            Frame::CacheMounted { timings } => {
                self.pending_cache = Some(timings);
                Ok(())
            }
            Frame::CacheFailed { failure }
                if failure.step == motor_winagent::cache_steps::CacheStep::VolumeAcl
                    && failure.message == "VolumeAcl: cache_grant_missing" =>
            {
                Err(io::Error::other(CacheGrantMissing))
            }
            Frame::CacheFailed { failure } => Err(invalid(failure.to_string())),
            _ => Err(invalid("unexpected agent frame during tree upload")),
        }
    }
    fn cancel_if_requested(&mut self) -> io::Result<()> {
        if !self.cancelled
            && self.control.cancel.load(Ordering::Acquire) == 1
            && matches!(
                self.protocol.state(),
                motor_winagent::State::AwaitStarted | motor_winagent::State::Running
            )
        {
            self.send(&Frame::Cancel {})?;
            self.cancelled = true;
        }
        Ok(())
    }
    fn forward_output(
        &mut self,
        tx: &mpsc::SyncSender<Vec<u8>>,
        mut bytes: Vec<u8>,
    ) -> io::Result<()> {
        // Output is forwarded only in Running, which has no guest deadline.
        // Keep the frame until storage catches up, without reading more socket
        // data. Collect's inactivity deadline starts after the exit is read.
        loop {
            self.check()?;
            self.cancel_if_requested()?;
            match tx.try_send(bytes) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(pending)) => {
                    bytes = pending;
                    #[cfg(test)]
                    self.control.output_blocked.store(true, Ordering::Release);
                    self.idle()?;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(invalid("Windows output consumer disconnected"));
                }
            }
        }
    }
    fn reply(&mut self, vm: &mut super::vm::Resources) -> io::Result<Frame> {
        loop {
            if let Some(timings) = self.pending_cache.take() {
                tracing::info!(job_id = %vm.id, ?timings, "Windows guest cache mount timings");
                #[cfg(not(windows))]
                vm.record_cache_timings(timings);
            }
            self.cancel_if_requested()?;
            match self.receive() {
                Ok(Some(Frame::CacheMounted { timings })) => {
                    self.pending_cache = Some(timings);
                    continue;
                }
                Ok(Some(frame @ (Frame::CacheProgress { .. } | Frame::CacheFailed { .. }))) => {
                    self.cache_diagnostic(frame)?;
                    continue;
                }
                Ok(Some(frame)) => return Ok(frame),
                Ok(None) => {}
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    return Err(match vm.child.try_wait()? {
                        Some(status) => unit_exit(status),
                        None => error,
                    });
                }
                Err(error) => return Err(error),
            }
            if let Some(status) = vm.child.try_wait()? {
                // The unit can write its final reply and exit after the read
                // returned WouldBlock. Its socket still holds those bytes even
                // after the chardev closes, so drain a complete frame before
                // treating the exit as a missing reply.
                return match self.receive() {
                    Ok(Some(frame)) => Ok(frame),
                    Ok(None) => Err(unit_exit(status)),
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                        Err(unit_exit(status))
                    }
                    Err(error) => Err(error),
                };
            }
            self.idle()?;
        }
    }
}
fn unit_exit(status: std::process::ExitStatus) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, UnitExit(status))
}

#[derive(Debug)]
struct UnitExit(std::process::ExitStatus);
impl std::fmt::Display for UnitExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Windows VM unit exited before agent reply: {}", self.0)
    }
}
impl std::error::Error for UnitExit {}

#[derive(Debug)]
struct CacheGrantMissing;
impl std::fmt::Display for CacheGrantMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cache_grant_missing")
    }
}
impl std::error::Error for CacheGrantMissing {}

pub(super) fn materialize(config: &Config, trees: &Trees, setup: &Setup) -> io::Result<Prepared> {
    let control = config
        .windows_runtime
        .jobs
        .lock()
        .unwrap()
        .entry(setup.id)
        .or_default()
        .clone();
    let registration = Registration {
        runtime: config.windows_runtime.clone(),
        id: setup.id,
    };
    let mut retried = false;
    let mut handle = loop {
        match materialize_attempt(config, trees, setup, control.clone()) {
            Ok(handle) => break handle,
            Err(error)
                if !retried
                    && error.get_ref().is_some_and(|e| e.is::<CacheGrantMissing>())
                    && control.cancel.load(Ordering::Acquire) == 0 =>
            {
                // The failed attempt has joined and discarded its cache before
                // returning this error. No execution gate has been opened.
                let cache = config.windows.as_ref().unwrap().caches();
                tracing::warn!(job_id = %setup.id, workspace_hash = %cache.key(crate::caller_path::request(&setup.request).caller_workspace_key.text()),
                    "cache_grant_missing: discarded Windows cache; retrying once with a fresh disk");
                control.abandoned.store(false, Ordering::Release);
                control.done.store(false, Ordering::Release);
                retried = true;
            }
            Err(error) => return Err(error),
        }
    };
    handle._registration = Some(registration);
    Ok(Prepared {
        host_cwd: crate::caller_path::run(&setup.request)
            .host_cwd
            .as_path()
            .to_path_buf(),
        target: PathBuf::from(
            crate::caller_path::request(&setup.request)
                .caller_workspace_key
                .text(),
        )
        .join("target"),
        wrapper: None,
        sandbox: None,
        vm: Some(Mutex::new(Some(Box::new(handle)))),
    })
}

fn job_command(
    instance: &str,
    trees: &Trees,
    request: &motor_protocol::Run,
) -> motor_winagent::Command {
    let mut env = request
        .env
        .iter()
        .filter(|(key, _)| crate::workspace::caller_job_env_allowed(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    // The instance identifies the host, not the identically named guest image.
    // Set it after caller overrides so jobs cannot report a spoofed runner name.
    env.insert("MOTOR_RUNNER_INSTANCE".into(), instance.into());
    if let Some(clean) = trees.job_source(request).clean {
        env.insert(crate::workspace::SOURCE_CLEAN_ENV.into(), clean.into());
    }
    crate::workspace::request_pipestatus(&request.command, &mut env);
    motor_winagent::Command {
        command: request.command.clone(),
        cwd: crate::caller_path::run(request).caller_cwd.text().clone(),
        workspace: crate::caller_path::request(request)
            .caller_workspace_key
            .text()
            .clone(),
        source_commit: request.snapshot_commit.clone(),
        env,
    }
}

fn materialize_attempt(
    config: &Config,
    trees: &Trees,
    setup: &Setup,
    control: Arc<Control>,
) -> io::Result<PreparedVm> {
    setup_control::check()?;
    if control.cancel.load(Ordering::Acquire) > 0 {
        return Err(invalid("Windows setup cancelled"));
    }
    let vm_config = config.windows.as_ref().expect("validated Windows config");
    let staging = vm_config
        .layout_root
        .join("staging")
        .join(setup.id.to_string());
    let mut resources = super::vm::Resources::prepare(
        config,
        staging.clone(),
        setup.id,
        crate::caller_path::request(&setup.request)
            .caller_workspace_key
            .text(),
    )
    .map_err(|error| super::vm::path_error("prepare job staging", &staging, error))?;
    let prepared_tree = super::prep::prepare(config, trees, setup, &resources.staging).map_err(|error| {
        if super::prep_error::is_reported(&error) || setup_control::is_stopped(&error) {
            error
        } else {
            #[cfg(windows)]
            tracing::error!(job_id = %setup.id, %error, "Windows materialization failed before guest start");
            super::vm::path_error("materialize job staging", &resources.staging, error)
        }
    })?;
    let tar = prepared_tree.path;
    let source_plan = prepared_tree.source_plan;
    let source_read_only = prepared_tree.source_read_only;
    resources.bun_lease = Some(prepared_tree.lease);
    setup_control::check()?;
    if control.cancel.load(Ordering::Acquire) > 0 {
        return Err(invalid("Windows setup cancelled"));
    }
    let nonce = fresh_hyperv_nonce();
    let clock = Clock::new(config);
    let agent_path = resources.agent_path();
    let unit_started_ms = clock.now();
    resources.boot(config, &nonce)?;
    let caches = vm_config.caches();
    let workspace = crate::caller_path::request(&setup.request)
        .caller_workspace_key
        .text();
    super::source_mtimes::commit(
        prepared_tree.mtimes,
        super::source_mtimes::Store::File(&caches.disk(workspace)),
        &caches.source_mtimes(workspace),
    )?;
    let thread_config = config.clone();
    let id = setup.id;
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    let (stdout_tx, stdout_rx) = mpsc::sync_channel(32);
    let (stderr_tx, stderr_rx) = mpsc::sync_channel(32);
    if !prepared_tree.warnings.is_empty() {
        // The channel is empty, so this neither blocks nor fails.
        let _ = stderr_tx.send(prepared_tree.warnings.into_bytes());
    }
    let command = job_command(&config.instance, trees, &setup.request);
    let return_request = setup.request.clone();
    let thread_control = control.clone();
    let thread = std::thread::spawn(move || {
        *thread_control.worker.lock().unwrap() = Some(std::thread::current());
        let mut exit_code = None;
        let mut transport = None;
        let result = (|| {
            let bounds = Bounds::new(unit_started_ms);
            #[cfg(not(windows))]
            let mut injected = resources.child.agent_stream();
            let stream = loop {
                if thread_control.abandoned.load(Ordering::Acquire)
                    || thread_control.cancel.load(Ordering::Acquire) > 0
                {
                    return Err(invalid("Windows setup withdrawn"));
                }
                bounds.check(clock.now())?;
                // Inspect the child first, so a VM that failed to start refuses
                // at once instead of waiting for a guest that never booted.
                if let Some(status) = resources.child.try_wait()? {
                    if !status.success() {
                        let vm_config = thread_config
                            .windows
                            .as_ref()
                            .expect("validated Windows config");
                        if let Some(error) = super::evidence::start_failure(
                            &vm_config.layout_root,
                            id,
                            vm_config.memory_mib,
                        ) {
                            return Err(error);
                        }
                    }
                    return Err(unit_exit(status));
                }
                #[cfg(not(windows))]
                match injected.take() {
                    Some(stream) => break stream,
                    None => std::thread::park_timeout(Duration::from_millis(5)),
                }
                #[cfg(windows)]
                match resources.connect_agent() {
                    Ok(stream) => break stream,
                    Err(error) => {
                        tracing::debug!(%error, "Hyper-V agent connect attempt");
                        std::thread::park_timeout(Duration::from_millis(
                            motor_winagent::transport::hvsock_retry_pause_ms(
                                error.raw_os_error().unwrap_or(0),
                            ),
                        ));
                    }
                }
            };
            stream.set_nonblocking(true).map_err(|error| {
                super::vm::path_error("set agent stream nonblocking", &agent_path, error)
            })?;
            let io = transport.insert(Transport {
                stream,
                agent_path: agent_path.clone(),
                input: Vec::new(),
                protocol: Protocol::new(nonce)?,
                bounds,
                clock,
                control: thread_control.clone(),
                cancelled: false,
                pending_cache: None,
                #[cfg(test)]
                phase_hook: thread_config.windows_phase.clone(),
                #[cfg(test)]
                blocked_write: None,
            });
            let _hello = io.reply(&mut resources)?;
            let unix_ms = u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(invalid)?
                    .as_millis(),
            )
            .map_err(invalid)?;
            io.send(&Frame::SyncClock { unix_ms })?;
            match io.reply(&mut resources)? {
                Frame::ClockSynchronized { correction_ms } => {
                    tracing::info!(
                        correction_ms,
                        unix_ms,
                        "Windows guest clock synchronized to host UTC"
                    );
                }
                Frame::ClockFailed { reason } => return Err(reason.into()),
                _ => return Err(invalid("expected guest clock synchronization")),
            }
            io.enter(Phase::Transfer)?;
            let mut tree = fs::File::open(&tar)
                .map_err(|error| super::vm::path_error("open transfer tree", &tar, error))?;
            let mut buffer = [0; 64 * 1024];
            loop {
                let n = tree
                    .read(&mut buffer)
                    .map_err(|error| super::vm::path_error("read transfer tree", &tar, error))?;
                if n == 0 {
                    break;
                }
                io.send(&Frame::ReceiveTree {
                    bytes: buffer[..n].to_vec(),
                })?;
            }
            io.send(&Frame::TreeEnd { command })?;
            if tar
                .parent()
                .is_some_and(|path| path.join("bun-seed/manifest.json").is_file())
            {
                io.enter(Phase::BunPreparation)?;
            }
            match io.reply(&mut resources)? {
                Frame::TreeReceived {} => (),
                Frame::BunPreparationFailed { refusal } => return Err(refusal.into()),
                _ => return Err(invalid("expected TreeReceived")),
            }
            let returning = !crate::caller_path::run(&return_request)
                .caller_return_paths
                .is_empty();
            if returning {
                io.send(&Frame::RequestReturns {
                    request: self::return_request(&return_request),
                })?;
            }
            // Bound each JSON frame independently; large snapshots span frames.
            let mut chunk = Vec::new();
            let mut bytes = 0;
            for file in &source_plan.files {
                let encoded = serde_json::to_vec(file)?.len() + 1;
                if bytes + encoded > motor_winagent::MAX_FRAME_BYTES / 2 && !chunk.is_empty() {
                    io.send(&Frame::SealSource {
                        files: std::mem::take(&mut chunk),
                    })?;
                    bytes = 0;
                }
                chunk.push(file.clone());
                bytes += encoded;
            }
            if !chunk.is_empty() {
                io.send(&Frame::SealSource { files: chunk })?;
            }
            let identity = source_plan.identity();
            let count = source_plan.count();
            io.send(&Frame::SealSourceEnd {
                identity: identity.clone(),
                count,
            })?;
            match io.reply(&mut resources)? {
                Frame::SourceSealed {
                    identity: acknowledged,
                    count: sealed,
                } if source_plan.matches(&acknowledged, sealed) => (),
                _ => return Err(invalid("missing or mismatched source seal acknowledgement")),
            }
            ready_tx
                .send(Ok(()))
                .map_err(|_| invalid("Windows setup owner disappeared"))?;
            // No transport activity is permitted to open the execution gate.
            while !thread_control.release.load(Ordering::Acquire) {
                if thread_control.abandoned.load(Ordering::Acquire)
                    || thread_control.cancel.load(Ordering::Acquire) > 0
                {
                    return Err(invalid("Windows execution not released"));
                }
                std::thread::park_timeout(Duration::from_millis(5));
            }
            io.enter(Phase::StartAcknowledgement)?;
            io.send(&Frame::Start {})?;
            let _started = io.reply(&mut resources)?;
            io.enter(Phase::Running)?;
            let code = loop {
                match io.reply(&mut resources)? {
                    Frame::Output { stream, bytes } => {
                        let tx = match stream {
                            Stream::Stdout => &stdout_tx,
                            Stream::Stderr => &stderr_tx,
                        };
                        if !bytes.is_empty() {
                            io.forward_output(tx, bytes)?;
                        }
                    }
                    Frame::Exit { code, pipestatus } => {
                        thread_control.command_ended.store(true, Ordering::Release);
                        *thread_control.pipestatus.lock().unwrap() =
                            pipestatus.and_then(motor_winagent::pipestatus::checked);
                        exit_code = Some(code);
                        break code;
                    }
                    _ => return Err(invalid("unexpected running frame")),
                }
            };
            io.enter(Phase::Collect)?;
            if returning {
                let job_directory = thread_config.state_dir().join("jobs").join(id.to_string());
                let mut collection =
                    crate::return_paths::StreamedCollection::new(&return_request, &job_directory)?;
                io.send(&Frame::CollectReturns {})?;
                loop {
                    match io.reply(&mut resources)? {
                        Frame::ReturnChunk { bytes } => collection.push(&bytes)?,
                        Frame::ReturnFileEnd { outcome } => collection.end_file(outcome)?,
                        Frame::ReturnEnd {} => break,
                        _ => return Err(invalid("unexpected requested-file frame")),
                    }
                }
                thread_config
                    .windows_runtime
                    .returns
                    .lock()
                    .unwrap()
                    .insert(id, collection.finish()?);
            } else {
                io.send(&Frame::Collect {})?;
                let mut collected = super::prep::LegacyCollection::new(&thread_config, id)?;
                let deleted = loop {
                    match io.reply(&mut resources)? {
                        Frame::Collected { bytes } => collected.write_all(&bytes)?,
                        Frame::CollectEnd { deleted } => break deleted,
                        _ => return Err(invalid("unexpected collect frame")),
                    }
                };
                collected.finish(&deleted)?;
            }
            io.enter(Phase::Dismount)?;
            io.send(&Frame::Dismount {})?;
            let _dismounted = io.reply(&mut resources)?;
            io.enter(Phase::UnitExit)?;
            loop {
                if let Some(status) = resources.child.try_wait()? {
                    if !status.success() {
                        return Err(invalid("Windows VM unit did not exit normally"));
                    }
                    break;
                }
                io.idle()?;
            }
            Ok(ExecutionOutcome::WindowsExit { code })
        })();
        // Close the socket before VM cleanup, keeping only the warning fields.
        let protocol_progress = transport.map(Transport::into_protocol_progress);
        let result = result.map_err(|error: io::Error| {
            // The monitor's exit status says nothing; its evidence has the reason.
            let layout_root = &thread_config.windows.as_ref().unwrap().layout_root;
            error
                .get_ref()
                .is_some_and(|e| e.is::<UnitExit>())
                .then(|| super::evidence::monitor_failure(layout_root, id))
                .flatten()
                .unwrap_or(error)
        });
        let finalized = if result.is_ok() {
            resources.finalize_known()
        } else {
            resources.finalize()
        };
        let result = match finalized {
            Ok(()) => result,
            Err(error) => {
                tracing::warn!(job_id = %id, %error, "Windows VM cleanup deferred to maintenance");
                Err(super::vm::path_error(
                    "finalize job staging",
                    &resources.staging,
                    error,
                ))
            }
        };
        let result = preserve_exit_after_cleanup(id, exit_code, result, protocol_progress);
        if let Err(error) = &result {
            let _ = ready_tx.try_send(Err(io::Error::new(error.kind(), error.to_string())));
        }
        drop(resources);
        drop(stdout_tx);
        drop(stderr_tx);
        thread_control.done.store(true, Ordering::Release);
        let _ = result_tx.send(result);
    });
    let mut handle = PreparedVm {
        _registration: None,
        control,
        output: Mutex::new(Some(backend::Output {
            stdout: reader(stdout_rx),
            stderr: reader(stderr_rx),
        })),
        completion: result_rx,
        thread: Mutex::new(Some(thread)),
        source_read_only: false,
    };
    let ready = ready_rx
        .recv()
        .unwrap_or_else(|_| Err(invalid("Windows setup I/O thread stopped")));
    if let Err(error) = ready {
        handle.reap();
        return Err(handle
            .completion
            .try_recv()
            .ok()
            .and_then(Result::err)
            .unwrap_or(error));
    }
    handle.source_read_only = source_read_only;
    Ok(handle)
}

fn preserve_exit_after_cleanup(
    id: Uuid,
    exit_code: Option<u32>,
    result: io::Result<ExecutionOutcome>,
    protocol_progress: Option<(State, usize)>,
) -> io::Result<ExecutionOutcome> {
    // Once received, the command status is independent of collection and teardown.
    match (exit_code, result) {
        (Some(code), Err(error)) => {
            tracing::warn!(
                job_id = %id,
                %error,
                code,
                protocol_state = protocol_progress.as_ref().map(|(state, _)| tracing::field::debug(state)),
                collected_bytes = protocol_progress.map(|(_, bytes)| bytes),
                "Windows post-exit cleanup failed; cache discarded or pending discard"
            );
            Ok(ExecutionOutcome::WindowsExit { code })
        }
        (_, result) => result,
    }
}

pub(super) fn return_request(request: &motor_protocol::Run) -> motor_winagent::returned::Request {
    let workspace = crate::caller_path::request(request)
        .caller_workspace_key
        .text();
    let paths = crate::caller_path::run(request)
        .caller_return_paths
        .iter()
        .map(|path| {
            // Invalid mappings stay invalid for collection, so they are not
            // opened and cannot exempt any selected source file either.
            path.strip_prefix(workspace)
                .and_then(|p| p.strip_prefix('/'))
                .unwrap_or(":")
                .to_owned()
        })
        .collect();
    motor_winagent::returned::Request {
        paths,
        max_bytes: request.return_max_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, os::fd::AsRawFd};

    #[test]
    fn windows_job_command_reports_source_cleanliness_without_caller_overrides() {
        crate::workspace::source_env_tests::assert_job_source_env(|trees, request| {
            job_command("windows", trees, request)
        });
    }

    #[test]
    fn hyperv_boot_nonce_matches_baked_guest_reader() {
        let nonce = fresh_hyperv_nonce();
        assert_eq!(nonce.len(), 32);
        assert_eq!(
            motor_winagent::transport::hyperv_nonce(&nonce).unwrap(),
            nonce
        );
        assert!(motor_winagent::transport::hyperv_nonce(&Uuid::now_v7().to_string()).is_err());
    }

    #[test]
    fn qualification_settle_requires_a_source_minimum_and_quiet_window() {
        assert!(!qualification_io_is_quiet(14_999, 14_999, true));
        assert!(!qualification_io_is_quiet(15_000, 4_999, true));
        assert!(!qualification_io_is_quiet(60_000, 60_000, false));
        assert!(qualification_io_is_quiet(15_000, 5_000, true));
    }

    #[test]
    fn windows_backend_cancel_during_prepare_waits_for_completion_then_aborts() {
        let runtime = Runtime::default();
        let id = Uuid::now_v7();
        let mut completed = false;
        let result = runtime.finish_prepare(id, || {
            runtime.abort_setup(id);
            // Model the remaining disk attachment and writing the VM's Notes
            // ownership label, which cleanup uses to identify an incomplete VM.
            completed = true;
            Ok(())
        });
        assert!(completed);
        assert_eq!(
            result.unwrap_err().to_string(),
            "Windows setup cancelled after Hyper-V Prepare"
        );
    }

    #[test]
    fn a_job_cancelled_before_its_setup_is_forgotten_once_it_is_terminal() {
        let runtime = Runtime::default();
        let (cancelled, running) = (Uuid::now_v7(), Uuid::now_v7());
        runtime.abort_setup(cancelled);
        let owner = runtime
            .jobs
            .lock()
            .unwrap()
            .entry(running)
            .or_default()
            .clone();
        // Until the job has ended, a setup that starts late must see the cancel.
        runtime.reconcile_terminal(&Default::default());
        assert!(runtime.setup_aborted(cancelled));
        runtime.reconcile_terminal(&[cancelled, running].into());
        assert_eq!(
            runtime.jobs.lock().unwrap().keys().collect::<Vec<_>>(),
            [&running]
        );
        assert!(owner.abandoned.load(Ordering::Acquire));
    }

    #[test]
    fn qualification_json_accepts_ps51_bom_and_names_bad_inputs() {
        for bytes in [
            b"{\"matched\":true}".as_slice(),
            b"\xef\xbb\xbf{\r\n\"matched\":true}",
        ] {
            assert_eq!(
                qualification_json(bytes, "job-disk-binding.json").unwrap()["matched"],
                true
            );
        }
        for bytes in [b"".as_slice(), b"\xef\xbb\xbf", b"not JSON"] {
            let error = qualification_json(bytes, "mounted-disk-identity.json").unwrap_err();
            assert!(error.to_string().contains("mounted-disk-identity.json"));
        }
    }

    #[test]
    fn qualification_disconnect_accepts_clean_eof_and_exact_terminal_reader_errors() {
        let prefix = "boot nonce=current\nio write done bytes=4 total=4\nio read start requested=196645\nio read done bytes=98322 total=98322\nio read start requested=98323\n";
        let eof = format!(
            "{prefix}io read done bytes=0 total=98322\nreader error: failed to fill whole buffer\n"
        );
        assert_eq!(
            qualification_disconnect_proof(&eof, "current", 98322),
            Some("clean-eof")
        );
        let observed = "boot nonce=current\nio read start requested=196645\nio read done bytes=98304 total=98304\nio read start requested=98341\nio read done bytes=18 total=98322\nio read start requested=98323\nreader error: connection aborted (os error 10053)\nio write start requested=4\nio write start requested=4\nservice result: Err(Os { code: 10054 })\n";
        assert_eq!(
            qualification_disconnect_proof(observed, "current", 98322),
            Some("reader-aborted-10053")
        );
        for (code, kind) in [
            (10053, "reader-aborted-10053"),
            (10054, "reader-reset-10054"),
        ] {
            let reset = format!("{prefix}reader error: socket ended (os error {code})\nio write start requested=4\nservice result: Err(Os {{ code: 10054 }})\n");
            assert_eq!(
                qualification_disconnect_proof(&reset, "current", 98322),
                Some(kind)
            );
        }
    }

    #[test]
    fn qualification_disconnect_rejects_wrong_counts_nonce_or_unobserved_read_end() {
        let prefix = "boot nonce=current\nio read start requested=196645\nio read done bytes=98322 total=98322\nio read start requested=98323\n";
        let good = format!("{prefix}reader error: ended (os error 10053)\n");
        assert!(qualification_disconnect_proof(&good, "old", 98322).is_none());
        assert!(qualification_disconnect_proof(&good, "current", 98321).is_none());
        assert!(qualification_disconnect_proof(&good, "current", 98323).is_none());
        assert!(qualification_disconnect_proof(
            &format!("{prefix}reader error: ended (os error 10060)\n"),
            "current",
            98322
        )
        .is_none());
        assert!(qualification_disconnect_proof(
            &format!("{prefix}service result: Err(Os {{ code: 10054 }})\n"),
            "current",
            98322
        )
        .is_none());
        let no_next = "boot nonce=current\nio read start requested=196645\nio read done bytes=98322 total=98322\nreader error: ended (os error 10053)\n";
        assert!(qualification_disconnect_proof(no_next, "current", 98322).is_none());
    }

    #[test]
    fn qualification_disconnect_rejects_partial_frame_processing_or_successful_reply() {
        let prefix = "boot nonce=current\nio read start requested=196645\nio read done bytes=98322 total=98322\nio read start requested=98323\n";
        for forbidden in [
            "reader frame ReceiveTree bytes=65536",
            "staging ReceiveTree bytes=65536",
            "staging TreeReceived sent",
            "io write done bytes=4 total=278",
        ] {
            let bad = format!("{prefix}{forbidden}\nreader error: ended (os error 10053)\n");
            assert!(
                qualification_disconnect_proof(&bad, "current", 98322).is_none(),
                "{forbidden}"
            );
            let after = format!("{prefix}reader error: ended (os error 10053)\n{forbidden}\n");
            assert!(
                qualification_disconnect_proof(&after, "current", 98322).is_none(),
                "post-terminal {forbidden}"
            );
        }
        let extra_read = format!("{prefix}reader error: ended (os error 10053)\nio read start requested=1\nio read done bytes=1 total=98323\n");
        assert!(qualification_disconnect_proof(&extra_read, "current", 98322).is_none());
    }

    const DISCONNECT_NONCE: &str = "01a276a7f7f070478706bf7b2a115bf3";
    const DISCONNECT_READER_END: &str = r#"1797290668242 elapsed_ms=1880 reader ended: read_total=98322 write_total=76 frame_handed_off=false terminal=clean-eof; read error: Error { kind: UnexpectedEof, message: "failed to fill whole buffer" }"#;
    const DISCONNECT_SESSION_END: &str = r#"1797290668244 elapsed_ms=1882 session ended: read_total=98322 write_total=76 frame_handed_off=false; Err(Error { kind: UnexpectedEof, message: "failed to fill whole buffer" })"#;

    fn disconnect_log(reader_end: &str, session_end: &str) -> String {
        format!(
            "1797290666390 elapsed_ms=27 service starting\n\
             1797290666397 elapsed_ms=34 boot nonce={DISCONNECT_NONCE}\n\
             1797290666399 elapsed_ms=36 hvsock listening vm_id=00000000000000000000000000000000 service_id=92c268b0cddd40a4a664f32e50ad35ea\n\
             1797290666400 elapsed_ms=37 hvsock accepted peer vm_id=a42e7cdad03f480c9cc2a4de20abb878 listen=Wildcard\n\
             {reader_end}\n{session_end}\n"
        )
    }

    #[test]
    fn qualification_disconnect_accepts_durable_reader_end() {
        let log = disconnect_log(DISCONNECT_READER_END, DISCONNECT_SESSION_END);
        assert_eq!(
            qualification_disconnect_proof(&log, DISCONNECT_NONCE, 98322),
            Some("clean-eof")
        );
    }

    #[test]
    fn qualification_disconnect_accepts_reader_abort_and_reset_milestones() {
        for (code, terminal) in [
            (10053, "reader-aborted-10053"),
            (10054, "reader-reset-10054"),
        ] {
            let reader_end = format!(
                "1797290668242 elapsed_ms=1880 reader ended: read_total=98322 write_total=76 frame_handed_off=false terminal={terminal}; read error: Os {{ code: {code} }}"
            );
            let log = disconnect_log(&reader_end, "");
            assert_eq!(
                qualification_disconnect_proof(&log, DISCONNECT_NONCE, 98322),
                Some(terminal)
            );
        }
    }

    #[test]
    fn qualification_disconnect_rejects_missing_or_inconsistent_milestones() {
        for reader_end in [
            r#"1797290668242 elapsed_ms=1880 reader ended: read error: Error { kind: UnexpectedEof, message: "failed to fill whole buffer" }"#.into(),
            DISCONNECT_READER_END.replace("read_total=98322", "read_total=98321"),
            DISCONNECT_READER_END.replace("read_total=98322", "read_total=98323"),
            DISCONNECT_READER_END.replace("write_total=76", "write_total=77"),
            DISCONNECT_READER_END.replace("frame_handed_off=false", "frame_handed_off=true"),
            DISCONNECT_READER_END.replace("terminal=clean-eof", "terminal=other"),
            format!("{DISCONNECT_READER_END}\n{DISCONNECT_READER_END}"),
            format!("boot nonce=other\n{DISCONNECT_READER_END}"),
            format!("boot nonce={DISCONNECT_NONCE}\n{DISCONNECT_READER_END}"),
        ] {
            let log = disconnect_log(&reader_end, DISCONNECT_SESSION_END);
            assert!(
                qualification_disconnect_proof(&log, DISCONNECT_NONCE, 98322).is_none(),
                "{reader_end}"
            );
        }
        for later_evidence in [
            "reader frame ReceiveTree bytes=65536",
            "staging archive opened",
            "io write done bytes=1 total=77",
            "io read failed: extra read; read_total=98323 write_total=76",
            &DISCONNECT_SESSION_END.replace("frame_handed_off=false", "frame_handed_off=true"),
            &DISCONNECT_SESSION_END.replace("write_total=76", "write_total=77"),
        ] {
            let log = disconnect_log(DISCONNECT_READER_END, later_evidence);
            assert!(
                qualification_disconnect_proof(&log, DISCONNECT_NONCE, 98322).is_none(),
                "{later_evidence}"
            );
        }
    }

    fn running_transport(stream: UnixStream, control: Arc<Control>) -> Transport {
        let mut protocol = Protocol::new("nonce").unwrap();
        for (peer, frame) in [
            (
                Peer::Agent,
                Frame::Hello {
                    version: motor_winagent::PROTOCOL_VERSION,
                    nonce: "nonce".into(),
                },
            ),
            (
                Peer::Host,
                Frame::SyncClock {
                    unix_ms: 1_800_000_000_000,
                },
            ),
            (Peer::Agent, Frame::ClockSynchronized { correction_ms: 0 }),
            (
                Peer::Host,
                Frame::TreeEnd {
                    command: motor_winagent::Command {
                        command: "true".into(),
                        cwd: "/w".into(),
                        workspace: "/w".into(),
                        source_commit: "abc".into(),
                        env: BTreeMap::new(),
                    },
                },
            ),
            (Peer::Agent, Frame::TreeReceived {}),
            (
                Peer::Host,
                Frame::SealSourceEnd {
                    identity: motor_winagent::source_seal::Plan::default().identity(),
                    count: 0,
                },
            ),
            (
                Peer::Agent,
                Frame::SourceSealed {
                    identity: motor_winagent::source_seal::Plan::default().identity(),
                    count: 0,
                },
            ),
            (Peer::Host, Frame::Start {}),
            (Peer::Agent, Frame::Started {}),
        ] {
            protocol.accept(peer, &frame).unwrap();
        }
        let mut bounds = Bounds::new(0);
        bounds.enter(Phase::Running, 0).unwrap();
        Transport {
            stream,
            agent_path: PathBuf::from("<backpressured output stream>"),
            input: Vec::new(),
            protocol,
            bounds,
            clock: Clock {
                origin: Instant::now(),
                fake: Some(Arc::new(|| 600_000)),
            },
            control,
            cancelled: false,
            pending_cache: None,
            phase_hook: None,
            blocked_write: None,
        }
    }

    #[test]
    fn windows_post_exit_eof_logs_collecting_and_received_bytes() {
        assert_post_exit_eof_warning(false, "Collecting");
    }

    #[test]
    fn windows_post_exit_eof_logs_await_dismounted() {
        assert_post_exit_eof_warning(true, "AwaitDismounted");
    }

    fn assert_post_exit_eof_warning(dismount: bool, expected_state: &str) {
        #[derive(Clone, Default)]
        struct LogBytes(Arc<Mutex<Vec<u8>>>);
        impl Write for LogBytes {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (stream, mut peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut transport = running_transport(stream, Arc::new(Control::default()));
        let code = 0xc000_0005;
        motor_winagent::write_frame(
            &mut peer,
            &Frame::Exit {
                code,
                pipestatus: None,
            },
        )
        .unwrap();
        let Some(Frame::Exit {
            code: exit_code, ..
        }) = transport.receive().unwrap()
        else {
            panic!("expected command exit");
        };
        transport.enter(Phase::Collect).unwrap();
        transport.send(&Frame::Collect {}).unwrap();
        for bytes in [vec![1; 3], vec![2; 5]] {
            let chunk = Frame::Collected { bytes };
            motor_winagent::write_frame(&mut peer, &chunk).unwrap();
            assert_eq!(transport.receive().unwrap(), Some(chunk));
        }
        if dismount {
            let end = Frame::CollectEnd { deleted: vec![] };
            motor_winagent::write_frame(&mut peer, &end).unwrap();
            assert_eq!(transport.receive().unwrap(), Some(end));
            transport.enter(Phase::Dismount).unwrap();
            transport.send(&Frame::Dismount {}).unwrap();
        }
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let error = transport.receive().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        let progress = transport.into_protocol_progress();

        let bytes = LogBytes::default();
        let outcome = tracing::subscriber::with_default(
            motor_protocol::logging::LineSubscriber::new("[runner]", bytes.clone()),
            || {
                preserve_exit_after_cleanup(
                    Uuid::nil(),
                    Some(exit_code),
                    Err(error),
                    Some(progress),
                )
            },
        )
        .unwrap();
        assert!(
            matches!(outcome, ExecutionOutcome::WindowsExit { code: actual } if actual == code)
        );
        let log = String::from_utf8(bytes.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("Windows post-exit cleanup failed"), "{log}");
        assert!(log.contains("agent closed before dismount"), "{log}");
        assert!(log.contains(&format!("code={code}")), "{log}");
        assert!(
            log.split_whitespace()
                .any(|field| field.strip_prefix("protocol_state=") == Some(expected_state)),
            "{log}"
        );
        assert!(
            log.split_whitespace()
                .any(|field| field == "collected_bytes=8"),
            "{log}"
        );
    }

    #[test]
    fn windows_backend_output_backpressure_wakes_for_cancel_and_abandon() {
        for abandon in [false, true] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            stream.set_nonblocking(true).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let control = Arc::new(Control::default());
            let mut transport = running_transport(stream, control.clone());
            let (tx, _unread) = mpsc::sync_channel(1);
            tx.send(vec![1]).unwrap();
            let (done, result) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                *transport.control.worker.lock().unwrap() = Some(std::thread::current());
                done.send(transport.forward_output(&tx, vec![2])).unwrap();
            });
            let began = Instant::now();
            while !control.output_blocked.load(Ordering::Acquire) {
                assert!(began.elapsed() < Duration::from_secs(1));
                std::thread::yield_now();
            }
            if abandon {
                control.abandon();
            } else {
                control.cancel.store(1, Ordering::Release);
                control.wake();
                assert_eq!(
                    motor_winagent::read_frame(&mut peer).unwrap(),
                    Some(Frame::Cancel {})
                );
                assert!(result.try_recv().is_err(), "soft cancel discarded output");
                control.cancel.store(2, Ordering::Release);
                control.wake();
            }
            let error = result
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap_err();
            worker.join().unwrap();
            assert!(error.to_string().contains("cancellation or owner drop"));
        }
    }

    #[test]
    fn windows_backend_output_backpressure_retains_pending_frame_after_soft_cancel() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let control = Arc::new(Control::default());
        control.cancel.store(1, Ordering::Release);
        let mut transport = running_transport(stream, control);
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(vec![1]).unwrap();
        let worker = std::thread::spawn(move || transport.forward_output(&tx, vec![2]));
        assert_eq!(
            motor_winagent::read_frame(&mut peer).unwrap(),
            Some(Frame::Cancel {})
        );
        assert_eq!(rx.recv().unwrap(), [1]);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), [2]);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn windows_backend_cache_failure_interrupts_a_blocked_tree_upload() {
        use motor_winagent::cache_steps::{CacheFailure, CacheStep};
        let (mut stream, mut peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let size = 4096i32;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&size as *const i32).cast(),
                    std::mem::size_of_val(&size) as _,
                )
            },
            0
        );
        while stream.write(&[0; 4096]).is_ok() {}
        while stream.write(&[0]).is_ok() {}
        motor_winagent::write_frame(
            &mut peer,
            &Frame::CacheFailed {
                failure: CacheFailure {
                    step: CacheStep::DiskLayout,
                    elapsed_ms: 12,
                    message: "DiskLayout: device not ready (os error 21)".into(),
                    completed: vec![],
                },
            },
        )
        .unwrap();
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let now = clock.clone();
        let mut protocol = Protocol::new("nonce").unwrap();
        protocol
            .accept(
                Peer::Agent,
                &Frame::Hello {
                    version: motor_winagent::PROTOCOL_VERSION,
                    nonce: "nonce".into(),
                },
            )
            .unwrap();
        protocol
            .accept(
                Peer::Host,
                &Frame::SyncClock {
                    unix_ms: 1_800_000_000_000,
                },
            )
            .unwrap();
        protocol
            .accept(Peer::Agent, &Frame::ClockSynchronized { correction_ms: 0 })
            .unwrap();
        let mut transport = Transport {
            stream,
            agent_path: PathBuf::from("<cache diagnostic stream>"),
            input: Vec::new(),
            protocol,
            bounds: Bounds::new(0),
            clock: Clock {
                origin: Instant::now(),
                fake: Some(Arc::new(move || now.load(Ordering::SeqCst))),
            },
            control: Arc::new(Control::default()),
            cancelled: false,
            pending_cache: None,
            phase_hook: None,
            blocked_write: None,
        };
        transport.enter(Phase::Transfer).unwrap();
        let (tx, rx) = mpsc::channel();
        let sender = std::thread::spawn(move || {
            tx.send(transport.send(&Frame::ReceiveTree { bytes: vec![1] }))
                .unwrap();
        });
        let result = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(value) => value,
            Err(_) => {
                clock.store(60_000, Ordering::SeqCst);
                rx.recv_timeout(Duration::from_secs(1)).unwrap()
            }
        };
        sender.join().unwrap();
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("DiskLayout") && error.contains("device not ready"),
            "{error}"
        );
        assert!(!error.contains("deadline exceeded"), "{error}");
    }

    #[test]
    fn windows_backend_upload_progress_refreshes_only_the_inactivity_deadline() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let now = clock.clone();
        let mut protocol = Protocol::new("nonce").unwrap();
        protocol
            .accept(
                Peer::Agent,
                &Frame::Hello {
                    version: motor_winagent::PROTOCOL_VERSION,
                    nonce: "nonce".into(),
                },
            )
            .unwrap();
        protocol
            .accept(
                Peer::Host,
                &Frame::SyncClock {
                    unix_ms: 1_800_000_000_000,
                },
            )
            .unwrap();
        protocol
            .accept(Peer::Agent, &Frame::ClockSynchronized { correction_ms: 0 })
            .unwrap();
        let mut transport = Transport {
            stream,
            agent_path: PathBuf::from("<active upload stream>"),
            input: Vec::new(),
            protocol,
            bounds: Bounds::new(0),
            clock: Clock {
                origin: Instant::now(),
                fake: Some(Arc::new(move || now.load(Ordering::SeqCst))),
            },
            control: Arc::new(Control::default()),
            cancelled: false,
            pending_cache: None,
            phase_hook: None,
            blocked_write: None,
        };
        transport.enter(Phase::Transfer).unwrap();
        // Small, synchronously drained frames separate protocol time from socket
        // throughput and make every completed send's deadline refresh observable.
        for chunk in 1..=4 {
            clock.store(
                chunk * motor_winagent::REPLY_TIMEOUT_MS / 2,
                Ordering::SeqCst,
            );
            let frame = Frame::ReceiveTree { bytes: vec![42] };
            transport.send(&frame).unwrap();
            assert_eq!(motor_winagent::read_frame(&mut peer).unwrap(), Some(frame));
        }
        assert!(clock.load(Ordering::SeqCst) > motor_winagent::REPLY_TIMEOUT_MS);
        clock.fetch_add(motor_winagent::REPLY_TIMEOUT_MS, Ordering::SeqCst);
        assert_eq!(
            transport
                .send(&Frame::ReceiveTree { bytes: vec![42] })
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn windows_backend_cache_heartbeat_does_not_extend_transfer_deadline() {
        use motor_winagent::cache_steps::CacheStep;
        let (stream, mut peer) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let now = clock.clone();
        let mut protocol = Protocol::new("nonce").unwrap();
        protocol
            .accept(
                Peer::Agent,
                &Frame::Hello {
                    version: motor_winagent::PROTOCOL_VERSION,
                    nonce: "nonce".into(),
                },
            )
            .unwrap();
        protocol
            .accept(
                Peer::Host,
                &Frame::SyncClock {
                    unix_ms: 1_800_000_000_000,
                },
            )
            .unwrap();
        protocol
            .accept(Peer::Agent, &Frame::ClockSynchronized { correction_ms: 0 })
            .unwrap();
        let mut transport = Transport {
            stream,
            agent_path: PathBuf::from("<cache heartbeat stream>"),
            input: Vec::new(),
            protocol,
            bounds: Bounds::new(0),
            clock: Clock {
                origin: Instant::now(),
                fake: Some(Arc::new(move || now.load(Ordering::SeqCst))),
            },
            control: Arc::new(Control::default()),
            cancelled: false,
            pending_cache: None,
            phase_hook: None,
            blocked_write: None,
        };
        transport.enter(Phase::Transfer).unwrap();
        clock.store(59_000, Ordering::SeqCst);
        motor_winagent::write_frame(
            &mut peer,
            &Frame::CacheProgress {
                step: CacheStep::DiskLayout,
                elapsed_ms: 1_000,
            },
        )
        .unwrap();
        assert!(matches!(
            transport.receive().unwrap(),
            Some(Frame::CacheProgress { .. })
        ));
        clock.store(60_000, Ordering::SeqCst);
        assert_eq!(
            transport.receive().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn windows_backend_blocked_start_writes_observe_deadline_and_hard_cancel() {
        for cancel in [false, true] {
            let (mut stream, _unread_peer) = UnixStream::pair().unwrap();
            stream.set_nonblocking(true).unwrap();
            let size = 4096i32;
            assert_eq!(
                unsafe {
                    libc::setsockopt(
                        stream.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_SNDBUF,
                        (&size as *const i32).cast(),
                        std::mem::size_of_val(&size) as _,
                    )
                },
                0
            );
            loop {
                match stream.write(&[0; 4096]) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("fill send buffer: {e}"),
                }
            }
            while stream.write(&[0]).is_ok() {}
            let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let now = clock.clone();
            let control = Arc::new(Control::default());
            let mut protocol = Protocol::new("nonce").unwrap();
            protocol
                .accept(
                    Peer::Agent,
                    &Frame::Hello {
                        version: motor_winagent::PROTOCOL_VERSION,
                        nonce: "nonce".into(),
                    },
                )
                .unwrap();
            protocol
                .accept(
                    Peer::Host,
                    &Frame::SyncClock {
                        unix_ms: 1_800_000_000_000,
                    },
                )
                .unwrap();
            protocol
                .accept(Peer::Agent, &Frame::ClockSynchronized { correction_ms: 0 })
                .unwrap();
            protocol
                .accept(
                    Peer::Host,
                    &Frame::TreeEnd {
                        command: motor_winagent::Command {
                            command: "true".into(),
                            cwd: "/w".into(),
                            workspace: "/w".into(),
                            source_commit: "abc".into(),
                            env: BTreeMap::new(),
                        },
                    },
                )
                .unwrap();
            protocol
                .accept(Peer::Agent, &Frame::TreeReceived {})
                .unwrap();
            let identity = motor_winagent::source_seal::Plan::default().identity();
            protocol
                .accept(
                    Peer::Host,
                    &Frame::SealSourceEnd {
                        identity: identity.clone(),
                        count: 0,
                    },
                )
                .unwrap();
            protocol
                .accept(Peer::Agent, &Frame::SourceSealed { identity, count: 0 })
                .unwrap();
            let blocked = Arc::new(AtomicBool::new(false));
            let mut transport = Transport {
                stream,
                agent_path: PathBuf::from("<injected agent stream>"),
                input: Vec::new(),
                protocol,
                bounds: Bounds::new(0),
                clock: Clock {
                    origin: Instant::now(),
                    fake: Some(Arc::new(move || now.load(Ordering::SeqCst))),
                },
                control: control.clone(),
                cancelled: false,
                pending_cache: None,
                phase_hook: None,
                blocked_write: Some(blocked.clone()),
            };
            transport.enter(Phase::StartAcknowledgement).unwrap();
            let sender = std::thread::spawn(move || transport.send(&Frame::Start {}));
            let start = Instant::now();
            while !blocked.load(Ordering::Acquire) {
                assert!(start.elapsed() < Duration::from_secs(1));
                std::thread::yield_now();
            }
            if cancel {
                control.cancel.store(2, Ordering::Release);
            } else {
                clock.store(60_000, Ordering::SeqCst);
            }
            let error = sender.join().unwrap().unwrap_err();
            assert!(start.elapsed() < Duration::from_secs(1));
            if cancel {
                assert!(error.to_string().contains("cancellation"));
            } else {
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            }
        }
    }
}
