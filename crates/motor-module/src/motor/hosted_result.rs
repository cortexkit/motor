use super::wait_cause::{LeaseWait, WaitCause};
use super::*;
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};

/// Counts what is written, and keeps nothing.
struct Count(usize);

impl io::Write for Count {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How long the record is as JSON. Output and returned files are most of it, and
/// encoding them only to count would copy each piece. So they are taken out for
/// the moment and counted as the base64 they become.
fn encoded_size(record: &mut StreamRecord) -> usize {
    fn data(record: &mut StreamRecord) -> Option<&mut Vec<u8>> {
        match record {
            StreamRecord::Output(output) => Some(&mut output.bytes.0),
            StreamRecord::ReturnChunk(chunk) => Some(&mut chunk.data.0),
            _ => None,
        }
    }
    let bytes = data(record).map(std::mem::take).unwrap_or_default();
    let mut rest = Count(0);
    let rest = serde_json::to_writer(&mut rest, &*record).map_or(RING_BYTES + 1, |()| rest.0);
    let size = rest + bytes.len().div_ceil(3) * 4;
    if let Some(data) = data(record) {
        *data = bytes;
    }
    size
}

const RING_BYTES: usize = 1024 * 1024;
const RING_RECORDS: usize = 1024;

pub(super) struct Owner {
    state: Mutex<State>,
    changed: watch::Sender<()>,
    pub(super) wake: watch::Sender<bool>,
    stopped: watch::Sender<bool>,
    #[cfg(test)]
    transport_events: Mutex<Vec<(std::time::SystemTime, &'static str)>>,
}

/// A failure that each subscriber gets as an error of its own.
#[derive(Clone)]
enum Failure {
    OutputUnavailable(OutputUnavailable),
    Other(String),
}

impl From<&io::Error> for Failure {
    fn from(error: &io::Error) -> Self {
        OutputUnavailable::of(error).map_or_else(
            || Self::Other(error.to_string()),
            |error| Self::OutputUnavailable(error.clone()),
        )
    }
}

impl From<Failure> for io::Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::OutputUnavailable(error) => Self::other(error),
            Failure::Other(error) => Self::other(error),
        }
    }
}

struct State {
    ring: VecDeque<(u64, usize, StreamRecord)>,
    bytes: usize,
    index: u64,
    floor: u64,
    cursor: u64,
    rewind: Option<u64>,
    subscribers: HashMap<u64, u64>,
    next_subscriber: u64,
    subscriber_errors: HashMap<u64, String>,
    boat_drain: Option<(tokio::time::Instant, Vec<u64>)>,
    first_party_delivery_at: Option<tokio::time::Instant>,
    accepted: Option<Accepted>,
    terminal: Option<TerminalRecord>,
    reply: Option<JobStatusReply>,
    error: Option<Failure>,
    finished: bool,
    closing: bool,
    ingress_records: u64,
    published_records: u64,
    discard_through: u64,
    probe_settlement: bool,
    boat_drain_expired: bool,
    boat_cursor: u64,
    replaying: bool,
    started: bool,
    observed_now_ms: u64,
    live: bool,
    /// The follower has no open connection to the host and keeps trying to
    /// reopen one. Status calls report it, so a caller can tell a job whose
    /// result is temporarily out of reach from one that has stopped making progress.
    reconnecting: bool,
}

impl State {
    /// The records that a subscriber who has seen those before `index` still
    /// lacks. Their numbers follow each other without a gap.
    fn unread(&self, index: u64) -> impl Iterator<Item = &(u64, usize, StreamRecord)> {
        let first = self.ring.front().map_or(index, |(first, _, _)| *first);
        let seen = index.saturating_sub(first).min(self.ring.len() as u64);
        self.ring.range(seen as usize..)
    }

    /// The job's state as the last records from its host show it.
    fn last_reply(&self, id: Uuid, reconnecting: bool) -> JobStatusReply {
        let mut reply = self.reply.clone().unwrap_or_else(|| empty_status(id));
        if self.accepted.is_some() && reply.state == "unknown" {
            reply.state = "uploading".into();
        }
        if self.started {
            reply.state = "running".into();
            reply.waiting_on = None;
            reply.blocker = None;
            reply.queue_wait_ms = None;
        }
        if reconnecting {
            // The last reply came from the host before the link
            // dropped. Keep its state, but say why nothing moves.
            reply.waiting_on = Some(crate::hosted::RECONNECTING_LABEL.into());
            reply.blocker = None;
        }
        reply
    }
}

fn sequence(record: &StreamRecord) -> Option<u64> {
    match record {
        StreamRecord::Started(record) => Some(record.seq),
        StreamRecord::Output(record) => Some(record.seq),
        StreamRecord::ReturnChunk(record) => Some(record.seq),
        StreamRecord::ReturnManifest(record) => Some(record.seq),
        _ => None,
    }
}

