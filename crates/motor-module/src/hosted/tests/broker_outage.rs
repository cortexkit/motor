use super::*;
use crate::hosted::boat_tests::committed_repo;
use crate::hosted_salt::tests::motor as test_motor;
use tokio::{net::TcpSocket, task::JoinSet};

/// A reserved port that refuses connections until somebody listens there.
pub(crate) fn closed_port() -> TcpSocket {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    socket
}

/// Reserve the broker's port without listening, then forward to the real fake
/// broker after recovery. Connections fail at TCP connect, not as HTTP refusals.
pub(crate) struct Outage {
    pub(crate) url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Outage {
    pub(crate) fn new(target: &str, recovery: Option<Duration>) -> Self {
        let target = target.strip_prefix("http://").unwrap();
        Self::on(closed_port(), target, recovery)
    }

    /// The same on a port of [`closed_port`].
    pub(crate) fn on(socket: TcpSocket, target: &str, recovery: Option<Duration>) -> Self {
        let url = format!("http://{}", socket.local_addr().unwrap());
        let target = target.to_owned();
        let task = tokio::spawn(async move {
            match recovery {
                Some(delay) => tokio::time::sleep(delay).await,
                None => std::future::pending::<()>().await,
            }
            let listener = socket.listen(16).unwrap();
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut incoming, _) = accepted.unwrap();
                        let target = target.clone();
                        connections.spawn(async move {
                            let mut outgoing = tokio::net::TcpStream::connect(target).await.unwrap();
                            let _ = tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await;
                        });
                    }
                    Some(result) = connections.join_next() => { result.unwrap(); }
                }
            }
        });
        Self { url, task }
    }
}

impl Drop for Outage {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) async fn terminal_and_progress(
    mut stream: crate::JobStream,
) -> (TerminalRecord, Vec<Progress>) {
    let mut progress = Vec::new();
    while let Some(record) = stream.records.recv().await {
        match record.unwrap() {
            StreamRecord::Progress(record) => progress.push(record),
            StreamRecord::Terminal(record) => return (record, progress),
            _ => {}
        }
    }
    panic!("stream ended without a terminal");
}

// Paused Tokio time must not auto-advance while storage or the broker fixture
// is doing real I/O. A blocking task holds the clock until its sender drops.
pub(super) fn hold_clock() -> std::sync::mpsc::Sender<()> {
    let (release, held) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || {
        let _ = held.recv();
    });
    release
}

pub(super) async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !ready() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(5)))
            .await
            .unwrap();
    }
}

// Windows takes two seconds to refuse a connection to a closed local port, which
// is longer than the times measured here.
#[cfg(unix)]
#[tokio::test]
async fn broker_connect_outage_recovers_and_runs_with_placement_progress() {
    let h = Harness::new(Behavior::CompleteRun).await;
    let outage = Outage::new(&h.route.broker_url, Some(Duration::from_secs(3)));
    let (scratch, repo) = committed_repo();
    let mut config = h.config();
    config.broker_url = Some(outage.url.clone());
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    let started = tokio::time::Instant::now();
    let stream = motor
        .run(Harness::request(&repo).with_progress(true))
        .unwrap();
    let id = stream.job_id;
    let (terminal, progress) =
        tokio::time::timeout(Duration::from_secs(20), terminal_and_progress(stream))
            .await
            .expect("placement must recover when the broker becomes reachable");
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert!(progress
        .iter()
        .any(|p| { p.phase() == &ProgressPhase::PlacementWait && p.phase_elapsed_ms() >= 2_000 }));
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
    let state = motor.hosted_state(id).unwrap();
    assert_eq!(state.placement_attempts, 1);
    let bodies = h.lease_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0],
        serde_json::to_vec(&state.lease_request.unwrap()).unwrap()
    );
}

