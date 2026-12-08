use super::*;
use motor_protocol::{QueueStatus, QueueStatusUpdates, WithdrawOutcome, QUEUE_MOVE_REASON};
use tokio::sync::{watch, Semaphore};

#[derive(Clone)]
enum Event {
    Queued(u64),
    Done(Box<TerminalRecord>),
}

#[derive(Clone, Copy)]
enum MoveReply {
    Withdrawn,
    Started,
    Lost,
}

pub(super) struct MoveQueue {
    pub(super) capable: bool,
    reports_order: bool,
    reply: MoveReply,
    jobs: Mutex<Vec<(Uuid, watch::Sender<Event>)>>,
    attached: Semaphore,
    pub(super) probes: Semaphore,
    withdrew: Semaphore,
}

impl MoveQueue {
    fn new(reply: MoveReply, capable: bool, reports_order: bool) -> Self {
        Self {
            capable,
            reports_order,
            reply,
            jobs: Mutex::default(),
            attached: Semaphore::new(0),
            probes: Semaphore::new(0),
            withdrew: Semaphore::new(0),
        }
    }

    pub(super) fn admit(&self, id: Uuid) {
        let mut jobs = self.jobs.lock().unwrap();
        let (state, _) = watch::channel(Event::Queued(1_000));
        assert!(jobs.iter().all(|(job, _)| *job != id));
        jobs.push((id, state));
    }

    fn job(&self, id: Uuid) -> watch::Sender<Event> {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .find(|(job, _)| *job == id)
            .unwrap()
            .1
            .clone()
    }

    fn queued(jobs: &[(Uuid, watch::Sender<Event>)]) -> impl Iterator<Item = Uuid> + '_ {
        jobs.iter()
            .filter_map(|(id, state)| matches!(*state.borrow(), Event::Queued(_)).then_some(*id))
    }

    pub(super) fn depth(&self) -> u32 {
        Self::queued(&self.jobs.lock().unwrap()).count() as u32
    }

    fn heartbeat(&self, id: Uuid, elapsed: u64) {
        self.job(id).send_replace(Event::Queued(elapsed));
    }

    fn finish(
        state: &watch::Sender<Event>,
        terminal: TerminalRecord,
        dispatches: &Mutex<DispatchLog>,
    ) {
        dispatches.lock().unwrap().finished(terminal.job_id);
        state.send_replace(Event::Done(Box::new(terminal)));
    }

    fn start_and_finish(&self, id: Uuid, dispatches: &Mutex<DispatchLog>) {
        Self::finish(
            &self.job(id),
            TerminalRecord::new(id, Outcome::Exit { code: 0 }, 1, 0, 0).with_ran(Ran::Remote),
            dispatches,
        );
    }

    pub(super) fn withdraw(
        &self,
        id: Uuid,
        reason: Option<RefusalReason>,
        dispatches: &Mutex<DispatchLog>,
    ) -> Option<WithdrawOutcome> {
        let move_reason = RefusalReason::Unknown(QUEUE_MOVE_REASON.into());
        let moving = reason.as_ref() == Some(&move_reason);
        let jobs = self.jobs.lock().unwrap();
        let state = &jobs.iter().find(|(job, _)| *job == id).unwrap().1;
        if moving {
            assert!(self.capable);
            let mut queued = Self::queued(&jobs);
            let eligible =
                queued.next() == Some(id) && (self.reports_order || queued.next().is_none());
            if !eligible {
                self.withdrew.add_permits(1);
                return Some(WithdrawOutcome::Started);
            }
        } else {
            assert_eq!(reason, None);
        }
        let reply = if moving && matches!(self.reply, MoveReply::Started) {
            Self::finish(
                state,
                TerminalRecord::new(id, Outcome::Exit { code: 0 }, 1, 0, 0).with_ran(Ran::Remote),
                dispatches,
            );
            Some(WithdrawOutcome::Started)
        } else {
            let reason = if moving {
                move_reason
            } else {
                RefusalReason::QueueWaitExceeded
            };
            Self::finish(
                state,
                TerminalRecord::new(id, Outcome::RefusedBeforeStart { reason }, 0, 0, 0)
                    .with_ran(Ran::None),
                dispatches,
            );
            if moving && matches!(self.reply, MoveReply::Lost) {
                None
            } else {
                Some(WithdrawOutcome::Withdrawn)
            }
        };
        self.withdrew.add_permits(1);
        reply
    }

    pub(super) async fn follow(
        &self,
        id: Uuid,
        peer: &mut tokio::io::DuplexStream,
        dispatches: &Mutex<DispatchLog>,
    ) {
        let mut state = self.job(id).subscribe();
        self.attached.add_permits(1);
        let (mut input, mut output) = tokio::io::split(peer);
        let send = async {
            let mut updates = QueueStatusUpdates::default();
            loop {
                let event = state.borrow_and_update().clone();
                match event {
                    Event::Queued(elapsed) => {
                        let jobs_ahead = if self.reports_order {
                            Self::queued(&self.jobs.lock().unwrap())
                                .position(|job| job == id)
                                .map(|n| n as u32)
                        } else {
                            None
                        };
                        let status = QueueStatus {
                            state: "queued".into(),
                            waiting_on: Some("permits".into()),
                            blocker: None,
                            jobs_ahead,
                        };
                        if write_frame_async(
                            &mut output,
                            &Frame::Heartbeat {
                                queue_wait_ms: Some(elapsed),
                                queue_status: updates.update(Some(status), elapsed),
                            },
                        )
                        .await
                        .is_err()
                        {
                            return;
                        }
                    }
                    Event::Done(terminal) => {
                        if terminal.ran == Some(Ran::Remote) {
                            let _ = write_frame_async(
                                &mut output,
                                &Frame::Started {
                                    job_id: id,
                                    seq: 0,
                                    queue_wait_ms: 1_000,
                                    started_at_ms: 1,
                                    path_mapping: None,
                                },
                            )
                            .await;
                        }
                        let _ = write_frame_async(&mut output, &Frame::Terminal(*terminal)).await;
                        return;
                    }
                }
                if state.changed().await.is_err() {
                    return;
                }
            }
        };
        let receive = async {
            loop {
                match read_frame_async(&mut input).await {
                    Ok(Some(Frame::Heartbeat { .. })) => {}
                    Ok(Some(Frame::Withdraw {
                        job_id,
                        reason,
                        spill: false,
                    })) => {
                        assert_eq!(job_id, id);
                        assert_eq!(
                            self.withdraw(id, reason, dispatches),
                            Some(WithdrawOutcome::Withdrawn)
                        );
                    }
                    Ok(None) | Err(_) => return,
                    other => panic!("unexpected frame on queued job stream: {other:?}"),
                }
            }
        };
        tokio::select! { _ = send => {}, _ = receive => {} }
    }
}