impl Owner {
    pub(super) fn heartbeat(
        &self,
        id: Uuid,
        elapsed: Option<u64>,
        status: Option<motor_protocol::QueueStatus>,
    ) {
        let mut state = self.state.lock().unwrap();
        if let Some(status) = status {
            let reply = state.reply.get_or_insert_with(|| empty_status(id));
            reply.state = status.state;
            reply.waiting_on = status.waiting_on;
            reply.blocker = status.blocker;
        }
        if let Some(reply) = &mut state.reply {
            reply.queue_wait_ms = elapsed;
        }
        self.changed.send_replace(());
    }
    pub(super) fn has_subscribers(&self) -> bool {
        !self.state.lock().unwrap().subscribers.is_empty()
    }
    pub(super) fn has_rewind(&self) -> bool {
        self.state.lock().unwrap().rewind.is_some()
    }
    fn new(cursor: u64) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                ring: VecDeque::new(),
                bytes: 0,
                index: 0,
                floor: cursor,
                cursor,
                rewind: None,
                subscribers: HashMap::new(),
                next_subscriber: 0,
                subscriber_errors: HashMap::new(),
                boat_drain: None,
                first_party_delivery_at: None,
                accepted: None,
                terminal: None,
                reply: None,
                error: None,
                finished: false,
                closing: false,
                ingress_records: 0,
                published_records: 0,
                discard_through: 0,
                probe_settlement: false,
                boat_drain_expired: false,
                boat_cursor: 0,
                replaying: false,
                started: false,
                observed_now_ms: 0,
                live: true,
                reconnecting: false,
            }),
            changed: watch::channel(()).0,
            wake: watch::channel(false).0,
            stopped: watch::channel(false).0,
            #[cfg(test)]
            transport_events: Mutex::new(Vec::new()),
        })
    }

    #[cfg(test)]
    pub(super) fn trace_transport_for_test(&self, event: &'static str) {
        self.transport_events
            .lock()
            .unwrap()
            .push((std::time::SystemTime::now(), event));
    }

    fn publish(&self, record: io::Result<StreamRecord>) {
        let mut state = self.state.lock().unwrap();
        if record.as_ref().ok().and_then(sequence).is_some() {
            state.published_records += 1;
            if state.published_records <= state.discard_through {
                return;
            }
        }
        match record {
            Ok(StreamRecord::Accepted(accepted)) => state.accepted = Some(accepted),
            Ok(StreamRecord::Terminal(terminal)) => {
                state.terminal = Some(terminal);
                state.first_party_delivery_at = None;
            }
            Ok(mut record) => {
                state.started |= matches!(record, StreamRecord::Started(_));
                let bytes = encoded_size(&mut record);
                if let Some(seq) = sequence(&record) {
                    state.cursor = state.cursor.max(seq.saturating_add(1));
                }
                let index = state.index;
                state.index += 1;
                state.bytes += bytes;
                state.ring.push_back((index, bytes, record));
                // A valid frame can grow when re-encoded. Always retain the
                // newest record so it remains deliverable, even if it alone
                // exceeds the byte budget.
                while state.ring.len() > 1
                    && (state.bytes > RING_BYTES || state.ring.len() > RING_RECORDS)
                {
                    let (_, bytes, record) = state.ring.pop_front().unwrap();
                    state.bytes -= bytes;
                    if let Some(seq) = sequence(&record) {
                        state.floor = state.floor.max(seq.saturating_add(1));
                    }
                }
            }
            Err(error) => state.error = Some((&error).into()),
        }
        drop(state);
        self.changed.send_replace(());
    }

    pub(super) fn take_rewind(&self) -> Option<u64> {
        let mut state = self.state.lock().unwrap();
        let cursor = state.rewind.take()?;
        // The follower counts each sequenced record into `ingress_records`
        // before queueing it for publication, and `publish` counts them again
        // in the same order. So a record that reaches `publish` with a number at
        // or below this count was read from the transport being replaced while
        // still queued, and `publish` drops it instead of advancing cursors
        // past the replay.
        state.discard_through = state.ingress_records;
        state.replaying = true;
        state.ring.clear();
        state.bytes = 0;
        state.floor = cursor;
        state.cursor = cursor;
        state.finished = false;
        state.terminal = None;
        state.first_party_delivery_at = None;
        state.error = None;
        Some(cursor)
    }

    pub(super) fn now_ms(&self) -> u64 {
        self.state
            .lock()
            .unwrap()
            .observed_now_ms
            .max(crate::hosted::now_s().saturating_mul(1000))
    }

    pub(super) fn live(&self, live: bool) {
        self.state.lock().unwrap().live = live;
    }

    pub(super) fn restart_upload(&self) {
        let mut state = self.state.lock().unwrap();
        state.cursor = 0;
        state.accepted = None;
        state.reply = None;
        state.reconnecting = false;
        state.boat_drain = None;
        state.boat_drain_expired = false;
        drop(state);
        self.changed.send_replace(());
    }

    /// Records whether the follower currently holds an open host connection.
    /// Unlike `live`, which also covers an open attempt in flight, this stays
    /// unset from the moment a connection is lost until a new one opens.
    pub(super) fn host_channel(&self, open: bool) {
        let mut state = self.state.lock().unwrap();
        if state.reconnecting == open {
            state.reconnecting = !open;
            drop(state);
            self.changed.send_replace(());
        }
    }

    pub(super) fn begin_first_party_delivery(&self) {
        let mut state = self.state.lock().unwrap();
        if state.terminal.is_none() {
            state
                .first_party_delivery_at
                .get_or_insert(tokio::time::Instant::now() + Duration::from_secs(5));
        }
        drop(state);
        self.changed.send_replace(());
    }
}

struct Subscriber(Arc<Owner>, u64);

pub(super) async fn emit_follow_record(
    owner: Option<&Owner>,
    tx: &mpsc::Sender<io::Result<StreamRecord>>,
    record: StreamRecord,
) -> io::Result<()> {
    if let Some(owner) = owner.filter(|_| sequence(&record).is_some()) {
        owner.state.lock().unwrap().ingress_records += 1;
    }
    emit(tx, record).await
}
impl Drop for Subscriber {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().subscribers.remove(&self.1);
        self.0.changed.send_replace(());
    }
}

