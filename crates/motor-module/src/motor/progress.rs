use motor_protocol::{
    Progress, ProgressPhase, ProgressWaitingOn, QueueStatus, SetupProgress, StreamRecord, Uuid,
};
use std::{
    future::Future,
    io,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

pub(crate) const UPDATE_INTERVAL: Duration = Duration::from_secs(10);
const PLACEMENT_DETAIL_MAX_BYTES: usize = 120;
/// A long preparation step says that it still runs, but not more often.
const PREPARE_REPEAT: Duration = Duration::from_secs(60);

/// The phase of a job that has its machine and whose checkout is being
/// prepared there. The shared types don't name this phase yet, so it travels
/// under its future name. Its detail is the step alone.
pub(crate) fn prepare_phase() -> ProgressPhase {
    ProgressPhase::Unknown("prepare".into())
}

#[derive(Clone)]
struct Phase {
    checkout_copy: Option<u8>,
    detail: Option<String>,
    kind: ProgressPhase,
    started: Instant,
    upload: Option<UploadCount>,
}

#[derive(Clone)]
struct UploadCount {
    sent: Arc<AtomicU64>,
    total: u64,
}

pub(super) struct Upload<'a> {
    reporter: &'a Reporter,
    sent: Arc<AtomicU64>,
}

impl Upload<'_> {
    pub(super) fn advance(&self, bytes: u64) {
        self.sent.fetch_add(bytes, Ordering::Relaxed);
    }
}

impl Drop for Upload<'_> {
    fn drop(&mut self) {
        // An interrupted upload must stop reporting just like a finished one.
        self.reporter.clear();
    }
}

/// What a queued job is waiting on, as the caller sees it in `queue_wait`
/// progress. Two observations that map to the same value are one wait.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueueWait {
    pub(crate) waiting_on: Option<ProgressWaitingOn>,
    pub(crate) blocker_job_id: Option<Uuid>,
    /// The runner's live count of jobs it will start first, when it reports
    /// one. A change is a new wait, so the caller sees the place move.
    pub(crate) jobs_ahead: Option<u32>,
}

impl QueueWait {
    /// Maps a runner or host queue status onto the caller's wait reasons.
    /// Only a job still queued is waiting; upload and running states are not
    /// queue waits and return `None`.
    pub(crate) fn from_status(status: &QueueStatus) -> Option<Self> {
        if status.state != "queued" {
            return None;
        }
        Some(Self {
            waiting_on: status.waiting_on.as_deref().and_then(waiting_on),
            // The runner and the per-job host name a blocker only from the
            // waiting job's own account, never another account's job, so it
            // can be passed on as is.
            blocker_job_id: status.blocker.as_ref().map(|blocker| blocker.job_id),
            jobs_ahead: status.jobs_ahead,
        })
    }
}

/// Maps a runner or host `waiting_on` label onto the caller's wait reason.
/// Labels with no matching reason, such as workspace setup or a queued
/// workspace job, report no reason rather than a guessed one.
pub(crate) fn waiting_on(label: &str) -> Option<ProgressWaitingOn> {
    match label {
        "workspace owner" => Some(ProgressWaitingOn::Checkout),
        "sibling user of this checkout" | "sibling checkout owner" => {
            Some(ProgressWaitingOn::SiblingCheckout)
        }
        "permits"
        | "gate job ahead"
        | "cache fill ahead needs more free permits"
        | "older job ahead needs more free permits"
        | "demand exceeds capacity" => Some(ProgressWaitingOn::Capacity),
        // The runner appends the byte counts to this label.
        label if label.starts_with("returned bytes budget") => Some(ProgressWaitingOn::Capacity),
        "memory" => Some(ProgressWaitingOn::Memory),
        "checkout disk" => Some(ProgressWaitingOn::CheckoutDisk),
        _ => None,
    }
}