fn setup(
    f: &Fixture,
    reply: MoveReply,
    capable: bool,
) -> (Arc<RoutingPeer>, Arc<MoveQueue>, Config, Motor) {
    setup_with_queue(f, Arc::new(MoveQueue::new(reply, capable, capable)))
}

fn setup_with_queue(
    f: &Fixture,
    queue: Arc<MoveQueue>,
) -> (Arc<RoutingPeer>, Arc<MoveQueue>, Config, Motor) {
    let mut peer = RoutingPeer::new(f);
    Arc::get_mut(&mut peer).unwrap().move_queue = Some(queue.clone());
    peer.ally_behavior.store(5, Ordering::SeqCst);
    let config = ordered(f.config.clone());
    let motor = peer.motor(config.clone());
    (peer, queue, config, motor)
}

async fn wait(semaphore: &Semaphore, event: &str) {
    tokio::time::timeout(Duration::from_secs(5), semaphore.acquire())
        .await
        .unwrap_or_else(|_| panic!("no {event}"))
        .unwrap()
        .forget();
}

async fn submit(f: &Fixture, motor: &Motor, queue: &MoveQueue, budget: u64) -> crate::JobStream {
    let mut request = f
        .request("true")
        .with_platform(Platform::Windows)
        .with_progress(true);
    request.queue_wait_limit_s = Some(budget);
    let stream = motor.run(request).unwrap();
    wait(&queue.attached, "queued attachment").await;
    stream
}

async fn collect_done(stream: crate::JobStream) -> Vec<StreamRecord> {
    tokio::time::timeout(Duration::from_secs(10), collect(stream))
        .await
        .expect("job did not finish")
}

fn assert_refused(records: &[StreamRecord], id: Uuid, reason: RefusalReason) {
    assert!(matches!(records.last(), Some(StreamRecord::Terminal(t))
        if t.job_id == id && t.ran == Some(Ran::None)
        && t.outcome == (Outcome::RefusedBeforeStart { reason })));
}