impl Motor {
    pub(super) async fn hosted_history_expired(
        &self,
        id: Uuid,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<()> {
        // Replay failure describes missing history, not a new execution outcome.
        // Keep the durable terminal so status still reports the real result.
        let ended = self.hosted_state(id).and_then(|state| state.terminal);
        let mut expired = TerminalRecord::new(id, Outcome::HistoryExpired, 0, 0, 0);
        expired.refusal_detail = super::finished_replay::output_gone(ended.as_ref());
        super::emit(tx, StreamRecord::Terminal(expired)).await
    }
    #[cfg(test)]
    pub(super) fn hosted_result_snapshot_for_test(&self, id: Uuid) -> String {
        let owner = self.hosted_results.lock().unwrap().get(&id).cloned();
        let Some(owner) = owner else {
            return "owner absent".into();
        };
        let state = owner.state.lock().unwrap();
        format!(
            "ring={:?} floor={} cursor={} index={} rewind={:?} ingress={} published={} discard={} subscribers={:?} finished={} closing={} stopped={} terminal={} complete={} live={} transport_events={:?}",
            state.ring.iter().map(|(index, _, record)| (*index, sequence(record))).collect::<Vec<_>>(),
            state.floor, state.cursor, state.index, state.rewind, state.ingress_records,
            state.published_records, state.discard_through, state.subscribers, state.finished,
            state.closing, *owner.stopped.borrow(), state.terminal.is_some(),
            self.storage.job(id).is_some_and(|job| job.hosted_complete()), state.live,
            owner.transport_events.lock().unwrap(),
        )
    }

    pub(super) fn start_boat_terminal_drain(&self, id: Uuid, owner: &Owner) {
        let Some(job) = self.storage.job(id) else {
            return;
        };
        if !job.hosted_route().is_some_and(|state| {
            state.terminal.is_some()
                && !state.awaiting_cancel_terminal()
                && state
                    .placement
                    .as_ref()
                    .is_some_and(|placement| placement.is_overflow())
        }) {
            return;
        }
        let now_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let age_ms = job
            .terminal_observed_at_ms
            .map_or(0, |observed| now_ms.saturating_sub(observed));
        // The age counts time this module was not running. Callers that lost
        // their connection to it need a moment to attach again.
        let remaining_ms = 60_000_u64.saturating_sub(age_ms).max(30_000);
        owner.begin_boat_drain(Duration::from_millis(remaining_ms));
    }
    #[cfg(test)]
    pub(crate) fn hosted_result_stopped_for_test(&self, id: Uuid) -> watch::Receiver<bool> {
        self.hosted_results
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .stopped
            .subscribe()
    }
    #[cfg(test)]
    pub(crate) async fn expire_boat_drain_for_test(&self, id: Uuid) {
        let owner = self
            .hosted_results
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .clone();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let ready = {
                    let mut state = owner.state.lock().unwrap();
                    if let Some(drain) = state.boat_drain.as_mut() {
                        drain.0 = tokio::time::Instant::now();
                        true
                    } else {
                        false
                    }
                };
                if ready {
                    owner.changed.send_replace(());
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the first Boat terminal must initialize its drain deadline");
    }

    #[cfg(test)]
    pub(crate) fn rewind_hosted_for_test(&self, id: Uuid, cursor: u64) {
        let owner = self
            .hosted_results
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .clone();
        owner.state.lock().unwrap().rewind = Some(cursor);
        owner.wake.send_replace(true);
        owner.changed.send_replace(());
    }
    pub(super) fn reserve_hosted_result(&self, id: Uuid, cursor: u64) -> Arc<Owner> {
        let mut owners = self.hosted_results.lock().unwrap();
        owners
            .entry(id)
            .or_insert_with(|| Owner::new(cursor))
            .clone()
    }

    pub(super) fn subscribe_hosted_result(
        &self,
        id: Uuid,
        mut owner: Arc<Owner>,
        mut cursor: u64,
        audience: Audience,
        tx: mpsc::Sender<io::Result<StreamRecord>>,
    ) -> Arc<Owner> {
        // An unknown result already reported by an older client is a summary,
        // not a new output replay. Cancellation recovery must still publish its
        // updated diagnostic while retaining the durable cancellation intent.
        if self
            .hosted_state(id)
            .is_some_and(|state| state.recovering_recorded_unknown())
        {
            cursor = u64::MAX;
        }
        let subscriber = loop {
            let mut state = owner.state.lock().unwrap();
            if state.closing || *owner.stopped.borrow() {
                drop(state);
                if let Some(terminal) = self
                    .storage
                    .job(id)
                    .filter(|job| job.hosted_complete())
                    .and_then(|job| job.hosted_route())
                    .filter(|state| !state.needs_output_replay(cursor))
                    .and_then(|state| state.terminal)
                {
                    tokio::spawn(async move {
                        let _ = tx.send(Ok(StreamRecord::Terminal(terminal))).await;
                    });
                    return owner;
                }
                if *self.hosted_cleanup.shutdown.borrow() {
                    tokio::spawn(async move {
                        let _ = tx
                            .send(Err(io::Error::other(
                                "hosted result collection is shutting down",
                            )))
                            .await;
                    });
                    return owner;
                }
                owner = self.ensure_hosted_result_at(id, cursor);
                continue;
            }
            let subscriber = state.next_subscriber;
            state.next_subscriber += 1;
            state.subscribers.insert(subscriber, cursor);
            // A finished Boat job may be waiting for exactly this caller.
            owner.changed.send_replace(());
            if state.boat_drain_expired && cursor < state.floor {
                state.subscriber_errors.insert(subscriber, format!("hosted replay ended at the drain deadline while subscriber cursor {cursor} was pending; query exec.status or exec.attach at u64::MAX"));
            }
            break subscriber;
        };
        let subscribed = owner.clone();
        tokio::spawn(async move {
            let _subscriber = Subscriber(owner.clone(), subscriber);
            let mut changed = owner.changed.subscribe();
            let mut stopped = owner.stopped.subscribe();
            let mut index = 0;
            let original = audience == Audience::Submitter;
            let mut awaits_copy = audience == (Audience::Attached { awaits_copy: true });
            let mut accepted = !original;
            loop {
                let (records, terminal, error, request) = {
                    let mut state = owner.state.lock().unwrap();
                    let subscriber_error = state
                        .subscriber_errors
                        .get(&subscriber)
                        .cloned()
                        .map(Failure::Other);
                    let rewind = subscriber_error.is_none() && cursor < state.floor;
                    let request = rewind && state.rewind.is_none_or(|old| cursor < old);
                    if request {
                        state.rewind = Some(state.rewind.map_or(cursor, |old| old.min(cursor)));
                    }
                    let mut records = Vec::new();
                    if !accepted {
                        if let Some(record) = &state.accepted {
                            records.push(StreamRecord::Accepted(record.clone()));
                            accepted = true;
                        }
                    }
                    if !rewind {
                        for (at, _, record) in state.unread(index) {
                            index = at + 1;
                            if let Some(seq) = sequence(record) {
                                if seq < cursor {
                                    continue;
                                }
                                cursor = seq.saturating_add(1);
                                records.push(record.clone());
                                continue;
                            }
                            let StreamRecord::Progress(progress) = record else {
                                if original {
                                    records.push(record.clone());
                                }
                                continue;
                            };
                            let ends_copy =
                                awaits_copy && progress.inputs_captured_at_ms().is_some();
                            if original
                                || ends_copy
                                || progress.detail().is_some_and(super::restart::is_notice)
                            {
                                awaits_copy &= !ends_copy;
                                records.push(record.clone());
                            }
                        }
                    }
                    (
                        records,
                        (!rewind).then(|| state.terminal.clone()).flatten(),
                        subscriber_error
                            .or_else(|| state.finished.then(|| state.error.clone()).flatten()),
                        request,
                    )
                };
                if request {
                    owner.wake.send_replace(true);
                    owner.changed.send_replace(());
                }
                for record in records {
                    if tx.send(Ok(record)).await.is_err() {
                        return;
                    }
                }
                let advanced = {
                    let mut state = owner.state.lock().unwrap();
                    let previous = state.subscribers.insert(subscriber, cursor);
                    previous != Some(cursor)
                };
                if advanced {
                    owner.changed.send_replace(());
                }
                if let Some(error) = error {
                    let _ = tx.send(Err(error.into())).await;
                    return;
                }
                if let Some(terminal) = terminal {
                    let _ = tx.send(Ok(StreamRecord::Terminal(terminal))).await;
                    return;
                }
                tokio::select! {
                    // The owner can stop right after its last change, which holds
                    // the error that this caller has to get.
                    biased;
                    _ = tx.closed() => return,
                    result = changed.changed() => if result.is_err() { return; },
                    _ = stopped.wait_for(|stopped| *stopped) => return,
                }
            }
        });
        subscribed
    }
}

impl Motor {
    pub(super) fn collect_hosted_result(
        &self,
        id: Uuid,
        owner: Arc<Owner>,
        tx: mpsc::Sender<io::Result<StreamRecord>>,
        mut records: mpsc::Receiver<io::Result<StreamRecord>>,
        mut producer: tokio::task::JoinHandle<()>,
    ) {
        let motor = self.clone();
        tokio::spawn(async move {
            // Unsettled hosted state already prevents pruning. A JobLease would
            // falsely mark a detached collector as a caller during cancel recovery.
            let mut shutdown = motor.hosted_cleanup.shutdown.subscribe();
            let mut changed = owner.changed.subscribe();
            let mut running = true;
            let mut restart_delay = 1;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                if !running {
                    let (complete, rewind, cursor, closing) = {
                        let mut state = owner.state.lock().unwrap();
                        if state.terminal.is_some()
                            && state.subscribers.is_empty()
                            && motor.storage.job(id).is_some_and(|job| {
                                job.hosted_complete()
                                    // An unsent job has no remote output to retain.
                                    // Booking cleanup can finish without a result owner.
                                    || job.hosted_route().is_some_and(|route| !route.run_sent())
                            })
                        {
                            state.closing = true;
                        }
                        (
                            state.terminal.is_some(),
                            state.rewind.is_some(),
                            state.cursor,
                            state.closing,
                        )
                    };
                    if closing {
                        break;
                    }
                    if rewind
                        || (!motor
                            .storage
                            .job(id)
                            .is_some_and(|job| job.hosted_complete())
                            && motor.hosted_state(id).is_some_and(|s| s.run_sent()))
                    {
                        if !rewind {
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_secs(restart_delay)) => {},
                                _ = shutdown.changed() => break,
                            }
                            restart_delay = (restart_delay * 2).min(30);
                        }
                        {
                            let mut state = owner.state.lock().unwrap();
                            state.finished = false;
                            state.error = None;
                        }
                        producer =
                            motor.hosted_result_follow(id, owner.clone(), tx.clone(), cursor, None);
                        running = true;
                    } else if !complete {
                        break;
                    }
                }
                let drain_deadline = {
                    let state = owner.state.lock().unwrap();
                    (!state.boat_drain_expired
                        && !motor
                            .storage
                            .job(id)
                            .is_some_and(|job| job.hosted_complete()))
                    .then(|| state.boat_drain.as_ref().map(|drain| drain.0))
                    .flatten()
                };
                let delivery_deadline = {
                    let state = owner.state.lock().unwrap();
                    // Publish only after the output preceding the real terminal
                    // has cleared both the transport and progress-forwarding queues.
                    (state.rewind.is_none() && state.published_records >= state.ingress_records)
                        .then_some(state.first_party_delivery_at)
                        .flatten()
                };
                tokio::select! {
                    _ = async { match delivery_deadline { Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending().await } } => {
                        owner.state.lock().unwrap().first_party_delivery_at = None;
                        if let Some(state) = motor.hosted_state(id).filter(|state| state.has_real_terminal()
                            && state.placement.as_ref().is_some_and(|placement| !placement.is_overflow())) {
                            // Non-Boat hosts retain replay independently of billing.
                            // Deliver the real result while this same owner keeps
                            // collecting the late usage record on its connection.
                            owner.publish(Ok(StreamRecord::Terminal(state.terminal.unwrap())));
                        }
                    },
                    _ = async { match drain_deadline { Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending().await } } => {
                        owner.expire_boat_drain();
                        if running {
                            producer.abort();
                            let _ = (&mut producer).await;
                        }
                        owner.live(false);
                        let task_motor = motor.clone();
                        let task_tx = tx.clone();
                        producer = tokio::spawn(async move {
                            if let Err(error) = task_motor.finish_hosted(id, false, &task_tx).await {
                                let _ = task_tx.send(Err(error)).await;
                            }
                        });
                        running = true;
                    },
                    record = records.recv() => if let Some(record) = record {
                        owner.publish(record);
                        // A ready transport batch can exceed the replay ring.
                        // Let subscribers run before eviction, without waiting
                        // for their delivery queues.
                        tokio::task::yield_now().await;
                    },
                    result = &mut producer, if running => {
                        if let Err(error) = result { owner.publish(Err(io::Error::other(error))); }
                        while let Ok(record) = records.try_recv() {
                            owner.publish(record);
                            tokio::task::yield_now().await;
                        }
                        {
                            let mut state = owner.state.lock().unwrap();
                            state.finished = true;
                            state.live = false;
                        }
                        running = false;
                        owner.changed.send_replace(());
                    },
                    _ = changed.changed() => {},
                    _ = shutdown.changed() => {},
                }
            }
            if running {
                producer.abort();
                let _ = producer.await;
            }
            {
                let mut owners = motor.hosted_results.lock().unwrap();
                if owners
                    .get(&id)
                    .is_some_and(|current| Arc::ptr_eq(current, &owner))
                {
                    owners.remove(&id);
                }
            }
            {
                let mut state = owner.state.lock().unwrap();
                state.finished = true;
                state.closing = true;
            }
            motor.recover_hosted(id);
            owner.stopped.send_replace(true);
            owner.changed.send_replace(());
        });
    }

    fn hosted_result_follow(
        &self,
        id: Uuid,
        owner: Arc<Owner>,
        tx: mpsc::Sender<io::Result<StreamRecord>>,
        cursor: u64,
        probe_at: Option<u64>,
    ) -> tokio::task::JoinHandle<()> {
        let motor = self.clone();
        tokio::spawn(async move {
            let delivery = motor.hosted_cancels.lock().unwrap().get(&id).cloned();
            if let Some(mut delivery) = delivery {
                let wait = async {
                    loop {
                        if delivery.borrow().is_some() {
                            break;
                        }
                        if delivery.changed().await.is_err() {
                            break;
                        }
                    }
                };
                let _ = tokio::time::timeout(Duration::from_secs(5), wait).await;
            }
            if let Some(now) = probe_at {
                let reply = motor.probe_hosted_result(id, now, &owner).await;
                if let Some(terminal) = reply
                    .as_ref()
                    .and_then(|reply| reply.terminal.as_ref())
                    .filter(|terminal| motor.rebooks_cut_upload(id, terminal))
                {
                    let cut = super::restart::InterruptedUpload(terminal.clone());
                    if let Err(error) = motor
                        .recover_cut_uploads(
                            id,
                            Err(io::Error::other(cut)),
                            &tx,
                            owner.wake.subscribe(),
                        )
                        .await
                    {
                        let _ = tx.send(Err(error)).await;
                    }
                    return;
                }
                owner.state.lock().unwrap().reply = Some(reply.unwrap_or_else(|| empty_status(id)));
                owner.changed.send_replace(());
            }
            match motor.recover_recorded_unknown(id, &owner, &tx).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
            }
            let result = motor
                .follow(id, cursor, None, &tx, owner.wake.subscribe())
                .await;
            if let Err(error) = motor
                .recover_cut_uploads(id, result, &tx, owner.wake.subscribe())
                .await
            {
                let _ = tx.send(Err(error)).await;
            }
        })
    }

    async fn recover_recorded_unknown(
        &self,
        id: Uuid,
        owner: &Arc<Owner>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) -> io::Result<bool> {
        let recorded = self
            .hosted_state(id)
            .is_some_and(|state| state.recovering_recorded_unknown());
        if !recorded {
            return Ok(false);
        }
        // Older clients can have published an unknown outcome while cancellation
        // remains unconfirmed. Preserve that result and retry durable cancellation;
        // this is not permission to synthesize a new unknown for a live job.
        let mut backoff = 1;
        loop {
            if !self.claim_hosted_result_transport(id, owner) {
                if let Some(terminal) = self.storage.job(id).and_then(|job| job.local_terminal) {
                    emit(tx, StreamRecord::Terminal(terminal)).await?;
                }
                return Ok(true);
            }
            let expired = owner.now_ms() >= self.hosted_result_deadline(id)?;
            let result = self.finish_hosted(id, expired, tx).await;
            owner.live(false);
            result?;
            let Some(state) = self.hosted_state(id) else {
                return Ok(true);
            };
            if !self.pending(id) {
                return Ok(!state.booked_or_attempted()
                    || state.finish_done
                    || state.billing != crate::BillingStatus::Pending);
            }
            tokio::time::sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(30);
        }
    }

    pub(super) fn ensure_hosted_result(&self, id: Uuid, probe_at: Option<u64>) -> Arc<Owner> {
        self.ensure_hosted_result_entry(id, probe_at, None).0
    }

    pub(super) fn ensure_hosted_result_at(&self, id: Uuid, cursor: u64) -> Arc<Owner> {
        self.ensure_hosted_result_entry(id, None, Some(cursor)).0
    }

    fn ensure_hosted_result_entry(
        &self,
        id: Uuid,
        probe_at: Option<u64>,
        cursor: Option<u64>,
    ) -> (Arc<Owner>, bool) {
        let mut owners = self.hosted_results.lock().unwrap();
        if let Some(owner) = owners
            .get(&id)
            .filter(|owner| !owner.state.lock().unwrap().closing && !*owner.stopped.borrow())
        {
            return (owner.clone(), false);
        }
        let cursor = cursor.unwrap_or_else(|| {
            self.storage.job(id).map_or(u64::MAX, |job| {
                // Nobody waits for the output. Files in pieces stay on the server
                // for a later caller; there is no use in fetching them now. Boat
                // machines end with their job, so theirs are fetched while they can.
                let server_keeps_files = job.hosted_route_ref().is_some_and(|route| {
                    route.returns_in_pieces
                        && route
                            .placement
                            .as_ref()
                            .is_some_and(|placement| !placement.is_overflow())
                });
                if !server_keeps_files
                    && job.return_result.is_none()
                    && (job.return_requested.is_some()
                        || job.return_cap_bytes.is_some()
                        || job.return_cwd.is_some())
                {
                    0
                } else {
                    u64::MAX
                }
            })
        });
        let owner = Owner::new(cursor);
        self.start_boat_terminal_drain(id, &owner);
        if *self.hosted_cleanup.shutdown.borrow() {
            {
                let mut state = owner.state.lock().unwrap();
                state.closing = true;
                state.finished = true;
                state.error = Some(Failure::Other(
                    "hosted result collection is shutting down".into(),
                ));
            }
            owner.stopped.send_replace(true);
            return (owner, false);
        }
        owners.insert(id, owner.clone());
        drop(owners);
        let (tx, records) = mpsc::channel(32);
        let producer = self.hosted_result_follow(id, owner.clone(), tx.clone(), cursor, probe_at);
        self.collect_hosted_result(id, owner.clone(), tx, records, producer);
        (owner, true)
    }
}

