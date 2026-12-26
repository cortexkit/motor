//! A server that a job was given and that can't be reached.
use super::broker_outage::{closed_port, hold_clock, terminal_and_progress, until, Outage};
use super::*;
use crate::hosted::boat_tests::committed_repo;
use crate::motor::pinned_routing_tests::lease_bodies;

type Ended = (TerminalRecord, Vec<motor_protocol::Progress>);

/// Lets the time between the job's connections pass until it has ended.
async fn past_every_wait(
    job: tokio::task::JoinHandle<Ended>,
    logs: &crate::logging::Captured,
) -> Ended {
    let waits = || {
        let logs = logs.text();
        logs.matches("hosted server unreachable; trying it again")
            .count()
            + logs.matches("; re-booking").count()
    };
    let mut seen = 0;
    loop {
        until("another wait or the end of the job", || {
            job.is_finished() || waits() > seen
        })
        .await;
        if job.is_finished() {
            return job.await.unwrap();
        }
        seen = waits();
        tokio::time::advance(Duration::from_millis(4_001)).await;
    }
}

/// Runs a job that asks `h` for its server, and lets the time between its
/// connections pass.
async fn run_past_outage(
    h: &Harness,
    queue_wait_s: u64,
) -> (crate::Motor, Scratch, Uuid, TerminalRecord) {
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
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
    let (terminal, _) = past_every_wait(job, &logs).await;
    (motor, scratch, id, terminal)
}

#[tokio::test(start_paused = true)]
async fn a_server_that_restarts_for_ten_seconds_still_gets_the_job() {
    let _clock = hold_clock();
    let port = closed_port();
    let endpoint = port.local_addr().unwrap().to_string();
    let h = Harness::with_endpoint(Behavior::CompleteRun, "test-host", Some(endpoint)).await;
    let _server = Outage::on(port, &h.host_address, Some(Duration::from_secs(10)));
    let (_motor, _scratch, id, terminal) = run_past_outage(&h, 600).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
    // The lease and its token stay the same: the server never saw them before.
    let bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["job_id"], id.to_string());
    assert_eq!(h.tokens.load(Ordering::SeqCst), 1);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    // The time without the server counted as waiting.
    assert!(h
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| { matches!(frame, Frame::Run(run) if run.queue_wait_limit_s <= 590) }));
}

#[tokio::test(start_paused = true)]
async fn a_network_that_blocks_the_server_is_named_while_the_job_waits_and_at_its_end() {
    let _clock = hold_clock();
    let h = Harness::new(Behavior::ConnectFailure).await;
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(terminal_and_progress(stream));
    let tries = || logs.text().matches("unreachable; trying it again").count();
    // 1, 2, 4 and 4 seconds.
    for tried in 1..=5 {
        until("another attempt", || tries() == tried).await;
        let waiting = motor.job_status(id).await.unwrap().waiting_on;
        if tried == 2 {
            // Most servers that don't answer only restart.
            assert!(!waiting.unwrap_or_default().contains("firewall"));
        } else if tried == 5 {
            let waiting = waiting.unwrap();
            assert!(
                waiting.starts_with("the build server, which can't be reached since "),
                "{waiting}"
            );
            assert!(waiting.contains("; a firewall may block "), "{waiting}");
        }
        tokio::time::advance(Duration::from_millis(4_001)).await;
    }
    let (terminal, _) = past_every_wait(job, &logs).await;
    let detail = terminal.refusal_detail.unwrap();
    let endpoint = motor.hosted_state(id).unwrap().endpoint.unwrap();
    assert!(
        detail.starts_with(&format!(
            "hosted_connect_failed: No connection gets through to the build server at {endpoint}."
        )),
        "{detail}"
    );
    let port = endpoint.rsplit_once(':').unwrap().1;
    assert!(detail.ends_with(&format!("on port {port}.")), "{detail}");
}

#[tokio::test(start_paused = true)]
async fn a_job_leaves_a_server_that_it_cannot_reach_before_its_lease_ends() {
    let _clock = hold_clock();
    let gone = Harness::with_host(Behavior::ConnectFailure, "gone-host").await;
    let other = Harness::with_host(Behavior::CompleteRun, "other-host").await;
    gone.lease_hosts
        .lock()
        .unwrap()
        .extend([gone.broker.clone(), other.broker.clone()]);
    let started = tokio::time::Instant::now();
    let (_motor, _scratch, id, terminal) = run_past_outage(&gone, 3_600).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
    assert_eq!(terminal.job_id, id);
    // A run token is good for 300 seconds, and the last 120 are for the upload.
    assert!(started.elapsed() >= Duration::from_secs(175));
    // Nothing went to the first server, and its booking was given back.
    assert_eq!(gone.tokens.load(Ordering::SeqCst), 0);
    assert_eq!(gone.runs.load(Ordering::SeqCst), 0);
    assert_eq!(other.runs.load(Ordering::SeqCst), 1);
    let bodies = lease_bodies(&gone);
    assert_eq!(bodies.len(), 2);
    assert_ne!(bodies[0]["job_id"], bodies[1]["job_id"]);
    assert_eq!(bodies[0]["queue_key"], bodies[1]["queue_key"]);
    let release = format!(
        "/v1/leases/{}/release",
        bodies[0]["job_id"].as_str().unwrap()
    );
    until("the release of the first booking", || {
        gone.requests.lock().unwrap().contains(&release)
    })
    .await;
}