async fn refresh_until<T>(queue: &MoveQueue, ids: &[Uuid], until: impl Future<Output = T>) -> T {
    let start = tokio::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tokio::pin!(until);
    loop {
        tokio::select! {
            biased;
            done = &mut until => return done,
            _ = tick.tick() => {
                for &id in ids {
                    queue.job(id).send_if_modified(|current| {
                        if let Event::Queued(elapsed) = current {
                            *elapsed = 1_000 + start.elapsed().as_millis() as u64;
                            true
                        } else {
                            false
                        }
                    });
                }
            }
        }
    }
}

#[tokio::test]
async fn sole_queued_windows_job_moves_and_keeps_its_caller_id() {
    let f = Fixture::new(Cut::None, 28).await;
    let (peer, queue, _, motor) = setup(&f, MoveReply::Withdrawn, true);
    let mut request = f
        .request("true")
        .with_platform(Platform::Windows)
        .with_progress(true);
    request.queue_wait_limit_s = Some(30);
    request.submission_key = Some("queue-move:submission-0001".into());
    let stream = motor
        .submit_agent(request.clone(), None, "caller")
        .await
        .unwrap();
    wait(&queue.attached, "queued attachment").await;
    let id = stream.job_id;
    peer.ally_behavior.store(18, Ordering::SeqCst);
    let records = refresh_until(&queue, &[id], collect_done(stream)).await;
    assert!(matches!(records.last(), Some(StreamRecord::Terminal(t))
        if t.job_id == id && t.outcome == Outcome::Exit { code: 0 }));
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, StreamRecord::Accepted(a) if a.job_id == id))
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(r, StreamRecord::Progress(p)
        if p.detail() == Some("queued job moved to ally")))
            .count(),
        1
    );
    let replay = motor.submit_agent(request, None, "caller").await.unwrap();
    let replay = collect_done(replay).await;
    let Some(StreamRecord::Accepted(accepted)) = replay.first() else {
        panic!("expected a replayed Accepted: {replay:?}");
    };
    assert!(accepted.attached);
    assert_eq!(accepted.job_id, id);
    assert_eq!(
        serde_json::to_value(&accepted.placement).unwrap(),
        json!({"provider": "first_party", "host": "ally"})
    );
    let original = records.iter().find_map(|record| match record {
        StreamRecord::Accepted(accepted) => Some(accepted),
        _ => None,
    });
    assert_eq!(
        serde_json::to_value(&original.unwrap().placement).unwrap(),
        json!({"provider": "first_party", "host": "build-server"})
    );
    let dispatches = peer.dispatches.lock().unwrap();
    assert!(
        matches!(dispatches.runs.as_slice(), [(caller, original, last), (same, next, first)]
        if *caller == id && same == caller && *original == id && next != original
        && last == "windows" && first == "ally-windows")
    );
    let new_id = dispatches.runs[1].1;
    assert!(peer
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|f| matches!(f, Frame::Run(r)
        if r.job_id == new_id && (1..=30).contains(&r.queue_wait_limit_s))));
}

#[tokio::test]
async fn queued_windows_memory_job_never_moves_to_a_small_runner() {
    let f = Fixture::new(Cut::None, 28).await;
    let mut peer = RoutingPeer::new(&f);
    let queue = Arc::new(MoveQueue::new(MoveReply::Withdrawn, true, true));
    Arc::get_mut(&mut peer).unwrap().move_queue = Some(queue.clone());
    peer.ally_behavior.store(5, Ordering::SeqCst);
    let motor = peer.motor(ordered_with_memory(&f, &peer, Some(16_384), Some(16_384)));
    let mut request = windows_memory_request(&f);
    request.queue_wait_limit_s = Some(5);
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    wait(&queue.attached, "queued attachment").await;
    // The formerly busy runner is now free, but has restarted with a smaller VM.
    peer.job_vm_memory_mib
        .lock()
        .unwrap()
        .insert("ally-windows".into(), 8192);
    peer.ally_behavior.store(18, Ordering::SeqCst);
    let records = refresh_until(&queue, &[id], collect_done(stream)).await;
    assert_refused(&records, id, RefusalReason::QueueWaitExceeded);
    assert_eq!(
        peer.dispatches.lock().unwrap().runs,
        [(id, id, String::from("windows"))]
    );
    assert!(!peer.frames.lock().unwrap().iter().any(|frame| matches!(frame,
        Frame::Withdraw { reason: Some(RefusalReason::Unknown(reason)), .. } if reason == QUEUE_MOVE_REASON
    )));
    assert!(
        peer.visits
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.instance == "ally-windows")
            .count()
            > 2,
        "must probe the earlier runner after queue admission"
    );
}