impl Motor {
    async fn probe_hosted_result(
        &self,
        id: Uuid,
        now: u64,
        owner: &Owner,
    ) -> Option<JobStatusReply> {
        if !self.claim_hosted_result_transport(id, owner) {
            return None;
        }
        let mut failure = None;
        let probe = async {
            let mut channel = match self.open_job_channel_at(id, now, "job_status").await {
                Ok(channel) => channel,
                Err(error) => {
                    failure = Some(error);
                    return None;
                }
            };
            let runner_id = self.build_server_id(id);
            channel
                .send(Frame::JobStatus { job_id: runner_id })
                .await
                .ok()?;
            match channel.next().await.ok()? {
                Incoming::Frame(Frame::JobStatusReply(mut reply)) if reply.job_id == runner_id => {
                    reply.job_id = id;
                    if let Some(terminal) = &mut reply.terminal {
                        if terminal.job_id != runner_id {
                            return None;
                        }
                        terminal.job_id = id;
                        if !self.rebooks_cut_upload(id, terminal) {
                            *terminal = self.persist_hosted_terminal(id, terminal.clone()).ok()?;
                            owner.state.lock().unwrap().probe_settlement = true;
                        }
                    }
                    Some(reply)
                }
                _ => None,
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(2), probe)
            .await
            .ok()
            .flatten();
        owner.live(false);
        if let Some(error) = failure {
            let _ = self.retire_failed_hosted_result(id, error, now);
        }
        result
    }

    pub(super) fn hosted_lease_wait_status(
        &self,
        id: Uuid,
        job: Option<&crate::storage::Job>,
    ) -> Option<(JobStatusReply, WaitCause)> {
        let job = job?;
        let state = job.hosted_route()?;
        // A fresh booking clears the attempt flag and the granted placement,
        // but the new booking ID still identifies a retry of the original job.
        if state.run_sent()
            || !(state.lease_attempted || state.runner_id(id) != id)
            || state.terminal.is_some()
            || job.local_terminal.is_some()
            || job.remote_terminal.is_some()
        {
            return None;
        }
        // After a restart there is no placement owner to receive a grant.
        let active = self.health_progress.lock().unwrap();
        let (_, reporter) = active.get(&id)?;
        let wait = reporter.hosted_lease_wait();
        // A job that was given a server waits only for the connection to it.
        if state.placement.is_some()
            && !matches!(&wait, Some(wait) if wait.cause == WaitCause::ServerUnreachable)
        {
            return None;
        }
        let wait = wait.unwrap_or_else(|| LeaseWait {
            cause: WaitCause::Capacity,
            text: reporter.hosted_lease_wait_target().into(),
        });
        let reply = JobStatusReply {
            state: "queued".into(),
            waiting_on: Some(wait.text),
            ..empty_status(id)
        };
        Some((reply, wait.cause))
    }

    /// What this process last heard about a job sent to a server, without
    /// asking the server. `None` when no task follows the job.
    pub(super) fn last_hosted_reply(&self, id: Uuid) -> Option<JobStatusReply> {
        let owner = self.hosted_results.lock().unwrap().get(&id).cloned()?;
        let state = owner.state.lock().unwrap();
        Some(state.last_reply(id, state.reconnecting && !state.finished))
    }

    pub(super) async fn hosted_result_status(&self, id: Uuid, now: u64) -> JobStatusReply {
        // A probe can be scheduled before the submitter reserves its result
        // stream. Starting a follower here would let Attach reach the runner
        // before Run and permanently fence out the command it is asking about.
        if self.storage.awaiting_hosted_run(id) {
            return self
                .last_hosted_reply(id)
                .unwrap_or_else(|| empty_status(id));
        }
        let (owner, elected) = self.ensure_hosted_result_entry(id, Some(now), None);
        let already_owned = !elected;
        {
            let mut state = owner.state.lock().unwrap();
            state.observed_now_ms = state.observed_now_ms.max(now);
        }
        let mut changed = owner.changed.subscribe();
        let mut stopped = owner.stopped.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let reply = {
                let state = owner.state.lock().unwrap();
                let terminal = self.hosted_state(id).and_then(|s| s.terminal);
                // Only an owner that is still trying to reach the host is
                // reconnecting; a finished one has nothing left to reopen.
                let reconnecting = state.reconnecting && !state.finished && terminal.is_none();
                if already_owned
                    || terminal.is_some()
                    || state.reply.is_some()
                    || state.accepted.is_some()
                    || state.error.is_some()
                    || reconnecting
                {
                    let mut reply = state.last_reply(id, reconnecting);
                    if self.is_refused(id) {
                        reply.waiting_on = Some(super::RESULT_NOT_FETCHED.into());
                        reply.blocker = None;
                    }
                    if let Some(terminal) = terminal {
                        reply.state = "terminal".into();
                        reply.waiting_on = None;
                        reply.blocker = None;
                        reply.queue_wait_ms = Some(terminal.queue_wait_ms);
                        reply.terminal = Some(terminal);
                    }
                    Some(reply)
                } else {
                    None
                }
            };
            if let Some(reply) = reply {
                let retired_without_subscribers =
                    self.storage.job(id).is_some_and(|job| job.health_retired())
                        && owner.state.lock().unwrap().subscribers.is_empty();
                if retired_without_subscribers {
                    let mut stopped = owner.stopped.subscribe();
                    let _ = tokio::time::timeout_at(deadline, stopped.wait_for(|done| *done)).await;
                }
                return reply;
            }
            tokio::select! {
                result = changed.changed() => if result.is_err() { return empty_status(id); },
                _ = stopped.wait_for(|done| *done) => return empty_status(id),
                _ = tokio::time::sleep_until(deadline) => return empty_status(id),
            }
        }
    }