async fn exhaust_outage(queue_wait_s: u64, expected_wait_s: u64) {
    let h = Harness::new(Behavior::CompleteRun).await;
    let outage = Outage::new(&h.route.broker_url, None);
    let (scratch, repo) = committed_repo();
    let mut config = h.config();
    config.broker_url = Some(outage.url.clone());
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config, &scratch.0.join("state"), ssh.clone()).unwrap();
    let mut request = Harness::request(&repo);
    request.queue_wait_limit_s = Some(queue_wait_s);
    let started = tokio::time::Instant::now();
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    let (terminal, _) = tokio::time::timeout(
        Duration::from_secs(expected_wait_s + 10),
        terminal_and_progress(stream),
    )
    .await
    .expect("an unreachable broker must not outlive the retry bound");
    assert!(started.elapsed() >= Duration::from_secs(expected_wait_s));
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::Unreachable
        }
    );
    let expected_detail = if queue_wait_s == expected_wait_s {
        "hosted_broker_unreachable; queue wait expired; final_cause=hosted_broker_unreachable; last_response=hosted_broker_unreachable"
    } else {
        "hosted_broker_unreachable"
    };
    assert_eq!(terminal.refusal_detail(), Some(expected_detail));
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(motor.hosted_state(id).unwrap().placement_attempts, 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn broker_connect_outage_exhausts_sixty_second_bound() {
    exhaust_outage(120, 60).await;
}

#[tokio::test]
async fn broker_connect_outage_is_capped_by_queue_budget() {
    exhaust_outage(3, 3).await;
}

// Windows takes two seconds to refuse a connection to a closed local port, which
// is longer than the times measured here.
#[cfg(unix)]
#[tokio::test]
async fn broker_connect_outage_cancel_interrupts_backoff() {
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    let outage = Outage::new(&h.route.broker_url, None);
    let (scratch, repo) = committed_repo();
    let mut config = h.config();
    config.broker_url = Some(outage.url.clone());
    let motor = test_motor(
        config,
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !logs.text().contains("hosted broker transport retry wait") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the request must enter transport backoff");
    let started = tokio::time::Instant::now();
    let (terminal, _) = tokio::time::timeout(Duration::from_millis(500), async {
        motor.cancel(CancelRequest::new(id)).await.unwrap();
        terminal_and_progress(stream).await
    })
    .await
    .expect("cancellation must interrupt the one-second backoff");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(terminal.outcome, Outcome::Cancelled);
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
}

fn short_http_timeout(mut client: Client) -> Client {
    let http = crate::hosted::http_client_builder()
        .timeout(Duration::from_millis(250))
        .build()
        .unwrap();
    client.http = Some(http);
    client
}

#[tokio::test]
async fn lease_timeout_retries_the_exact_stored_body() {
    let h = Harness::new(Behavior::Normal).await;
    h.unanswered_lease.store(1, Ordering::SeqCst);
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let storage = stored(&scratch, id, h.route.clone());
    let client = short_http_timeout(Client::new(h.route.clone()));
    let (_, lease) = client
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .unwrap();
    assert_eq!(lease.job_id, id.to_string());
    let bodies = h.lease_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[0], bodies[1],
        "a timeout must not change the lease hash"
    );
    let state = storage.job(id).unwrap().hosted.unwrap();
    assert_eq!(
        bodies[0],
        serde_json::to_vec(&state.lease_request.unwrap()).unwrap()
    );
    assert_eq!(state.placement_attempts, 1);
}

#[tokio::test]
async fn broker_500_retries_the_same_booking_without_another_placement_attempt() {
    let h = Harness::new(Behavior::Normal).await;
    h.lease_replies
        .lock()
        .unwrap()
        .push_back((500, serde_json::json!({"error":"internal"}), ""));
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let storage = stored(&scratch, id, h.route.clone());
    let (_, lease) = Client::new(h.route.clone())
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .unwrap();

    let state = storage.job(id).unwrap().hosted.unwrap();
    assert_eq!(
        state.placement_attempts, 1,
        "HTTP 500 must not cost a placement attempt"
    );
    assert_eq!(lease.job_id, id.to_string());
    assert_eq!(h.tokens.load(Ordering::SeqCst), 1);
    let body = serde_json::to_vec(&state.lease_request.unwrap()).unwrap();
    assert_eq!(*h.lease_bodies.lock().unwrap(), [body.clone(), body]);
}

#[tokio::test(start_paused = true)]
async fn broker_500_outage_exhausts_sixty_second_bound() {
    let _clock = hold_clock();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.broker.lock().unwrap().knobs.refusal = Some((500, "internal".into()));
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let mut request = Harness::request(&repo);
    request.queue_wait_limit_s = Some(120);
    let started = tokio::time::Instant::now();
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(terminal_and_progress(stream));

    let retry_waits_s = [1, 2, 4, 8, 8, 8, 8, 8, 8, 5];
    for (i, wait_s) in retry_waits_s.into_iter().enumerate() {
        until("broker transport retry sleep", || {
            job.is_finished()
                || logs
                    .text()
                    .matches("hosted broker transport retry wait")
                    .count()
                    > i
        })
        .await;
        assert!(!job.is_finished(), "the broker retry window ended early");
        assert_eq!(h.lease_bodies.lock().unwrap().len(), i + 1);
        if i + 1 == retry_waits_s.len() {
            tokio::time::advance(Duration::from_millis(59_999) - started.elapsed()).await;
            assert!(!job.is_finished(), "the broker retry window is still open");
            tokio::time::advance(Duration::from_millis(2)).await;
        } else {
            tokio::time::advance(Duration::from_secs(wait_s) + Duration::from_millis(1)).await;
        }
    }

    until("terminal after broker retry exhaustion", || {
        job.is_finished()
    })
    .await;
    let (terminal, _) = job.await.unwrap();
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::Unreachable
        }
    );
    assert_eq!(
        terminal.refusal_detail.as_deref(),
        Some("hosted_broker_unreachable")
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(motor.hosted_state(id).unwrap().placement_attempts, 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert_eq!(h.lease_bodies.lock().unwrap().len(), retry_waits_s.len());
    let logged_attempts = logs
        .text()
        .lines()
        .filter(|line| {
            line.contains(" INFO ")
                && line.contains("http_status=500")
                && line.contains("broker_code=internal")
                && line.contains("transport_error=true")
        })
        .count();
    assert_eq!(logged_attempts, retry_waits_s.len());
}

type Job = tokio::task::JoinHandle<(TerminalRecord, Vec<Progress>)>;

/// A job that got `first` as its first answer from a broker that fails from then
/// on. Returns once the job has noticed.
async fn job_in_line(
    h: &Harness,
    logs: &crate::logging::Captured,
    first: serde_json::Value,
    queue_wait_s: u64,
) -> (crate::Motor, Uuid, Job, Scratch) {
    h.lease_replies.lock().unwrap().push_back((503, first, "1"));
    h.broker.lock().unwrap().knobs.refusal = Some((500, "internal".into()));
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let mut request = Harness::request(&repo).with_progress(true);
    request.queue_wait_limit_s = Some(queue_wait_s);
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(terminal_and_progress(stream));
    until("the broker's first answer", || {
        logs.text().contains("hosted broker retry wait")
    })
    .await;
    tokio::time::advance(Duration::from_millis(1_001)).await;
    outage_waits(logs, 1).await;
    (motor, id, job, scratch)
}

async fn outage_waits(logs: &crate::logging::Captured, count: usize) {
    until("a wait for a broker that doesn't answer", || {
        logs.text().matches("hosted broker outage wait").count() >= count
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_job_in_line_outlasts_five_minutes_without_the_broker() {
    let _clock = hold_clock();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    let no_room = serde_json::json!({"error":"no_capacity"});
    let (motor, id, job, _scratch) = job_in_line(&h, &logs, no_room, 3_600).await;

    // The pauses grow to 30 seconds and stay there.
    let pauses = [1, 2, 4, 8, 16, 30, 30, 30, 30, 30, 30, 30, 30, 30];
    for (asked, pause) in pauses.into_iter().enumerate() {
        outage_waits(&logs, asked + 1).await;
        assert!(!job.is_finished(), "the outage ended the job");
        assert_eq!(h.lease_bodies.lock().unwrap().len(), asked + 2);
        let waiting = motor.job_status(id).await.unwrap().waiting_on.unwrap();
        assert!(
            waiting.starts_with("CortexKit (can't be reached since ") && waiting.ends_with(" UTC)"),
            "{waiting}"
        );
        if asked + 1 == pauses.len() {
            // The wall clock hardly moved, as in a computer that sleeps. So this
            // is what the store has as really waited, some minutes old at most.
            let saved = motor.hosted_state(id).unwrap().queue_budget.unwrap();
            let left_ms = saved.left_ms(3_600, crate::storage::now_ms());
            let waited_ms = pauses[..asked].iter().sum::<u64>() * 1_000;
            assert!(left_ms <= 3_600_000 - (waited_ms - 180_000), "{left_ms}");
            h.broker.lock().unwrap().knobs.refusal = None;
        }
        tokio::time::advance(Duration::from_millis(pause * 1_000 + 1)).await;
    }
    until("the job's end without more waiting", || job.is_finished()).await;
    let (terminal, progress) = job.await.unwrap();
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
    assert!(progress.iter().any(|record| {
        record.detail().is_some_and(|detail| {
            detail.starts_with("waiting for CortexKit (can't be reached since ")
        })
    }));
    let outage_s = pauses.iter().sum::<u64>();
    assert!(outage_s > 270);
    // Its queue key kept its place, and the outage counted as waiting.
    let queue_keys: Vec<_> = h
        .lease_bodies
        .lock()
        .unwrap()
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body).unwrap()["queue_key"].clone())
        .collect();
    assert_eq!(queue_keys, vec![serde_json::json!(id); pauses.len() + 2]);
    assert!(h.frames.lock().unwrap().iter().any(|frame| {
        matches!(frame, Frame::Run(run) if run.queue_wait_limit_s <= 3_600 - outage_s)
    }));
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_job_in_line_outlasts_a_booking_that_the_broker_gave_up() {
    let _clock = hold_clock();
    for code in ["job_finished", "job_released"] {
        let logs = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(logs.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        let no_room = serde_json::json!({"error":"no_capacity"});
        let (motor, id, job, _scratch) = job_in_line(&h, &logs, no_room, 3_600).await;
        // The unanswered request got a server. Nobody used it for too long.
        h.lease_replies
            .lock()
            .unwrap()
            .push_back((409, serde_json::json!({"error":code}), ""));
        h.broker.lock().unwrap().knobs.refusal = None;
        tokio::time::advance(Duration::from_millis(1_001)).await;
        until("the job's end without more waiting", || job.is_finished()).await;
        let (terminal, _) = job.await.unwrap();
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        assert_eq!(terminal.job_id, id);
        let bodies = crate::motor::pinned_routing_tests::lease_bodies(&h);
        assert_eq!(bodies.len(), 4);
        for body in &bodies {
            assert_eq!(body["queue_key"], serde_json::json!(id), "{code}");
        }
        for body in &bodies[..3] {
            assert_eq!(body["job_id"], serde_json::json!(id), "{code}");
        }
        assert_ne!(bodies[3]["job_id"], serde_json::json!(id), "{code}");
        // It cost the job none of its attempts at a server.
        assert_eq!(motor.hosted_state(id).unwrap().placement_attempts, 1);
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
        assert!(logs.text().contains("the broker gave up the booking"));
    }
}

#[tokio::test]
async fn a_booking_that_ended_before_its_first_request_ends_the_job() {
    let h = Harness::new(Behavior::Normal).await;
    h.lease_replies.lock().unwrap().push_back((
        409,
        serde_json::json!({"error":"job_finished"}),
        "",
    ));
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let storage = stored(&scratch, id, h.route.clone());
    let error = Client::new(h.route.clone())
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .err();
    assert_eq!(error, Some(Error::Finished));
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_outage_ends_a_job_in_line_only_with_its_queue_limit() {
    let _clock = hold_clock();
    for first in [
        serde_json::json!({"error":"no_capacity"}),
        // The clock stands still for a busy checkout, but not while nobody can
        // say whether it still is busy.
        serde_json::json!({"error":"no_capacity", "reason":"workspace_busy"}),
    ] {
        let logs = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(logs.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        let started = tokio::time::Instant::now();
        let (_motor, _, job, _scratch) = job_in_line(&h, &logs, first, 100).await;
        for (asked, pause) in [1, 2, 4, 8, 16, 30, 30].into_iter().enumerate() {
            outage_waits(&logs, asked + 1).await;
            assert!(!job.is_finished(), "the outage ended the job");
            tokio::time::advance(Duration::from_millis(pause * 1_000 + 1)).await;
        }
        outage_waits(&logs, 8).await;
        assert!(started.elapsed() < Duration::from_secs(100));
        tokio::time::advance(Duration::from_secs(10)).await;
        until("the end of the queue-wait limit", || job.is_finished()).await;
        let (terminal, _) = job.await.unwrap();
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::Unreachable
            }
        );
        assert_eq!(terminal.ran, Some(Ran::None));
        let detail = terminal.refusal_detail().unwrap();
        assert!(detail.starts_with("hosted_broker_unreachable; queue wait expired"));
        assert!(detail.contains("; can't be reached since "), "{detail}");
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn rebook_timeout_replays_only_the_fresh_lease_body() {
    let first = Harness::with_host(Behavior::Refuse("host_full"), "first-host").await;
    let second = Harness::with_host(Behavior::Normal, "second-host").await;
    first.unanswered_lease.store(2, Ordering::SeqCst);
    first
        .lease_hosts
        .lock()
        .unwrap()
        .extend([first.broker.clone(), second.broker.clone()]);
    let scratch = Scratch::new();
    let id = Uuid::now_v7();
    let route = HostedJobState {
        fleet_routed: true,
        ..first.route.clone()
    };
    let storage = stored(&scratch, id, route.clone());
    let client = short_http_timeout(Client::new(route));
    let (_, lease) = client
        .run(id, &Harness::request(&scratch.0), &storage)
        .await
        .unwrap();
    assert_eq!(lease.placement.host, "second-host");
    let bodies = first.lease_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert_ne!(bodies[0], bodies[1]);
    assert_eq!(
        bodies[1], bodies[2],
        "timeouts replay the exact current body"
    );
    let fresh: LeaseRequest = serde_json::from_slice(&bodies[1]).unwrap();
    assert_ne!(fresh.job_id, id.to_string());
    assert_eq!(lease.job_id, fresh.job_id);
    assert_eq!(first.tokens.load(Ordering::SeqCst), 1);
    assert_eq!(second.tokens.load(Ordering::SeqCst), 1);
    assert!(!first
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.ends_with("/replace")));
}

#[tokio::test]
async fn broker_server_errors_map_to_transport_only_on_lease_paths() {
    for (status, reply, path, expected) in [
        (
            502,
            serde_json::json!({"error":"bad_request"}),
            "/v1/leases/job/replace",
            Error::BrokerTransport,
        ),
        (
            504,
            serde_json::json!({}),
            "/v1/leases/job/reattach",
            Error::BrokerTransport,
        ),
        (
            503,
            serde_json::json!({}),
            "/v1/leases/job/release",
            Error::BrokerTransport,
        ),
        (
            500,
            serde_json::json!({"error":"internal"}),
            "/v1/leases/job/finish",
            Error::Broker,
        ),
    ] {
        let http = super::super::test_http::Http::new(move |_, _| (status, reply.clone())).await;
        let config = Config {
            broker_url: Some(http.url.clone()),
            ..Config::default()
        };
        let client = Client::new(HostedJobState::new(&config));
        assert_eq!(
            client
                .post_authorized::<_, serde_json::Value>(
                    path,
                    &serde_json::json!({}),
                    "token".into()
                )
                .await,
            Err(expected),
            "HTTP {status} on {path}"
        );
    }
}

#[tokio::test]
async fn broker_http_refusals_do_not_enter_transport_backoff() {
    for (status, code, expected) in [
        (400, "bad_request", Error::RequestInvalid(None)),
        (401, "unauthorized", Error::Auth),
        (402, "budget_exhausted", Error::Budget),
        (402, "no_credit", Error::NoCredit),
        (402, "newer_code", Error::BrokerRefused),
        (403, "account_closed", Error::AccountClosed),
        (409, "job_conflict", Error::Rejected),
        (422, "no_host_fits", Error::NoHostFits(None, None, None)),
        (429, "too_many_requests", Error::Broker),
    ] {
        let http = super::super::test_http::Http::new(move |_, _| {
            (status, serde_json::json!({"error":code}))
        })
        .await;
        let config = Config {
            broker_url: Some(http.url.clone()),
            broker_token_source: BrokerTokenSource::Fake,
            ..Config::default()
        };
        let client = Client::new(HostedJobState::new(&config));
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            client.post_ready_authorized::<_, serde_json::Value>(
                "/v1/leases",
                &serde_json::json!({}),
                "token".into(),
                LeaseDeadline::Fixed(tokio::time::Instant::now() + Duration::from_secs(60)),
                Error::Broker,
            ),
        )
        .await
        .expect("HTTP refusals must not wait for transport recovery");
        assert_eq!(result, Err(expected));
        assert_eq!(http.requests.lock().unwrap().len(), 1);
    }
}