#[tokio::test]
async fn windows_move_racing_start_leaves_job_in_place_and_releases_permit() {
    let f = Fixture::new(Cut::None, 28).await;
    let (peer, queue, _, motor) = setup(&f, MoveReply::Started, true);
    let stream = submit(&f, &motor, &queue, 30).await;
    let id = stream.job_id;
    peer.ally_behavior.store(18, Ordering::SeqCst);
    let records = refresh_until(&queue, &[id], collect_done(stream)).await;
    assert!(matches!(records.last(), Some(StreamRecord::Terminal(t))
        if t.job_id == id && t.ran == Some(Ran::Remote)));
    assert!(records
        .iter()
        .all(|r| !matches!(r, StreamRecord::Progress(p)
        if p.detail() == Some("queued job moved to ally"))));
    let next = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    let next_id = next.job_id;
    collect_done(next).await;
    assert_eq!(
        peer.dispatches.lock().unwrap().runs,
        vec![
            (id, id, "windows".into()),
            (next_id, next_id, "ally-windows".into()),
        ]
    );
}

#[tokio::test]
async fn queued_windows_jobs_leave_a_free_earlier_runner_alone_while_more_than_one_waits() {
    // The head belongs to another client and sends no move requests. Neither
    // job behind it should connect to a runner or reserve the free earlier slot.
    let f = Fixture::new(Cut::None, 28).await;
    let (peer, queue, _, motor) = setup(&f, MoveReply::Withdrawn, true);
    queue.admit(Uuid::now_v7());
    let first = submit(&f, &motor, &queue, 30).await;
    let second = submit(&f, &motor, &queue, 30).await;
    let ids = [first.job_id, second.job_id];
    let visits = || {
        peer.visits
            .lock()
            .unwrap()
            .iter()
            .filter(|v| ids.contains(&v.id))
            .count()
    };
    peer.ally_behavior.store(18, Ordering::SeqCst);
    let before = visits();
    refresh_until(&queue, &ids, tokio::time::sleep(Duration::from_secs(3))).await;
    assert_eq!(
        visits(),
        before,
        "a job behind the head opened a runner for a move"
    );
    assert_eq!(queue.probes.available_permits(), 0);
    assert_eq!(queue.withdrew.available_permits(), 0);
    let next = motor
        .run(f.request("true").with_platform(Platform::Windows))
        .unwrap();
    let next_id = next.job_id;
    refresh_until(&queue, &ids, collect_done(next)).await;
    assert!(peer.dispatches.lock().unwrap().runs.contains(&(
        next_id,
        next_id,
        String::from("ally-windows")
    )));
}

#[tokio::test]
async fn windows_queue_moves_jobs_in_reported_order_without_status_probes() {
    let f = Fixture::new(Cut::None, 28).await;
    let (peer, queue, _, motor) = setup(&f, MoveReply::Withdrawn, true);
    let first = submit(&f, &motor, &queue, 30).await;
    let second = submit(&f, &motor, &queue, 30).await;
    let (first_id, second_id) = (first.job_id, second.job_id);
    let first_earlier_visits = || {
        peer.visits
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.id == first_id && v.instance == "ally-windows")
            .count()
    };
    // Consume the head's first status while the earlier runner is busy. A
    // later heartbeat omits the unchanged status but must still allow a move.
    let before = first_earlier_visits();
    refresh_until(&queue, &[first_id, second_id], async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while first_earlier_visits() == before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the head did not probe the busy earlier runner");
    })
    .await;
    assert_eq!(queue.depth(), 2);
    peer.ally_behavior.store(18, Ordering::SeqCst);
    let first_records = refresh_until(&queue, &[first_id], collect_done(first)).await;
    assert!(
        matches!(first_records.last(), Some(StreamRecord::Terminal(t))
        if t.job_id == first_id && t.outcome == Outcome::Exit { code: 0 })
    );
    assert_eq!(queue.depth(), 1, "the second job is still queued");
    assert_eq!(queue.withdrew.available_permits(), 1);

    let second_records = refresh_until(&queue, &[second_id], collect_done(second)).await;
    assert!(
        matches!(second_records.last(), Some(StreamRecord::Terminal(t))
        if t.job_id == second_id && t.outcome == Outcome::Exit { code: 0 })
    );
    assert_eq!(queue.depth(), 0);
    assert_eq!(queue.withdrew.available_permits(), 2);
    assert_eq!(queue.probes.available_permits(), 0, "no own-runner probes");
    let dispatches = peer.dispatches.lock().unwrap();
    assert!(matches!(
        dispatches.runs.as_slice(),
        [(_, _, last1), (_, _, last2), (moved1, _, earlier1), (moved2, _, earlier2)]
        if last1 == "windows" && last2 == "windows"
        && *moved1 == first_id && *moved2 == second_id
        && earlier1 == "ally-windows" && earlier2 == "ally-windows"
    ));
}