    pub(super) async fn stop_hosted_results(&self) {
        let owners: Vec<_> = self
            .hosted_results
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for owner in owners {
            let mut stopped = owner.stopped.subscribe();
            let _ = stopped.wait_for(|done| *done).await;
        }
    }
}

pub(super) fn empty_status(id: Uuid) -> JobStatusReply {
    JobStatusReply {
        blocker: None,
        job_id: id,
        state: "unknown".into(),
        waiting_on: None,
        queue_wait_ms: None,
        terminal: None,
        unit: None,
        unit_alive: None,
    }
}

impl Owner {
    pub(super) fn begin_boat_drain(&self, remaining: Duration) {
        let mut state = self.state.lock().unwrap();
        if state.boat_drain.is_none() {
            let subscribers = state.subscribers.keys().copied().collect();
            state.boat_drain = Some((tokio::time::Instant::now() + remaining, subscribers));
        }
        drop(state);
        self.changed.send_replace(());
    }
    pub(super) fn finish_boat_replay(&self) {
        let mut state = self.state.lock().unwrap();
        state.boat_drain_expired = true;
        state.rewind = None;
        let behind: Vec<_> = state
            .subscribers
            .iter()
            .filter(|(_, cursor)| **cursor < state.floor)
            .map(|(id, cursor)| (*id, *cursor))
            .collect();
        for (id, cursor) in behind {
            state.subscriber_errors.entry(id).or_insert_with(|| format!("Boat replay endpoint settled before subscriber cursor {cursor} could be replayed; query exec.status or exec.attach at u64::MAX"));
        }
        drop(state);
        self.changed.send_replace(());
    }
    pub(super) fn take_probe_settlement(&self) -> bool {
        std::mem::take(&mut self.state.lock().unwrap().probe_settlement)
    }