/// Lives only on the original submission stream, never in durable job state.
#[derive(Clone)]
pub(crate) struct Reporter {
    phase: watch::Sender<Option<Phase>>,
    queue: watch::Sender<QueueState>,
    hosted_lease_wait: watch::Sender<Option<String>>,
    hosted_lease_wait_target: &'static str,
    /// The advice to run `ck motor first`, set at most once per job.
    first_offer: watch::Sender<Option<String>>,
    /// When the first part of a returned file arrived.
    returning_since: watch::Sender<Option<u64>>,
    enabled: bool,
    vcpus: u32,
    memory_mib: Option<u64>,
    job_id: Option<motor_protocol::Uuid>,
    /// When the job's inputs were copied; every record made afterwards says so.
    inputs_captured_at_ms: watch::Sender<Option<u64>>,
}

/// What the heartbeats have said about the queue so far.
#[derive(Clone, PartialEq)]
enum QueueState {
    /// No queue status has arrived.
    Unreported,
    Waiting(QueueWait),
    /// The runner took the job from the queue and prepares its checkout.
    Preparing {
        step: String,
        began: Instant,
    },
    /// The job started; later heartbeats are not queue waits.
    Started,
}

impl Reporter {
    /// A part of a returned file arrived, so the command has ended.
    pub(super) fn file_part_arrived(&self) {
        self.returning_since.send_if_modified(|since| {
            let first = since.is_none();
            since.get_or_insert_with(crate::storage::now_ms);
            first
        });
    }

    pub(super) fn returning_since(&self) -> Option<u64> {
        *self.returning_since.borrow()
    }

    pub(crate) fn new(enabled: bool, vcpus: u32) -> Self {
        let (phase, _) = watch::channel(None);
        let (queue, _) = watch::channel(QueueState::Unreported);
        Self {
            phase,
            queue,
            hosted_lease_wait: watch::Sender::new(None),
            hosted_lease_wait_target: crate::hosted::LEASE_WAIT_LABEL,
            first_offer: watch::Sender::new(None),
            returning_since: watch::Sender::new(None),
            enabled,
            vcpus,
            memory_mib: None,
            job_id: None,
            inputs_captured_at_ms: watch::Sender::new(None),
        }
    }

    /// The job's stated memory, named in the placement wait because memory
    /// often limits placement more than vCPUs do.
    pub(crate) fn with_memory_mib(mut self, memory_mib: Option<u64>) -> Self {
        self.memory_mib = memory_mib;
        self
    }

    pub(super) fn placement_detail(&self) -> String {
        let vcpus = self.vcpus;
        match self.memory_mib {
            Some(mib) if mib % 1024 == 0 => {
                format!(
                    "waiting for a host with room for {vcpus} vCPUs and {} GiB",
                    mib / 1024
                )
            }
            Some(mib) => format!("waiting for a host with room for {vcpus} vCPUs and {mib} MiB"),
            None => format!("waiting for a host with room for {vcpus} vCPUs"),
        }
    }

    pub(crate) fn with_job_id(mut self, id: motor_protocol::Uuid) -> Self {
        self.job_id = Some(id);
        self
    }

    /// For a job whose copy was finished earlier. Its caller already had the
    /// record that announces the copy, so no new one is sent.
    pub(super) fn with_inputs_captured_at_ms(self, at_ms: Option<u64>) -> Self {
        self.inputs_captured_at_ms.send_replace(at_ms);
        self
    }

    /// Announces the finished copy in a record of its own, without waiting for
    /// the next timed one: a caller with an idle folder wants to know at once.
    pub(super) fn inputs_captured(&self, at_ms: u64) {
        self.inputs_captured_at_ms.send_replace(Some(at_ms));
    }

    pub(super) fn with_platform(mut self, platform: Option<&motor_protocol::Platform>) -> Self {
        self.hosted_lease_wait_target = match platform {
            Some(motor_protocol::Platform::Macos) => crate::hosted::MACOS_LEASE_WAIT_LABEL,
            Some(motor_protocol::Platform::Windows) => crate::hosted::WINDOWS_LEASE_WAIT_LABEL,
            _ => self.hosted_lease_wait_target,
        };
        self
    }