#[tokio::test]
async fn neither_windows_job_moves_until_only_one_is_pending() {
    let f = Fixture::new(Cut::None, 28).await;
    let (peer, queue, _, motor) = setup_with_queue(
        &f,
        Arc::new(MoveQueue::new(MoveReply::Withdrawn, true, false)),
    );
    let first = submit(&f, &motor, &queue, 30).await;
    let second = submit(&f, &motor, &queue, 30).await;
    let (first_id, second_id) = (first.job_id, second.job_id);
    peer.ally_behavior.store(18, Ordering::SeqCst);
    refresh_until(&queue, &[first_id, second_id], async {
        wait(&queue.probes, "first multi-job status probe").await;
        wait(&queue.probes, "second multi-job status probe").await;
    })
    .await;
    assert_eq!(queue.withdrew.available_permits(), 0);
    assert_eq!(peer.dispatches.lock().unwrap().runs.len(), 2);
    queue.start_and_finish(first_id, &peer.dispatches);
    collect_done(first).await;
    refresh_until(&queue, &[second_id], collect_done(second)).await;
    let dispatches = peer.dispatches.lock().unwrap();
    assert!(
        matches!(dispatches.runs.as_slice(), [_, _, (caller, _, instance)]
        if *caller == second_id && instance == "ally-windows")
    );
}

#[tokio::test]
async fn restart_without_move_reply_reattaches_to_withdrawn_job() {
    let f = Fixture::new(Cut::None, 28).await;
    let (peer, queue, config, motor) = setup(&f, MoveReply::Lost, true);
    let stream = submit(&f, &motor, &queue, 30).await;
    let id = stream.job_id;
    peer.ally_behavior.store(18, Ordering::SeqCst);
    refresh_until(
        &queue,
        &[id],
        wait(&queue.withdrew, "unacknowledged withdrawal"),
    )
    .await;
    let stored = crate::storage::durable_value(&peer.module_state).unwrap();
    assert_eq!(
        stored["jobs"][id.to_string()]["windows_runner"]["name"],
        "build-server"
    );
    drop(stream);
    motor.close().await;
    let motor = peer.motor(config);
    let records = collect_done(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_refused(
        &records,
        id,
        RefusalReason::Unknown(QUEUE_MOVE_REASON.into()),
    );
    assert_eq!(
        peer.dispatches.lock().unwrap().runs,
        vec![(id, id, "windows".into())]
    );
}

#[tokio::test]
async fn windows_queue_deadline_withdrawal_remains_queue_wait_exceeded() {
    let f = Fixture::new(Cut::None, 28).await;
    let (peer, queue, _, motor) = setup(&f, MoveReply::Withdrawn, true);
    let stream = submit(&f, &motor, &queue, 2).await;
    let id = stream.job_id;
    queue.heartbeat(id, 2_000);
    let records = collect_done(stream).await;
    assert_refused(&records, id, RefusalReason::QueueWaitExceeded);
    assert_eq!(queue.withdrew.available_permits(), 1);
    assert_eq!(peer.dispatches.lock().unwrap().runs.len(), 1);
}

#[tokio::test]
async fn legacy_windows_queue_owner_never_receives_a_move_request() {
    let f = Fixture::new(Cut::None, 28).await;
    let (peer, queue, _, motor) = setup(&f, MoveReply::Withdrawn, false);
    let stream = submit(&f, &motor, &queue, 2).await;
    let id = stream.job_id;
    peer.ally_behavior.store(18, Ordering::SeqCst);
    let records = collect_done(stream).await;
    assert_refused(&records, id, RefusalReason::QueueWaitExceeded);
    assert_eq!(queue.withdrew.available_permits(), 1);
    assert_eq!(peer.dispatches.lock().unwrap().runs.len(), 1);
}