    fn expire_boat_drain(&self) {
        let mut state = self.state.lock().unwrap();
        state.boat_drain_expired = true;
        let replay_pending = state.rewind.take().is_some() || state.replaying;
        let Some((_, cohort)) = state.boat_drain.clone() else {
            return;
        };
        for subscriber in cohort {
            if let Some(cursor) = state
                .subscribers
                .get(&subscriber)
                .copied()
                .filter(|cursor| replay_pending || *cursor < state.boat_cursor)
            {
                state.subscriber_errors.entry(subscriber).or_insert_with(|| format!("hosted replay ended at the drain deadline while subscriber cursor {cursor} was pending; query exec.status or exec.attach at u64::MAX"));
            }
        }
        drop(state);
        self.changed.send_replace(());
    }
    pub(super) async fn forward_wake(
        &self,
        mut wake: watch::Receiver<bool>,
        tx: &mpsc::Sender<io::Result<StreamRecord>>,
    ) {
        let mut stopped = self.stopped.subscribe();
        while !*stopped.borrow_and_update() {
            tokio::select! {
                _ = tx.closed() => break,
                _ = stopped.changed() => {},
                changed = wake.changed() => {
                    if changed.is_err() { break; }
                    self.wake.send_replace(true);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn wait_stopped(&self) {
        let mut stopped = self.stopped.subscribe();
        let _ = stopped.wait_for(|done| *done).await;
    }

    /// Reporting final usage for a Boat booking removes its replay endpoint. Give
    /// callers attached at terminal time a bounded chance to drain or rewind.
    ///
    /// `await_caller` says that the job left a result nobody has asked to drop.
    /// If no caller is attached, one has usually just lost its connection (this
    /// module or the caller restarted) and attaches again within seconds. The
    /// machine holds the only copy of the output, so it is kept for that caller
    /// under the same bound.
    pub(super) async fn wait_boat_subscribers(&self, cursor: u64, await_caller: bool) -> bool {
        let mut changed = self.changed.subscribe();
        self.begin_boat_drain(Duration::from_secs(60));
        let (deadline, cohort) = {
            let mut state = self.state.lock().unwrap();
            state.boat_cursor = state.boat_cursor.max(cursor);
            state.replaying = false;
            state.boat_drain.clone().unwrap()
        };
        self.changed.send_replace(());
        loop {
            {
                let mut state = self.state.lock().unwrap();
                let oldest = state
                    .subscribers
                    .iter()
                    .filter(|(id, cursor)| {
                        **cursor < state.floor && !state.subscriber_errors.contains_key(id)
                    })
                    .map(|(_, cursor)| *cursor)
                    .min();
                if let Some(cursor) = oldest
                    .filter(|_| !state.boat_drain_expired && tokio::time::Instant::now() < deadline)
                {
                    state.rewind = Some(state.rewind.map_or(cursor, |old| old.min(cursor)));
                }
                if state.rewind.is_some() && tokio::time::Instant::now() < deadline {
                    return false;
                }
                let behind: Vec<_> = cohort
                    .iter()
                    .filter_map(|id| {
                        state
                            .subscribers
                            .get(id)
                            .filter(|next| **next < cursor)
                            .map(|next| (*id, *next))
                    })
                    .collect();
                let absent = await_caller
                    && state.subscribers.is_empty()
                    && !state.boat_drain_expired
                    && tokio::time::Instant::now() < deadline;
                if behind.is_empty() && !absent {
                    return true;
                }
                if tokio::time::Instant::now() >= deadline {
                    for (id, next) in behind {
                        state.subscriber_errors.insert(id, format!(
                            "hosted replay ended while subscriber cursor {next} was behind terminal cursor {cursor}; query exec.status or exec.attach at u64::MAX"
                        ));
                    }
                    state.rewind = None;
                    drop(state);
                    self.changed.send_replace(());
                    return true;
                }
                if state.rewind.is_some() {
                    return false;
                }
            }
            tokio::select! {
                _ = changed.changed() => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }
        }
    }
}

impl Motor {
    /// Logs a failed hosted reattach. Most failures are retried by the follower,
    /// and logging those as a stopped job reads as if the job had ended. Only
    /// the failures the follower treats as final keep that wording.
    pub(super) fn log_reattach_failure(
        &self,
        id: Uuid,
        error: &crate::hosted::Error,
        hosted: bool,
        result_owner: bool,
        attempt: u32,
    ) {
        use crate::hosted::Error;
        let ends = matches!(error, Error::SandboxLost | Error::BrokerRefused)
            || (hosted && matches!(error, Error::Finished | Error::Released))
            // Without a result owner the follower gives up after three opens.
            || (hosted && !result_owner && attempt >= 3)
            || self.storage.job(id).is_some_and(|job| job.health_retired());
        if ends {
            self.log_hosted_failure(id, "reattach", error.code());
        } else {
            tracing::warn!(job_id = %id, step = "reattach", attempt, cause = error.code(),
                "hosted reattach failed; retrying");
        }
    }

    pub(super) fn retire_idle_hosted_result(
        &self,
        id: Uuid,
        now: u64,
        cause: &str,
        broker_finished: bool,
    ) -> io::Result<bool> {
        let owners = self.hosted_results.lock().unwrap();
        // Hold the owner's transport gate through the store write, not just the
        // liveness check: reconnects can use an Arc obtained before retirement.
        let state = owners.get(&id).map(|owner| owner.state.lock().unwrap());
        if state.as_ref().is_some_and(|state| state.live)
            || self
                .hosted_state(id)
                .is_some_and(|state| state.terminal.is_some())
        {
            return Ok(false);
        }
        self.storage
            .retire_hosted_job(id, cause, now, broker_finished)
    }

    pub(super) fn claim_hosted_result_transport(&self, id: Uuid, owner: &Owner) -> bool {
        let owners = self.hosted_results.lock().unwrap();
        if !owners
            .get(&id)
            .is_some_and(|current| std::ptr::eq(current.as_ref(), owner))
        {
            return false;
        }
        let mut state = owner.state.lock().unwrap();
        if self.storage.job(id).is_none_or(|job| job.health_retired()) {
            return false;
        }
        state.live = true;
        true
    }
}

impl Motor {
    pub(super) fn retire_failed_hosted_result(
        &self,
        id: Uuid,
        error: crate::hosted::Error,
        now: u64,
    ) -> io::Result<bool> {
        let expired = now >= self.hosted_result_deadline(id)?;
        let (cause, broker_finished) = match error {
            crate::hosted::Error::Finished => ("broker reports the job finished; no result reached ck-motor", true),
            crate::hosted::Error::AttachAuth if expired && self.is_refused_for_good(id) => ("host refused reattach with auth past the job's deadline; no result reached ck-motor", false),
            crate::hosted::Error::ReattachUnknown if expired => ("broker no longer knows the job past its deadline; no result reached ck-motor", true),
            _ => return Ok(false),
        };
        self.retire_idle_hosted_result(id, now, cause, broker_finished)
    }

    pub(super) fn hosted_result_deadline(&self, id: Uuid) -> io::Result<u64> {
        let route = self.hosted_state(id);
        if let Some(deadline) = route.as_ref().and_then(|state| state.reattach_deadline_s()) {
            return Ok(deadline.saturating_mul(1000));
        }
        let Some(mut job) = self.storage.job(id) else {
            return Ok(u64::MAX);
        };
        if route.is_none() {
            return Ok(health::deadline(id, &job));
        }
        // A missing lease deadline cannot leave hosted recovery unlimited. Only
        // here, cap an absent or unbounded health deadline at 48 hours after the
        // job ID was created; ordinary health keeps its no-timeout semantics.
        if job.health_deadline_ms == Some(u64::MAX) {
            job.health_deadline_ms = None;
        }
        let deadline = health::deadline(id, &job);
        if deadline != u64::MAX {
            return Ok(deadline);
        }
        // Some older IDs omit their creation time. Save one recovery-age timestamp
        // so restart cannot renew the 48-hour bound. This timestamp does not prove
        // that the runner supplied an execution result.
        let anchor = if let Some(anchor) = job.terminal_observed_at_ms {
            anchor
        } else {
            self.storage.terminal_observed(id)?;
            self.storage
                .job(id)
                .and_then(|job| job.terminal_observed_at_ms)
                .ok_or_else(|| io::Error::other("missing legacy recovery age anchor"))?
        };
        Ok(anchor.saturating_add(health::LEGACY_JOB_HORIZON_MS))
    }
}

#[cfg(test)]
#[path = "hosted_result_audit_tests.rs"]
mod audit_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verified_bundle_heartbeat_changes_hosted_status_from_uploading_to_queued() {
        let scratch = cortexkit_test_support::ScratchDir::new("hosted-owner-queue-status");
        let motor = Motor::with_connector(
            crate::Config::default(),
            &scratch,
            Arc::new(crate::hosted::tests::harness::NoSsh(
                std::sync::atomic::AtomicUsize::new(0),
            )),
        )
        .unwrap();
        let id = Uuid::now_v7();
        motor.storage.create(id, 60, None, None, false).unwrap();
        let mut route = crate::HostedJobState::new(&motor.config);
        route.mark_run_sent();
        motor.storage.hosted_route(id, route).unwrap();
        let owner = motor.reserve_hosted_result(id, 0);
        owner.publish(Ok(StreamRecord::Accepted(motor_protocol::Accepted::new(
            id, 0,
        ))));
        assert_eq!(motor.job_status(id).await.unwrap().state, "uploading");
        let blocker = motor_protocol::QueueBlocker {
            job_id: Uuid::now_v7(),
            started_ms: Some(1000),
            timeout_s: Some(7200),
        };
        owner.heartbeat(
            id,
            Some(0),
            Some(motor_protocol::QueueStatus {
                state: "queued".into(),
                waiting_on: Some("workspace owner".into()),
                blocker: Some(blocker.clone()),
                jobs_ahead: None,
            }),
        );
        owner.heartbeat(id, Some(0), None);
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.state, "queued");
        assert_eq!(status.waiting_on.as_deref(), Some("workspace owner"));
        assert_eq!(status.blocker, Some(blocker));
        owner.publish(Ok(StreamRecord::Started(motor_protocol::Started::new(
            0, 0, 2000,
        ))));
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.state, "running");
        assert!(status.waiting_on.is_none());
        assert!(status.blocker.is_none());
        motor.hosted_results.lock().unwrap().remove(&id);
        motor.close().await;
    }

    #[tokio::test]
    async fn lost_host_connection_reports_reconnecting_until_a_channel_or_terminal() {
        let scratch = cortexkit_test_support::ScratchDir::new("hosted-owner-reconnecting");
        let motor = Motor::with_connector(
            crate::Config::default(),
            &scratch,
            Arc::new(crate::hosted::tests::harness::NoSsh(
                std::sync::atomic::AtomicUsize::new(0),
            )),
        )
        .unwrap();
        let id = Uuid::now_v7();
        motor.storage.create(id, 60, None, None, false).unwrap();
        let mut route = crate::HostedJobState::new(&motor.config);
        route.mark_run_sent();
        motor.storage.hosted_route(id, route).unwrap();
        let owner = motor.reserve_hosted_result(id, 0);
        let blocker = motor_protocol::QueueBlocker {
            job_id: Uuid::now_v7(),
            started_ms: Some(1000),
            timeout_s: Some(7200),
        };
        owner.heartbeat(
            id,
            Some(0),
            Some(motor_protocol::QueueStatus {
                state: "queued".into(),
                waiting_on: Some("workspace owner".into()),
                blocker: Some(blocker.clone()),
                jobs_ahead: None,
            }),
        );

        // A queued job keeps its state; only the reason changes while the
        // host cannot be reached, and the host's reason returns with the link.
        owner.host_channel(false);
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.state, "queued");
        assert_eq!(
            status.waiting_on.as_deref(),
            Some(crate::hosted::RECONNECTING_LABEL)
        );
        assert!(status.blocker.is_none());
        owner.host_channel(true);
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.waiting_on.as_deref(), Some("workspace owner"));
        assert_eq!(status.blocker, Some(blocker));