    pub(crate) fn hosted_lease_wait_target(&self) -> &'static str {
        self.hosted_lease_wait_target
    }

    pub(crate) fn initial(&self) -> StreamRecord {
        self.record(
            &Phase {
                checkout_copy: None,
                detail: None,
                kind: ProgressPhase::PlacementWait,
                started: Instant::now(),
                upload: None,
            },
            None,
        )
    }

    /// A record for the phase the job is in. While its files are copied no
    /// phase has begun, and the next one is the placement wait.
    pub(super) fn current(&self) -> StreamRecord {
        let phase = self.phase.borrow().clone();
        phase.map_or_else(|| self.initial(), |phase| self.record(&phase, None))
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn current_phase(&self) -> Option<ProgressPhase> {
        self.phase.borrow().as_ref().map(|phase| phase.kind.clone())
    }

    /// Whether the runner said that it prepares the job's checkout.
    pub(super) fn is_preparing(&self) -> bool {
        matches!(*self.queue.borrow(), QueueState::Preparing { .. })
    }

    /// For how long the job has been in the step it reports, if it reports one.
    pub(super) fn step_age(&self) -> Option<Duration> {
        let since = match &*self.queue.borrow() {
            QueueState::Preparing { began, .. } => Some(*began),
            _ => None,
        };
        since
            .or_else(|| Some(self.phase.borrow().as_ref()?.started))
            .map(|since| since.elapsed())
    }

    pub(crate) fn phase(&self, kind: ProgressPhase) {
        self.set_phase(kind, None, None);
    }

    pub(crate) fn hosted_connect(&self, checkout_copy: Option<u8>) {
        self.set_phase(ProgressPhase::Connect, checkout_copy, None);
    }

    pub(crate) fn hosted_rebook_wait(&self, label: Option<String>, hint: crate::hosted::WaitHint) {
        self.report_hosted_lease_wait(label.clone().map(|mut label| {
            hint.append(&mut label, usize::MAX);
            label
        }));
        self.set_phase(
            ProgressPhase::PlacementWait,
            None,
            label.map(|label| {
                let mut detail = format!("waiting for {label}");
                hint.append(&mut detail, PLACEMENT_DETAIL_MAX_BYTES);
                detail
            }),
        );
    }

    pub(crate) fn report_placement_hint(&self, hint: crate::hosted::WaitHint) {
        let plain = self.placement_detail();
        let mut detail = hint.special_wait().unwrap_or_else(|| plain.clone());
        hint.append_wait(&mut detail, PLACEMENT_DETAIL_MAX_BYTES);
        self.set_phase(
            ProgressPhase::PlacementWait,
            None,
            (detail != plain).then_some(detail),
        );
    }

    /// Sends the advice to run `ck motor first` in one record of its own. It
    /// doesn't fit behind the usual placement detail within the wire limit,
    /// and repeating it on every update would bury the wait itself.
    pub(crate) fn offer_first(&self, advice: &str) {
        self.first_offer.send_if_modified(|current| {
            let first = current.is_none();
            if first {
                *current = Some(format!("waiting for a server; {advice}"));
            }
            first
        });
    }

    fn first_offer_record(&self, offer: Option<String>) -> Option<StreamRecord> {
        let phase = self.phase.borrow().clone();
        let phase = phase.filter(|phase| phase.kind == ProgressPhase::PlacementWait)?;
        Some(self.record(
            &Phase {
                detail: Some(offer?),
                ..phase
            },
            None,
        ))
    }

    pub(crate) fn report_hosted_lease_wait(&self, label: Option<String>) {
        self.hosted_lease_wait.send_replace(label);
    }

    pub(super) fn hosted_lease_wait(&self) -> Option<String> {
        self.hosted_lease_wait.borrow().clone()
    }

    fn set_phase(&self, kind: ProgressPhase, checkout_copy: Option<u8>, detail: Option<String>) {
        self.phase.send_if_modified(|current| {
            if let Some(phase) = current.as_mut().filter(|phase| phase.kind == kind) {
                if phase.checkout_copy != checkout_copy || phase.detail != detail {
                    phase.checkout_copy = checkout_copy;
                    phase.detail = detail;
                    return true;
                }
                return false;
            }
            *current = Some(Phase {
                checkout_copy,
                detail,
                kind,
                started: Instant::now(),
                upload: None,
            });
            true
        });
    }

    pub(crate) fn clear(&self) {
        self.phase.send_replace(None);
    }

    pub(super) fn upload(&self, total: u64) -> Option<Upload<'_>> {
        if !self.enabled || total == 0 {
            return None;
        }
        // The timer samples the counter; chunks do not wake the display task.
        let sent = Arc::new(AtomicU64::new(0));
        self.phase.send_replace(Some(Phase {
            checkout_copy: None,
            detail: None,
            kind: ProgressPhase::Upload,
            started: Instant::now(),
            upload: Some(UploadCount {
                sent: sent.clone(),
                total,
            }),
        }));
        Some(Upload {
            reporter: self,
            sent,
        })
    }

    /// Records what one heartbeat says. A job being prepared is still queued in
    /// the runner's status, so its preparation comes first.
    pub(crate) fn heartbeat(&self, status: Option<&QueueStatus>, setup: Option<&SetupProgress>) {
        let Some(setup) = setup else {
            if let Some(status) = status {
                self.queue_status(status);
            }
            return;
        };
        self.queue.send_if_modified(|current| match current {
            QueueState::Started => false,
            QueueState::Preparing { step, .. } if *step == setup.step => false,
            _ => {
                let now = Instant::now();
                *current = QueueState::Preparing {
                    step: setup.step.clone(),
                    began: now
                        .checked_sub(Duration::from_millis(setup.elapsed_ms))
                        .unwrap_or(now),
                };
                true
            }
        });
    }

    /// Records the queue status from a heartbeat. Only a change in what the
    /// job waits on wakes the forwarder, so repeated heartbeats send nothing.
    pub(crate) fn queue_status(&self, status: &QueueStatus) {
        let Some(wait) = QueueWait::from_status(status) else {
            return;
        };
        self.queue.send_if_modified(|current| match current {
            QueueState::Started => false,
            QueueState::Waiting(current) if *current == wait => false,
            _ => {
                *current = QueueState::Waiting(wait);
                true
            }
        });
    }

    /// Marks the job started, in the order the job stream reader saw it among the
    /// heartbeats, so a heartbeat read after `Started` is never reported even
    /// while the `Started` record is still on its way to the forwarder.
    pub(crate) fn queue_started(&self) {
        self.queue.send_if_modified(|current| {
            let changed = *current != QueueState::Started;
            *current = QueueState::Started;
            changed
        });
    }

    fn queue_record(&self, wait: &QueueWait, since: Instant) -> StreamRecord {
        let elapsed = u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut record = Progress::new(ProgressPhase::QueueWait, elapsed, None)
            .expect("progress without detail is valid");
        if let Some(waiting_on) = wait.waiting_on.clone() {
            record = record.with_waiting_on(waiting_on);
        }
        if let Some(blocker) = wait.blocker_job_id {
            record = record.with_blocker_job_id(blocker);
        }
        if let Some(jobs_ahead) = wait.jobs_ahead {
            record = record.with_jobs_ahead(jobs_ahead);
        }
        self.about_job(record)
    }

    fn prepare_record(&self, step: &str, began: Instant) -> StreamRecord {
        let elapsed = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
        let record = Progress::new(prepare_phase(), elapsed, Some(step.into()))
            .unwrap_or_else(|_| Progress::new(prepare_phase(), elapsed, None).unwrap());
        self.about_job(record)
    }

    /// Adds what every record of this job carries, whichever wait it reports.
    fn about_job(&self, mut record: Progress) -> StreamRecord {
        if let Some(id) = self.job_id {
            record = record.with_job_id(id);
        }
        if let Some(at_ms) = *self.inputs_captured_at_ms.borrow() {
            record = record.with_inputs_captured_at_ms(at_ms);
        }
        StreamRecord::Progress(record)
    }

    fn upload_detail(sent: u64, total: u64) -> String {
        const KIB: u64 = 1024;
        const MIB: u64 = 1024 * KIB;
        let (divisor, unit) = if total < MIB {
            (KIB, "KB")
        } else {
            (MIB, "MB")
        };
        format!(
            "uploading {} of {} {unit}",
            sent / divisor,
            total.div_ceil(divisor)
        )
    }

    fn record(&self, phase: &Phase, upload: Option<(u64, u64)>) -> StreamRecord {
        let elapsed = u64::try_from(phase.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let detail = phase.detail.clone().or_else(|| match phase.kind {
            ProgressPhase::PlacementWait => Some(self.placement_detail()),
            ProgressPhase::Connect => Some(match phase.checkout_copy {
                Some(copy) => format!("connecting to a runner, checkout copy {copy}"),
                None => "connecting to a runner".into(),
            }),
            ProgressPhase::Upload => Some(match upload {
                Some((sent, total)) => Self::upload_detail(sent, total),
                None => "uploading inputs".into(),
            }),
            _ => None,
        });
        let record = Progress::new(phase.kind.clone(), elapsed, detail)
            .unwrap_or_else(|_| Progress::new(phase.kind.clone(), elapsed, None).unwrap());
        self.about_job(record)
    }

    pub(crate) async fn forward<F>(
        &self,
        future: F,
        mut records: mpsc::Receiver<io::Result<StreamRecord>>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()>
    where
        F: Future<Output = io::Result<()>>,
    {
        let mut phases = self.phase.subscribe();
        let mut queue = self.queue.subscribe();
        let mut captured = self.inputs_captured_at_ms.subscribe();
        let mut offers = self.first_offer.subscribe();
        // A slow caller can delay ordered output but must not stall the upload.
        // Leave further ordered records in the submission channel and coalesce
        // display updates into a single slot.
        let mut pending_ordered = None;
        let mut pending_display = None;
        // Kept apart from the display slot, where a later wait would replace
        // it. It goes out before ordered records, because placement progress
        // must not follow Accepted.
        let mut pending_captured = None;
        // Sent only once, so a later display update must not replace it either.
        let mut pending_offer = None;
        let mut last_tick = None;
        let mut last_placement_detail = None;
        let mut stopped = false;
        // Queue-wait reporting runs from the first Accepted until Started or
        // the terminal record; `queue_since` holds when it began.
        let mut queue_since: Option<Instant> = None;
        let mut queue_done = false;
        let mut last_queue_wait: Option<QueueWait> = None;
        let mut last_prepare: Option<(String, Instant)> = None;
        let mut upload_sample: Option<(Instant, u64, bool)> = None;
        tokio::pin!(future);
        let result = loop {
            let phase = phases.borrow_and_update().clone();
            if captured.has_changed().unwrap_or(false) {
                captured.borrow_and_update();
                pending_captured = Some(self.current());
            }
            if !stopped && offers.has_changed().unwrap_or(false) {
                let offer = offers.borrow_and_update().clone();
                pending_offer = self.first_offer_record(offer);
            }
            let placement_detail = phase.as_ref().and_then(|phase| phase.detail.as_ref());
            // A rebooking pause can end before the first periodic update.
            if !stopped && placement_detail != last_placement_detail.as_ref() {
                last_placement_detail = placement_detail.cloned();
                if let Some(phase) = phase.as_ref().filter(|_| placement_detail.is_some()) {
                    pending_display = Some(self.record(phase, None));
                    last_tick = Some(Instant::now());
                }
            }
            let upload = phase.as_ref().and_then(|phase| {
                let count = phase.upload.as_ref()?;
                queue_since.map(|_| (phase.started, count))
            });
            let previous_sample =
                upload.and_then(|(started, _)| upload_sample.filter(|(at, _, _)| *at == started));
            // Give the upload a reporting interval to move. A host can stop
            // reading once it has buffered all it can for a queued job. If
            // the count stops increasing, let the queue reason explain why.
            let moving = upload.is_some_and(|(_, count)| {
                previous_sample.is_none_or(|(_, previous, stalled)| {
                    !stalled || previous != count.sent.load(Ordering::Relaxed)
                })
            });
            if upload.is_none()
                && matches!(&pending_display, Some(StreamRecord::Progress(p)) if stopped && p.phase() == &ProgressPhase::Upload)
            {
                pending_display = None;
            }
            if moving
                && matches!(&pending_display, Some(StreamRecord::Progress(p)) if p.phase() == &ProgressPhase::QueueWait)
            {
                pending_display = None;
                last_queue_wait = None;
            }
            // Report once per change of what the job waits on, never on a timer:
            // an unchanged wait repeats nothing unless Upload replaced it. A
            // preparation step repeats, because it can take many minutes.
            let mut prepare_due = None;
            if let Some(since) = queue_since {
                let state = queue.borrow_and_update().clone();
                match state {
                    QueueState::Waiting(wait)
                        if !moving && last_queue_wait.as_ref() != Some(&wait) =>
                    {
                        pending_display = Some(self.queue_record(&wait, since));
                        last_queue_wait = Some(wait);
                        last_prepare = None;
                    }
                    QueueState::Preparing { step, began } => {
                        let due = last_prepare
                            .as_ref()
                            .filter(|(last, _)| *last == step)
                            .map(|(_, at)| *at + PREPARE_REPEAT);
                        if due.is_none_or(|due| Instant::now() >= due) {
                            pending_display = Some(self.prepare_record(&step, began));
                            last_queue_wait = None;
                            last_prepare = Some((step, Instant::now()));
                        }
                        prepare_due = last_prepare.as_ref().map(|(_, at)| *at + PREPARE_REPEAT);
                    }
                    QueueState::Started => {
                        queue_done = true;
                        queue_since = None;
                        pending_display = None;
                    }
                    _ => {}
                }
            }
            let deadline = phase
                .as_ref()
                .filter(|phase| {
                    if phase.upload.is_some() {
                        queue_since.is_some()
                    } else {
                        !stopped
                    }
                })
                .map(|phase| {
                    let quiet = phase.started + Duration::from_secs(2);
                    last_tick.map_or(quiet, |last: Instant| quiet.max(last + UPDATE_INTERVAL))
                });
            let timer = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            let prepare_timer = async {
                match prepare_due {
                    Some(due) => tokio::time::sleep_until(due).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                result = &mut future => break result,
                record = records.recv(), if pending_ordered.is_none() => {
                    let Some(record) = record else { return Err(io::Error::other("submission stream closed")); };
                    // Placement and connection progress cannot resume after acceptance.
                    if !stopped && matches!(&record, Ok(StreamRecord::Accepted(_) | StreamRecord::Terminal(_))) {
                        stopped = true;
                        pending_display = None;
                        pending_offer = None;
                    }
                    if matches!(&record, Ok(StreamRecord::Accepted(_))) && !queue_done {
                        // Only deliver a queue wait after the Accepted record.
                        queue_since.get_or_insert_with(Instant::now);
                    }
                    if matches!(&record, Ok(StreamRecord::Started(_) | StreamRecord::Terminal(_))) {
                        queue_done = true;
                        if queue_since.take().is_some() {
                            pending_display = None;
                        }
                    }
                    pending_ordered = Some(record);
                }
                _ = queue.changed(), if queue_since.is_some() => {},
                _ = phases.changed() => {},
                _ = captured.changed() => captured.mark_changed(),
                _ = offers.changed(), if !stopped => offers.mark_changed(),
                // Reserving can be interrupted without consuming either record.
                permit = tx.reserve(), if pending_captured.is_some() || pending_ordered.is_some() || pending_offer.is_some() || pending_display.is_some() => {
                    if let Some(record) = pending_captured.take().filter(|_| permit.is_ok()) {
                        permit.unwrap().send(Ok(record));
                    } else if let Some(record) = pending_ordered.take() {
                        permit.map_err(|_| io::Error::other("caller detached"))?.send(record);
                    } else if let Some(record) = pending_offer.take().or_else(|| pending_display.take()) {
                        match permit {
                            Ok(permit) => permit.send(Ok(record)),
                            Err(_) => {
                                // Losing display progress must not cancel the submission.
                                stopped = true;
                                queue_done = true;
                                queue_since = None;
                            }
                        }
                    }
                }
                _ = prepare_timer => {}
                _ = timer => {
                    last_tick = Some(Instant::now());
                    let phase = phase.as_ref().unwrap();
                    if let Some((started, count)) = upload {
                        let sent = count.sent.load(Ordering::Relaxed);
                        let stalled = previous_sample.map_or(0, |(_, previous, _)| previous) == sent;
                        upload_sample = Some((started, sent, stalled));
                        if !stalled {
                            pending_display = Some(self.record(phase, Some((sent, count.total))));
                            last_queue_wait = None;
                        }
                    } else {
                        pending_display = Some(self.record(phase, None));
                    }
                }
            }
        };
        drop(pending_display);
        // A job can end in the same step that finished the copy.
        if captured.has_changed().unwrap_or(false) {
            pending_captured = Some(self.current());
        }
        if let Some(record) = pending_captured {
            // Losing display progress must not lose the ordered records.
            let _ = tx.send(Ok(record)).await;
        }
        // The submission no longer needs polling, but its final ordered records
        // still need to reach the caller.
        if let Some(record) = pending_ordered {
            tx.send(record)
                .await
                .map_err(|_| io::Error::other("caller detached"))?;
        }
        while let Ok(record) = records.try_recv() {
            tx.send(record)
                .await
                .map_err(|_| io::Error::other("caller detached"))?;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{ProgressPhase, Reporter, StreamRecord};

    #[test]
    fn hosted_connect_names_only_nondefault_checkout_copies() {
        let progress = Reporter::new(true, 2);
        for (copy, expected) in [
            (None, "connecting to a runner"),
            (Some(2), "connecting to a runner, checkout copy 2"),
        ] {
            progress.hosted_connect(copy);
            let phase = progress.phase.borrow();
            let StreamRecord::Progress(record) = progress.record(phase.as_ref().unwrap(), None)
            else {
                panic!("expected progress")
            };
            assert_eq!(record.phase(), &ProgressPhase::Connect);
            assert_eq!(record.detail(), Some(expected));
        }
    }

    #[test]
    fn upload_detail_rounds_sent_down_and_total_up_in_readable_units() {
        const MIB: u64 = 1024 * 1024;
        for (sent, total, expected) in [
            (0, 0, "uploading 0 of 0 KB"),
            (0, 1, "uploading 0 of 1 KB"),
            (MIB - 2, MIB - 1, "uploading 1023 of 1024 KB"),
            (MIB - 1, MIB, "uploading 0 of 1 MB"),
            (MIB, MIB + 1, "uploading 1 of 2 MB"),
            (513 * MIB - 1, 1089 * MIB + 1, "uploading 512 of 1090 MB"),
        ] {
            assert_eq!(Reporter::upload_detail(sent, total), expected);
        }
    }
}