        owner.publish(Ok(StreamRecord::Started(motor_protocol::Started::new(
            0, 0, 2000,
        ))));
        owner.host_channel(false);
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.state, "running");
        assert_eq!(
            status.waiting_on.as_deref(),
            Some(crate::hosted::RECONNECTING_LABEL)
        );

        // A stored terminal is the answer, even while no channel is open.
        motor
            .storage
            .hosted_update(id, |state| {
                state.terminal = Some(TerminalRecord::new(id, Outcome::Exit { code: 0 }, 0, 0, 0));
            })
            .unwrap();
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.state, "terminal");
        assert!(status.waiting_on.is_none());
        motor.hosted_results.lock().unwrap().remove(&id);
        motor.close().await;
    }

    #[tokio::test]
    async fn retirement_and_new_transport_claim_are_mutually_exclusive() {
        let scratch = cortexkit_test_support::ScratchDir::new("hosted-owner-retirement-claim");
        let motor = Motor::with_connector(
            crate::Config::default(),
            &scratch,
            Arc::new(crate::hosted::tests::harness::NoSsh(
                std::sync::atomic::AtomicUsize::new(0),
            )),
        )
        .unwrap();
        let id = Uuid::now_v7();
        motor.storage.create(id, 60, None, None, false).unwrap();
        let mut route = crate::HostedJobState::new(&motor.config);
        route.mark_run_sent();
        motor.storage.hosted_route(id, route).unwrap();
        let owner = motor.reserve_hosted_result(id, u64::MAX);
        owner.live(false);
        assert!(motor.claim_hosted_result_transport(id, &owner));
        assert!(!motor
            .retire_idle_hosted_result(id, u64::MAX, "expired", false)
            .unwrap());
        assert!(motor.storage.job(id).unwrap().local_terminal.is_none());
        owner.live(false);
        assert!(motor
            .retire_idle_hosted_result(id, u64::MAX, "expired", false)
            .unwrap());
        assert!(!motor.claim_hosted_result_transport(id, &owner));
        motor.hosted_results.lock().unwrap().remove(&id);
        motor.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn boat_finish_waits_only_for_terminal_time_subscribers_and_detach_unblocks_it() {
        let owner = Owner::new(0);
        owner.state.lock().unwrap().subscribers.insert(0, 7);
        let drain = tokio::spawn({
            let owner = owner.clone();
            async move { owner.wait_boat_subscribers(10, false).await }
        });
        tokio::task::yield_now().await;
        assert!(owner.state.lock().unwrap().boat_drain.is_some());
        assert!(!drain.is_finished());
        {
            let mut state = owner.state.lock().unwrap();
            state.subscribers.insert(1, 0);
            state.subscribers.remove(&0);
        }
        owner.changed.send_replace(());
        assert!(drain.await.unwrap());
        assert!(owner.state.lock().unwrap().subscriber_errors.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn boat_finish_bounds_lagging_subscriber_wait_to_sixty_seconds() {
        let owner = Owner::new(0);
        owner.state.lock().unwrap().subscribers.insert(0, 7);
        let drain = tokio::spawn({
            let owner = owner.clone();
            async move { owner.wait_boat_subscribers(10, false).await }
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(!drain.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(drain.await.unwrap());
        let state = owner.state.lock().unwrap();
        assert!(state.subscriber_errors[&0].contains("cursor 7"));
        assert!(state.subscriber_errors[&0].contains("terminal cursor 10"));
    }

    #[tokio::test(start_paused = true)]
    async fn boat_finish_keeps_the_output_for_a_caller_that_lost_its_connection() {
        // The collector alone follows from the end, so it holds no output.
        let owner = Owner::new(u64::MAX);
        let drain = tokio::spawn({
            let owner = owner.clone();
            async move { owner.wait_boat_subscribers(10, true).await }
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(13)).await;
        assert!(!drain.is_finished());
        owner.state.lock().unwrap().subscribers.insert(0, 7);
        owner.changed.send_replace(());
        assert!(
            !drain.await.unwrap(),
            "the output must be read again for the caller before the machine is released"
        );
        assert_eq!(owner.take_rewind(), Some(7));
    }

    #[tokio::test(start_paused = true)]
    async fn boat_finish_waits_at_most_a_minute_for_an_absent_caller() {
        let owner = Owner::new(u64::MAX);
        let start = tokio::time::Instant::now();
        assert!(owner.wait_boat_subscribers(10, true).await);
        assert_eq!(start.elapsed(), Duration::from_secs(60));
    }

    #[tokio::test(start_paused = true)]
    async fn boat_finish_without_subscribers_never_waits() {
        let owner = Owner::new(0);
        let start = tokio::time::Instant::now();
        assert!(owner.wait_boat_subscribers(10, false).await);
        assert_eq!(tokio::time::Instant::now(), start);
    }
}
