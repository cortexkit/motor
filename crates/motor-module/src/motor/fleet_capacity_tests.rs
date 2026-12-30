//! Fleet-routed jobs waiting for hosted capacity, and the sizes each route
//! serves. The broker double selects the host only from the tenant's last
//! heartbeat (see `hosted::tests::capacity`), so these tests decide exactly
//! when the broker's view goes stale.
use crate::hosted_salt::tests::motor as test_motor;

use super::pinned_routing_tests::{
    control_placement, lease_bodies, lease_settlement_requests, request,
    terminal_without_more_time, until, HeldClock,
};
use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
    tests::{
        capacity::{HostAnswer, LeaseAnswer, TenantCapacity},
        harness::{Behavior, Harness, NoSsh},
    },
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn config(h: &Harness) -> Config {
    Config { ..h.config() }
}

/// Tenant 1's advertisement while stopped, in MiB: its 78 GiB of guest RAM
/// minus capacity.json's 2 GiB `tenant_memory_reserve_bytes`.
const TENANT_1_STOPPED_FREE_MEM_MIB: u64 = ((78u64 << 30) >> 20) - (2_147_483_648 >> 20);

fn tenant(h: &Harness) -> std::sync::MutexGuard<'_, Option<TenantCapacity>> {
    h.capacity.lock().unwrap()
}

fn with_tenant<T>(h: &Harness, f: impl FnOnce(&mut TenantCapacity) -> T) -> T {
    f(tenant(h).as_mut().unwrap())
}

/// Checks that placement waits send no lease requests before their deadline.
/// Old-booking releases run independently and may proceed during the wait.
async fn no_request_until(h: &Harness, ms: u64) {
    let placement_count = || {
        h.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.as_str() == "/v1/leases" || path.ends_with("/replace"))
            .count()
    };
    let before = placement_count();
    tokio::time::advance(Duration::from_millis(ms - 1)).await;
    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(100)))
        .await
        .unwrap();
    assert_eq!(
        placement_count(),
        before,
        "asked again before the wait ended"
    );
    tokio::time::advance(Duration::from_millis(1)).await;
}

/// Waits until ck-motor has parsed `count` retryable broker replies and fixed
/// when it asks again.
async fn until_retry_wait(waits: &crate::logging::Captured, count: usize) {
    until("the broker retry wait", || {
        waits.text().matches("hosted broker retry wait").count() == count
    })
    .await;
}

fn busy_reply() -> (u16, serde_json::Value, &'static str) {
    (
        503,
        serde_json::json!({"error":"no_capacity", "reason":"workspace_busy"}),
        "10",
    )
}

fn no_capacity() -> (u16, serde_json::Value, &'static str) {
    (503, serde_json::json!({"error":"no_capacity"}), "1")
}

#[tokio::test(start_paused = true)]
async fn only_plain_capacity_followups_can_wait_and_never_beyond_the_budget() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().extend([
        no_capacity(),
        (
            503,
            serde_json::json!({"error":"no_capacity","reason":"budget_reserved"}),
            "1",
        ),
        (
            503,
            serde_json::json!({"error":"no_capacity","reason":"account_limit"}),
            "1",
        ),
        busy_reply(),
        (
            202,
            serde_json::json!({"status":"provisioning","retry_after_ms":1000}),
            "",
        ),
        no_capacity(),
        no_capacity(),
    ]);
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        config(&h),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let mut run = request(&repo);
    // The ten seconds behind the busy checkout do not count against this limit.
    run.queue_wait_limit_s = Some(95);
    let job = tokio::spawn(records(motor.run(run).unwrap()));
    for (i, seconds) in [1, 1, 1, 10, 1, 1, 1].into_iter().enumerate() {
        until_retry_wait(&waits, i + 1).await;
        tokio::time::advance(Duration::from_secs(seconds)).await;
    }
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );
    let mut bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 8);
    for (i, body) in bodies.iter_mut().enumerate() {
        let held = body.as_object_mut().unwrap().remove("wait_s");
        assert_eq!(held, matches!(i, 1 | 6).then_some(80.into()), "request {i}");
    }
    assert!(bodies.iter().all(|body| body == &bodies[0]));
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_broker_that_does_not_know_wait_gets_short_requests_for_the_rest_of_the_run() {
    let _clock = HeldClock::new();
    for field in ["body", "wait_s"] {
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        h.lease_replies.lock().unwrap().extend([
            no_capacity(),
            (
                400,
                serde_json::json!({"error":"bad_request", "field":field}),
                "",
            ),
            no_capacity(),
        ]);
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            config(&h),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        let mut run = request(&repo);
        run.queue_wait_limit_s = Some(600);
        let job = tokio::spawn(records(motor.run(run).unwrap()));
        for i in 1..=2 {
            until_retry_wait(&waits, i).await;
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(
            terminal_without_more_time(job).await.outcome,
            Outcome::Exit { code: 23 }
        );
        let mut bodies = lease_bodies(&h);
        assert_eq!(bodies.len(), 4);
        assert_eq!(
            bodies[1].as_object_mut().unwrap().remove("wait_s"),
            Some(80.into())
        );
        assert!(bodies.iter().all(|body| body == &bodies[0]));
        assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn lost_held_reply_retries_the_same_booking_with_a_short_request() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies.lock().unwrap().push_back(no_capacity());
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        config(&h),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let mut run = request(&repo);
    run.queue_wait_limit_s = Some(300);
    let job = tokio::spawn(records(motor.run(run).unwrap()));
    until_retry_wait(&waits, 1).await;
    h.drop_lease.store(true, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(1)).await;
    until("outage after a lost grant", || {
        waits.text().contains("hosted broker outage wait")
    })
    .await;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );
    let mut bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 3);
    assert_eq!(
        bodies[1].as_object_mut().unwrap().remove("wait_s"),
        Some(80.into())
    );
    assert_eq!(bodies, vec![bodies[0].clone(); 3]);
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn fleet_overflow_limits_reach_status_progress_and_queue_expiry() {
    let _clock = HeldClock::new();
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../motor-lease/contracts/cloud/overflow-blocked.json"
    ))
    .unwrap();
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        Config {
            network_routing: true,
            linux_jobs_online_by_default: false,
            memory_sizes: true,
            ..h.config()
        },
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    for (sample, network, suffix, progress_suffix) in [
        (
            "time_limit",
            false,
            "; a time limit of 1 hour or less can start sooner",
            "; a time limit of 1 hour or less can start sooner",
        ),
        (
            "everything",
            false,
            "; at most 1 hour, 7 vCPUs and 14 GiB can start sooner",
            "; at most 1 hour, 7 vCPUs and 14 GiB can start sooner",
        ),
        (
            "legacy",
            true,
            "; jobs without network access with --allow-spill can start sooner",
            "; jobs without network access with --allow-spill can start sooner",
        ),
        (
            "everything",
            true,
            "; jobs with at most 1 hour, 7 vCPUs, 14 GiB and no network with --allow-spill can start sooner",
            "; up to 1h, 7 vCPUs, 14 GiB and no network can start sooner",
        ),
        ("legacy", false, "", ""),
    ] {
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        let reply = vectors[sample]["reply"]["body_bytes"]
            .as_str()
            .unwrap_or(r#"{"error":"no_capacity"}"#);
        let mut reply: serde_json::Value = serde_json::from_str(reply).unwrap();
        if network {
            // A job with internet access never allows overflow.
            reply["overflow_open"] = true.into();
        }
        h.lease_replies
            .lock()
            .unwrap()
            .push_back((503, reply, "5"));
        let mut req = request(&repo)
            .with_timeout(5400)
            .with_progress(true)
            .with_memory_mib(32768);
        req.weight_hint = Some(16);
        req.queue_wait_limit_s = Some(1);
        if network {
            req = req.with_network(Network::Outbound);
        }
        let mut stream = motor.run(req).unwrap();
        let id = stream.job_id;
        until_retry_wait(&waits, 1).await;
        assert_eq!(
            motor.job_status(id).await.unwrap().waiting_on.as_deref(),
            Some(format!("a free Linux server (the broker has no free capacity){suffix}").as_str()),
            "{sample}, network={network}",
        );
        let expected =
            format!("waiting for a host with room for 16 vCPUs and 32 GiB{progress_suffix}");
        until("the placement progress detail", || {
            let mut observed = false;
            while let Ok(record) = stream.records.try_recv() {
                if let StreamRecord::Progress(progress) = record.unwrap() {
                    observed |= progress.detail() == Some(expected.as_str());
                }
            }
            observed
        })
        .await;
        assert!(expected.len() <= 120);
        tokio::time::advance(Duration::from_secs(1)).await;
        let terminal = terminal_without_more_time(tokio::spawn(records(stream))).await;
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::QueueWaitExceeded
            }
        );
        assert_eq!(terminal.retry_after_ms, Some(5000));
        let detail = terminal.refusal_detail.unwrap();
        assert!(
            detail.contains("queue wait expired; final_cause="),
            "{detail}"
        );
        if suffix.is_empty() {
            assert!(!detail.contains("can start sooner"), "{detail}");
        } else {
            assert!(detail.ends_with(suffix), "{detail}");
        }
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    motor.close().await;
}

/// Every placement detail the stream has sent so far.
fn placement_details(stream: &mut crate::JobStream) -> Vec<String> {
    let mut details = Vec::new();
    while let Ok(record) = stream.records.try_recv() {
        if let StreamRecord::Progress(progress) = record.unwrap() {
            details.extend(progress.detail().map(str::to_owned));
        }
    }
    details
}

#[tokio::test(start_paused = true)]
async fn a_build_that_waits_behind_the_project_first_one_says_so_within_its_queue_budget() {
    let _clock = HeldClock::new();
    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        config(&h),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let first = "01a29e4b-4fa9-7000-8000-000000000001";
    for (reason, first_job, expected) in [
        (
            "project_first",
            first,
            Some("another build of this project goes first: 01a29e4b-4fa9"),
        ),
        ("project_first", "not a job", None),
        ("some_later_reason", first, None),
    ] {
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({
                "error":"no_capacity", "reason":reason, "first_job_id":first_job,
            }),
            "5",
        ));
        let mut req = request(&repo).with_progress(true);
        req.queue_wait_limit_s = Some(1);
        let mut stream = motor.run(req).unwrap();
        let id = stream.job_id;
        until_retry_wait(&waits, 1).await;
        assert_eq!(
            motor.job_status(id).await.unwrap().waiting_on.as_deref(),
            Some(expected.unwrap_or("a free Linux server (the broker has no free capacity)")),
            "{reason} {first_job}"
        );
        if let Some(expected) = expected {
            until("the placement progress detail", || {
                placement_details(&mut stream)
                    .iter()
                    .any(|detail| detail == expected)
            })
            .await;
        }
        // An ordinary capacity wait spends the job's one-second queue budget;
        // a wait for its busy checkout would not.
        tokio::time::advance(Duration::from_secs(1)).await;
        let terminal = terminal_without_more_time(tokio::spawn(records(stream))).await;
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::QueueWaitExceeded
            }
        );
        assert_eq!(terminal.retry_after_ms, Some(5000));
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn going_first_is_offered_once_after_two_minutes_while_the_broker_allows_it() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    let overflow = serde_json::json!({"blocked_by":["time_limit"], "max_timeout_s":3600});
    let reply = |can_go_first: serde_json::Value| {
        (
            503,
            serde_json::json!({
                "error":"no_capacity", "overflow":overflow, "can_go_first":can_go_first,
            }),
            "30",
        )
    };
    // Asked at 0, 30, 60, 90, 120, 150, 180 and 210 seconds.
    let allowed = [true, true, true, true, true, true];
    h.lease_replies.lock().unwrap().extend(
        allowed
            .map(|allowed| reply(allowed.into()))
            .into_iter()
            .chain([reply(serde_json::Value::Null), reply("true".into())]),
    );
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        config(&h),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let mut stream = motor.run(request(&repo).with_progress(true)).unwrap();
    let id = stream.job_id;
    let advice = format!(
        "ck motor first {} puts it before this project's other waiting builds",
        &id.to_string()[..13]
    );
    let plain = "a free Linux server (the broker has no free capacity); a time limit of 1 hour or less can start sooner";
    let line = format!("waiting for a server; {advice}");
    let mut details = Vec::new();
    for replies in 1..=8 {
        until_retry_wait(&waits, replies).await;
        let offered = matches!(replies, 5 | 6);
        assert_eq!(
            motor.job_status(id).await.unwrap().waiting_on.unwrap(),
            if offered {
                format!("{plain}; {advice}")
            } else {
                plain.to_owned()
            },
            "reply {replies}"
        );
        if replies >= 5 {
            until("the advice", || {
                details.extend(placement_details(&mut stream));
                details.contains(&line)
            })
            .await;
        }
        details.extend(placement_details(&mut stream));
        assert_eq!(details.contains(&line), replies >= 5, "{details:?}");
        no_request_until(&h, 30_000).await;
    }
    assert_eq!(
        terminal_without_more_time(tokio::spawn(records(stream)))
            .await
            .outcome,
        Outcome::Exit { code: 23 }
    );
    assert_eq!(details.iter().filter(|detail| **detail == line).count(), 1);
    assert!(details.iter().all(|detail| detail.len() <= 120));
    // Once the broker has answered, every other update keeps the overflow advice.
    let limits = "; a time limit of 1 hour or less can start sooner";
    let mut others = details
        .iter()
        .filter(|detail| **detail != line)
        .skip_while(|detail| !detail.ends_with(limits))
        .peekable();
    assert!(others.peek().is_some());
    assert!(others.all(|detail| detail.ends_with(limits)));
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn fleet_workspace_busy_outlasts_queue_limit_and_still_places() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies
        .lock()
        .unwrap()
        .extend([busy_reply(), busy_reply()]);
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        config(&h),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let mut run_request = request(&repo);
    run_request.queue_wait_limit_s = Some(5);
    let started = tokio::time::Instant::now();
    let stream = motor.run(run_request).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(records(stream));

    for replies in 1..=2 {
        until_retry_wait(&waits, replies).await;
        let status = motor.job_status(id).await.unwrap();
        assert_eq!(status.state, "queued");
        assert_eq!(
            status.waiting_on.as_deref(),
            Some("an earlier job on this checkout")
        );
        assert_eq!(
            motor.machine_jobs_health().await["linux"]["waiting_for_capacity"],
            0,
            "a wait for the job's own checkout doesn't make the platform busy"
        );
        no_request_until(&h, 10_000).await;
    }
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );
    assert_eq!(started.elapsed(), Duration::from_secs(20));
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    let bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 3);
    assert!(bodies.iter().all(|body| body == &bodies[0]));
}

#[tokio::test(start_paused = true)]
async fn fleet_workspace_busy_preserves_capacity_budget_across_rebooking() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.host_refusals.lock().unwrap().push_back("host_full");
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        config(&h),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let mut run_request = request(&repo);
    run_request.queue_wait_limit_s = Some(8);
    let started = tokio::time::Instant::now();
    let stream = motor.run(run_request).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(records(stream));
    until("persisted capacity re-book", || {
        motor.hosted_state(id).unwrap().runner_id(id) != id
    })
    .await;

    h.lease_replies.lock().unwrap().extend([
        (503, serde_json::json!({"error":"no_capacity"}), "2"),
        busy_reply(),
        (
            503,
            serde_json::json!({"error":"no_capacity", "reason":"future_reason"}),
            "3",
        ),
        busy_reply(),
        (503, serde_json::json!({"error":"no_capacity"}), "4"),
    ]);
    no_request_until(&h, 2_000).await;
    for (index, (retry_ms, label)) in [
        (
            2_000,
            "a free Linux server (the broker has no free capacity)",
        ),
        (10_000, "an earlier job on this checkout"),
        (
            3_000,
            "a free Linux server (the broker has no free capacity)",
        ),
        (10_000, "an earlier job on this checkout"),
    ]
    .into_iter()
    .enumerate()
    {
        until_retry_wait(&waits, index + 1).await;
        assert_eq!(
            motor.job_status(id).await.unwrap().waiting_on.as_deref(),
            Some(label)
        );
        no_request_until(&h, retry_ms).await;
    }
    until_retry_wait(&waits, 5).await;
    // Two seconds to re-book and five seconds of capacity waits left only one second.
    no_request_until(&h, 1_000).await;
    let terminal = terminal_without_more_time(job).await;
    assert_eq!(started.elapsed(), Duration::from_secs(28));
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::QueueWaitExceeded
        }
    );
    assert_eq!(terminal.retry_after_ms, Some(4_000));
    assert_eq!(lease_bodies(&h).len(), 6);
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
}

/// The queue-wait limits of the `Run` frames sent so far.
fn run_limits(h: &Harness) -> Vec<u64> {
    let frames = h.frames.lock().unwrap();
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Run(run) => Some(run.queue_wait_limit_s),
            _ => None,
        })
        .collect()
}

fn full_reply(retry_after: &'static str) -> (u16, serde_json::Value, &'static str) {
    (503, serde_json::json!({"error":"no_capacity"}), retry_after)
}

#[tokio::test(start_paused = true)]
async fn a_granted_server_gets_only_what_is_left_of_the_queue_limit() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies
        .lock()
        .unwrap()
        .extend([busy_reply(), busy_reply(), full_reply("4")]);
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), ssh).unwrap();
    let mut run_request = request(&repo);
    run_request.queue_wait_limit_s = Some(5);
    let job = tokio::spawn(records(motor.run(run_request).unwrap()));
    let gives_up_at_ms = || {
        let builds = motor.builds(&Default::default()).builds;
        assert_eq!(builds.len(), 1);
        builds[0].gives_up_at_ms
    };
    for (replies, retry_ms) in [(1, 10_000), (2, 10_000), (3, 4_000)] {
        until_retry_wait(&waits, replies).await;
        if replies < 3 {
            assert_eq!(gives_up_at_ms(), None, "the clock stands still");
        } else {
            let end = gives_up_at_ms().expect("the clock runs");
            assert!(end <= crate::storage::now_ms() + 5_000);
        }
        no_request_until(&h, retry_ms).await;
    }
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );
    assert_eq!(run_limits(&h), [1]);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn another_booking_continues_the_queue_limit_of_the_first() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::RefuseFirstRun("runner_full")).await;
    let (scratch, repo) = committed_repo();
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), ssh).unwrap();
    let mut run_request = request(&repo);
    run_request.queue_wait_limit_s = Some(5);
    let stream = motor.run(run_request).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(records(stream));
    until("persisted capacity re-book", || {
        motor.hosted_state(id).unwrap().runner_id(id) != id
    })
    .await;
    h.lease_replies
        .lock()
        .unwrap()
        .extend([busy_reply(), full_reply("2")]);
    // Two seconds before it asks again, ten for the checkout, two for room.
    no_request_until(&h, 2_000).await;
    until_retry_wait(&waits, 1).await;
    no_request_until(&h, 10_000).await;
    until_retry_wait(&waits, 2).await;
    no_request_until(&h, 2_000).await;
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );
    assert_eq!(run_limits(&h), [5, 1]);
    motor.close().await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_continues_the_queue_limit_without_the_checkout_wait() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    h.lease_replies
        .lock()
        .unwrap()
        .extend([full_reply("2"), busy_reply()]);
    let (scratch, repo) = committed_repo();
    let root = scratch.0.join("state");
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let before = test_motor(config(&h), &root, ssh.clone()).unwrap();
    let mut run_request = request(&repo);
    run_request.queue_wait_limit_s = Some(5);
    let stream = before.run(run_request).unwrap();
    let id = stream.job_id;
    until_retry_wait(&waits, 1).await;
    no_request_until(&h, 2_000).await;
    until_retry_wait(&waits, 2).await;
    // As if the job had been submitted long ago and waited for its checkout.
    let mut resume = before.storage.job(id).unwrap().resume.unwrap();
    resume["submitted_at_ms"] = crate::storage::now_ms().saturating_sub(60_000).into();
    before.storage.save_resume(id, Some(resume)).unwrap();
    drop(stream);
    before.close().await;

    h.lease_replies.lock().unwrap().push_back(full_reply("2"));
    let after = test_motor(config(&h), &root, ssh).unwrap();
    after.resume_finishes().await;
    let job = tokio::spawn(records(after.attach(AttachRequest::new(id, 0)).unwrap()));
    until_retry_wait(&waits, 3).await;
    no_request_until(&h, 2_000).await;
    assert_eq!(
        terminal_without_more_time(job).await.outcome,
        Outcome::Exit { code: 23 }
    );
    assert_eq!(run_limits(&h), [1]);
    after.close().await;
}

/// Broker capacity waits before or after a host refusal share one queue budget.
/// The host refusal adds a two-second re-book wait, while fresh-lease broker
/// refusals still honor their exact two- and three-second Retry-After values.
#[tokio::test(start_paused = true)]
async fn fleet_capacity_wait_takes_host_full_and_no_capacity_in_either_order() {
    let _clock = HeldClock::new();
    for host_full_first in [true, false] {
        let waits = crate::logging::Captured::default();
        let _logs = crate::logging::scoped(waits.clone());
        let h = Harness::new(Behavior::CompleteRun).await;
        let next = Harness::with_host(Behavior::CompleteRun, "fresh-host").await;
        let mut model = TenantCapacity::new(64, TENANT_1_STOPPED_FREE_MEM_MIB);
        model.retry_after = "3";
        *tenant(&h) = Some(model);
        let set_full = |full: bool| {
            with_tenant(&h, |t| {
                t.max_weight = if full { 0 } else { 64 };
                t.heartbeat();
            })
        };
        h.host_refusals.lock().unwrap().push_back("host_full");
        h.lease_hosts
            .lock()
            .unwrap()
            .extend([h.broker.clone(), next.broker.clone()]);
        set_full(!host_full_first);
        let (scratch, repo) = committed_repo();
        let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
        let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
        let started = tokio::time::Instant::now();
        let stream = motor.run(request(&repo)).unwrap();
        let id = stream.job_id;
        let job = tokio::spawn(records(stream));
        if !host_full_first {
            until_retry_wait(&waits, 1).await;
            set_full(false);
            no_request_until(&h, 3000).await;
        }
        until("persisted capacity re-book", || {
            motor.hosted_state(id).unwrap().runner_id(id) != id
        })
        .await;
        let fresh = motor.hosted_state(id).unwrap().runner_id(id);
        h.lease_replies.lock().unwrap().push_back((
            503,
            serde_json::json!({"error":"no_capacity"}),
            "2",
        ));
        if host_full_first {
            h.lease_replies.lock().unwrap().push_back((
                503,
                serde_json::json!({"error":"no_capacity"}),
                "3",
            ));
        }
        no_request_until(&h, 2000).await;
        until_retry_wait(&waits, if host_full_first { 1 } else { 2 }).await;
        no_request_until(&h, 2000).await;
        if host_full_first {
            until_retry_wait(&waits, 2).await;
            no_request_until(&h, 3000).await;
        }
        let terminal = terminal_without_more_time(job).await;
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
        assert_eq!(terminal.job_id, id);
        assert_eq!(started.elapsed(), Duration::from_secs(7));
        let answers: Vec<_> = tenant(&h)
            .as_ref()
            .unwrap()
            .leases
            .iter()
            .map(|(job, answer, _)| (job.clone(), answer.clone()))
            .collect();
        let expected = if host_full_first {
            vec![
                (id.to_string(), LeaseAnswer::Selected),
                (fresh.to_string(), LeaseAnswer::Selected),
            ]
        } else {
            vec![
                (id.to_string(), LeaseAnswer::NoCapacity),
                (id.to_string(), LeaseAnswer::Selected),
                (fresh.to_string(), LeaseAnswer::Selected),
            ]
        };
        assert_eq!(answers, expected, "host_full_first={host_full_first}");
        let answers = h.lease_answers.lock().unwrap().clone();
        assert_eq!(
            answers
                .iter()
                .map(|(_, status, _)| *status)
                .collect::<Vec<_>>(),
            if host_full_first {
                vec![201, 503, 503, 201]
            } else {
                vec![503, 201, 503, 201]
            }
        );
        let bodies = lease_bodies(&h);
        assert_eq!(bodies.len(), 4);
        assert_eq!(bodies[0]["queue_key"], id.to_string());
        assert!(bodies[0].get("wait_s").is_none());
        for (body, (_, previous_status, _)) in bodies[1..].iter().zip(&answers) {
            let mut shape = bodies[0].clone();
            shape["job_id"] = body["job_id"].clone();
            if *previous_status == 503 {
                shape["wait_s"] = 80.into();
            }
            assert_eq!(&shape, body);
        }
        let state = motor.hosted_state(id).unwrap();
        assert!(state.fleet_routed && state.run_sent());
        assert_eq!(state.placement_attempts, 1);
        assert_eq!(state.hosted_code, None);
        assert_eq!(state.placement.unwrap().host, "fresh-host");
        assert_eq!(h.tokens.load(Ordering::SeqCst), 1);
        assert_eq!(next.tokens.load(Ordering::SeqCst), 1);
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        assert_eq!(next.runs.load(Ordering::SeqCst), 1);
        motor.wait_hosted_cleanup(id).await;
        assert_eq!(
            lease_settlement_requests(&h),
            vec![format!("/v1/leases/{id}/release")]
        );
        assert!(!h
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.ends_with("/replace")));
        assert!(!waits.text().contains("hosted job stopped"));
        assert_eq!(peer.0.load(Ordering::SeqCst), 0);
    }
}

/// A stale heartbeat grants eight jobs to a host that can admit only four.
/// The four refused callers re-book, wait for fresh-lease capacity, and run on
/// the second host. Each caller runs once, and each refused booking releases once.
#[tokio::test(start_paused = true)]
async fn fleet_burst_over_one_heartbeat_waits_through_host_full_and_no_capacity() {
    let _clock = HeldClock::new();
    let logs = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(logs.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    let next = Harness::with_host(Behavior::CompleteRun, "fresh-host").await;
    let mut model = TenantCapacity::new(8, TENANT_1_STOPPED_FREE_MEM_MIB);
    model.heartbeat();
    *tenant(&h) = Some(model);
    h.run_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let (_other_scratch, other_repo) = committed_repo();
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
    let mut ids = Vec::new();
    let mut jobs = Vec::new();
    // Keep each booking on its own copy. A fifth build of one checkout can
    // legitimately change booking IDs when a running build frees another copy
    // during Retry-After. The copy-choice tests cover that separate case.
    for repo in [&repo, &other_repo].into_iter().cycle().take(8) {
        let mut request = request(repo);
        request.weight_hint = Some(2);
        let stream = motor.run(request).unwrap();
        ids.push(stream.job_id);
        jobs.push(tokio::spawn(records(stream)));
    }
    until("four admitted and four refused", || {
        let tenant = tenant(&h);
        let tenant = tenant.as_ref().unwrap();
        tenant.running() == 4 && tenant.count(&HostAnswer::HostFull) == 4
    })
    .await;
    let surplus: Vec<Uuid> = with_tenant(&h, |t| {
        t.heartbeat();
        t.admissions
            .iter()
            .filter(|(_, answer)| *answer == HostAnswer::HostFull)
            .map(|(job, _)| Uuid::parse_str(job).unwrap())
            .collect()
    });
    until("all four refused bookings have been replaced", || {
        surplus
            .iter()
            .all(|id| motor.hosted_state(*id).unwrap().runner_id(*id) != *id)
    })
    .await;
    no_request_until(&h, 2000).await;
    until("fresh lease no_capacity for every refused caller", || {
        let answers = h.lease_answers.lock().unwrap();
        surplus.iter().all(|id| {
            let fresh = motor.hosted_state(*id).unwrap().runner_id(*id);
            fresh != *id
                && answers
                    .iter()
                    .any(|(job, status, _)| *job == fresh.to_string() && *status == 503)
        })
    })
    .await;
    until("the four admitted jobs sent Run", || {
        h.runs.load(Ordering::SeqCst) == 4
    })
    .await;
    assert_eq!(h.runs.load(Ordering::SeqCst), 4, "refused jobs never ran");
    assert!(jobs.iter().all(|job| !job.is_finished()));
    until_retry_wait(&logs, surplus.len()).await;
    h.run_gate.send_replace(true);
    until("the admitted jobs ended", || {
        tenant(&h).as_ref().unwrap().running() == 0
    })
    .await;
    let mut fresh_capacity = TenantCapacity::new(8, TENANT_1_STOPPED_FREE_MEM_MIB);
    fresh_capacity.heartbeat();
    *tenant(&next) = Some(fresh_capacity);
    h.lease_hosts
        .lock()
        .unwrap()
        .extend(std::iter::repeat_n(next.broker.clone(), surplus.len()));
    with_tenant(&h, TenantCapacity::heartbeat);
    no_request_until(&h, 1000).await;
    until("all eight jobs ended", || {
        jobs.iter().all(|job| job.is_finished())
    })
    .await;
    for job in jobs {
        let (_, terminal) = job.await.unwrap();
        assert_eq!(terminal.outcome, Outcome::Exit { code: 23 });
    }
    for id in &ids {
        motor.wait_hosted_cleanup(*id).await;
    }
    let tenant = tenant(&h);
    let tenant = tenant.as_ref().unwrap();
    let fresh_tenant = self::tenant(&next);
    let fresh_tenant = fresh_tenant.as_ref().unwrap();
    assert_eq!(tenant.count(&HostAnswer::HostFull), 4);
    assert_eq!(tenant.count(&HostAnswer::Admitted), 4);
    assert_eq!(fresh_tenant.count(&HostAnswer::Admitted), 4);
    for id in &surplus {
        let fresh = motor.hosted_state(*id).unwrap().runner_id(*id);
        assert_ne!(fresh, *id);
        let answers: Vec<_> = tenant
            .admissions
            .iter()
            .chain(fresh_tenant.admissions.iter())
            .filter(|(job, _)| *job == id.to_string() || *job == fresh.to_string())
            .map(|(_, answer)| answer.clone())
            .collect();
        assert_eq!(answers, [HostAnswer::HostFull, HostAnswer::Admitted]);
    }
    let answers = h.lease_answers.lock().unwrap();
    for (index, (job, status, at)) in answers.iter().enumerate() {
        if *status == 503 {
            let next_answer = answers[index + 1..]
                .iter()
                .find(|(next_job, _, _)| next_job == job)
                .expect("a job refused no_capacity asked again");
            assert!(
                next_answer.2.duration_since(*at) >= Duration::from_secs(1),
                "Retry-After was not honored"
            );
        }
    }
    let frames = h.frames.lock().unwrap();
    let fresh_frames = next.frames.lock().unwrap();
    let bodies = lease_bodies(&h);
    assert_eq!(
        bodies
            .iter()
            .map(|body| body["workspace_key_hash"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        8,
        "no two builds should compete for a checkout copy"
    );
    for id in &ids {
        let state = motor.hosted_state(*id).unwrap();
        let fresh = state.runner_id(*id);
        let runs = frames.iter().chain(fresh_frames.iter()).filter(|frame| matches!(frame, Frame::Run(run) if run.job_id == *id || run.job_id == fresh)).count();
        assert_eq!(runs, 1, "{id} ran once across all its bookings");
        assert!(state.fleet_routed && state.run_sent());
        assert_eq!(state.placement_attempts, 1);
        assert_eq!(state.hosted_code, None);
        assert_eq!(
            state.placement.unwrap().host,
            if surplus.contains(id) {
                "fresh-host"
            } else {
                "test-host"
            }
        );
        assert_eq!(
            bodies
                .iter()
                .filter(|body| body["job_id"] == id.to_string())
                .count(),
            1,
            "each caller's original booking was sent once"
        );
        if surplus.contains(id) {
            assert!(
                !frames
                    .iter()
                    .any(|frame| matches!(frame, Frame::Run(run) if run.job_id == *id)),
                "the refused booking never received Run"
            );
            assert!(
                bodies
                    .iter()
                    .filter(|body| body["job_id"] == fresh.to_string())
                    .count()
                    >= 2,
                "the fresh booking saw both no_capacity and its eventual grant"
            );
        }
    }
    assert_eq!(bodies.len(), answers.len());
    assert_eq!(
        bodies
            .iter()
            .map(|body| body["job_id"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        12
    );
    assert_eq!(h.tokens.load(Ordering::SeqCst), 8);
    assert_eq!(next.tokens.load(Ordering::SeqCst), 4);
    assert_eq!(h.runs.load(Ordering::SeqCst), 4);
    assert_eq!(next.runs.load(Ordering::SeqCst), 4);
    let mut settlements = lease_settlement_requests(&h);
    settlements.sort();
    let mut expected: Vec<_> = surplus
        .iter()
        .map(|id| format!("/v1/leases/{id}/release"))
        .collect();
    expected.sort();
    assert_eq!(settlements, expected);
    assert!(!h
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|path| path.ends_with("/replace")));
    assert!(!logs.text().contains("hosted job stopped"));
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

/// A stale grant is refused before Run, then a fresh lease waits for capacity.
/// The two-second re-book delay and eight one-second broker waits must end at
/// the original ten-second deadline, without exhausting placement attempts.
#[tokio::test(start_paused = true)]
async fn fleet_without_capacity_refuses_at_the_queue_budget_not_after_three_placements() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    let h = Harness::new(Behavior::CompleteRun).await;
    let mut model = TenantCapacity::new(8, TENANT_1_STOPPED_FREE_MEM_MIB);
    model.heartbeat();
    model.max_weight = 0;
    *tenant(&h) = Some(model);
    let (scratch, repo) = committed_repo();
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
    let started = tokio::time::Instant::now();
    let mut run_request = request(&repo);
    run_request.queue_wait_limit_s = Some(10);
    let stream = motor.run(run_request).unwrap();
    let id = stream.job_id;
    let job = tokio::spawn(records(stream));
    until("persisted capacity re-book", || {
        motor.hosted_state(id).unwrap().runner_id(id) != id
    })
    .await;
    let fresh = motor.hosted_state(id).unwrap().runner_id(id);
    with_tenant(&h, TenantCapacity::heartbeat);
    no_request_until(&h, 2000).await;
    for waits_seen in 1..=8 {
        until_retry_wait(&waits, waits_seen).await;
        assert_eq!(motor.hosted_state(id).unwrap().placement_attempts, 1);
        if waits_seen < 8 {
            no_request_until(&h, 1000).await;
        }
    }
    tokio::time::advance(Duration::from_millis(999)).await;
    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(100)))
        .await
        .unwrap();
    assert!(!job.is_finished(), "refused before the queue budget ended");
    tokio::time::advance(Duration::from_millis(1)).await;
    let terminal = terminal_without_more_time(job).await;
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::QueueWaitExceeded
        }
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(terminal.retry_after_ms, Some(1000));
    let detail = terminal.refusal_detail.unwrap();
    assert!(detail.starts_with("hosted_capacity"), "{detail}");
    let answers: Vec<_> = tenant(&h)
        .as_ref()
        .unwrap()
        .leases
        .iter()
        .map(|(job, answer, _)| (job.clone(), answer.clone()))
        .collect();
    let expected = std::iter::once((id.to_string(), LeaseAnswer::Selected))
        .chain(std::iter::repeat_n(
            (fresh.to_string(), LeaseAnswer::NoCapacity),
            8,
        ))
        .collect::<Vec<_>>();
    assert_eq!(answers, expected);
    let bodies = lease_bodies(&h);
    assert_eq!(bodies.len(), 9);
    assert!(bodies[1..].iter().all(|body| body == &bodies[1]));
    assert_ne!(bodies[0]["job_id"], bodies[1]["job_id"]);
    assert_eq!(
        h.tokens.load(Ordering::SeqCst),
        1,
        "only the refused booking received a token"
    );
    assert_eq!(h.runs.load(Ordering::SeqCst), 0);
    assert!(!motor.hosted_state(id).unwrap().run_sent());
    until("queue-expiry booking settlement", || {
        motor.hosted_state(id).unwrap().finish_done
    })
    .await;
    let settlements = lease_settlement_requests(&h);
    assert_eq!(
        settlements
            .iter()
            .filter(|path| **path == format!("/v1/leases/{id}/release"))
            .count(),
        1
    );
    assert!(
        settlements
            .iter()
            .any(|path| *path == format!("/v1/leases/{fresh}/release")),
        "the ungranted fresh attempt must also be cleaned up"
    );
    assert!(
        settlements.iter().all(|path| path.ends_with("/release")),
        "no never-ran finish is needed for first-party bookings"
    );
    assert!(!h
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|path| path.ends_with("/replace")));
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}

/// Requests that cannot fit are refused by the broker, never tried on another Linux endpoint.
#[tokio::test]
async fn invalid_fleet_timeouts_and_no_host_fits_are_typed_without_a_direct_probe() {
    for (claim, timeout, reply, expected, leases) in [
        (
            22,
            600,
            None,
            "hosted_no_host_fits: a job may ask for at most 21 vCPUs and 98 GiB memory",
            1,
        ),
        (
            22,
            600,
            Some(serde_json::json!({"error":"no_host_fits", "max_vcpus":21})),
            "hosted_no_host_fits: a job may ask for at most 21 vCPUs",
            1,
        ),
        (
            22,
            600,
            Some(serde_json::json!({"error":"no_host_fits", "max_mem_mib":100353})),
            "hosted_no_host_fits: a job may ask for at most 98 GiB memory",
            1,
        ),
        (
            22,
            600,
            Some(
                serde_json::json!({"error":"no_host_fits", "max_vcpus":"secret", "max_mem_mib":100353}),
            ),
            "hosted_no_host_fits: a job may ask for at most 98 GiB memory",
            1,
        ),
        (
            22,
            600,
            Some(serde_json::json!({"error":"no_host_fits", "max_vcpus":21, "max_mem_mib":-1})),
            "hosted_no_host_fits: a job may ask for at most 21 vCPUs",
            1,
        ),
        (
            22,
            600,
            Some(serde_json::json!({"error":"no_host_fits"})),
            "hosted_no_host_fits",
            1,
        ),
        (17, 21601, None, "", 0),
    ] {
        let h = Harness::new(Behavior::CompleteRun).await;
        {
            let mut broker = h.broker.lock().unwrap();
            broker.knobs.max_vcpus = Some(21);
            broker.knobs.max_mem_mib = Some(100_352);
        }
        if let Some(reply) = reply {
            h.lease_replies.lock().unwrap().push_back((422, reply, ""));
        }
        let (scratch, repo) = committed_repo();
        let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
        let motor = test_motor(config(&h), &scratch.0.join("state"), peer.clone()).unwrap();
        let mut request = request(&repo);
        request.weight_hint = Some(claim);
        request.timeout = Some(timeout);
        let stream = motor.run(request).unwrap();
        let id = stream.job_id;
        let (_, terminal) = records(stream).await;
        assert_eq!(
            terminal.outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RequestRejected
            }
        );
        assert_eq!(terminal.ran, Some(Ran::None));
        let detail = terminal.refusal_detail.unwrap();
        if leases == 1 {
            assert_eq!(detail, expected);
        } else {
            assert!(detail.contains("timeout_s"), "{detail}");
            assert!(detail.contains("10..=21600"), "{detail}");
        }
        assert!(motor
            .storage
            .job(id)
            .unwrap()
            .routed_direct_reason
            .is_none());
        assert!(motor.hosted_state(id).is_some());
        assert_eq!(peer.0.load(Ordering::SeqCst), 0);
        let bodies = lease_bodies(&h);
        assert_eq!(bodies.len(), leases);
        if leases == 1 {
            assert_eq!(bodies[0]["vcpus"], 22);
        }
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        assert_eq!(
            lease_settlement_requests(&h),
            if leases == 1 {
                vec![format!("/v1/leases/{id}/release")]
            } else {
                Vec::new()
            }
        );
    }
}

/// The runbook's 21-vCPU canary against the 78 GiB guest. Stopped, tenant 1
/// advertises 79,872 - 2,048 = 77,824 MiB, and the broker's per-job rule
/// needs `memory_max_mib(21)` = 75,264 MiB, so 21 is the largest placeable
/// size. The pinned canary cannot overflow and is placed on the tenant cold, and again warm at an
/// advertisement of exactly 75,264 MiB. At one MiB less the broker answers
/// `no_capacity`, and the canary fails without any Run when its queue budget
/// ends: the warm canary's failure outcome.
#[tokio::test(start_paused = true)]
async fn twenty_one_vcpu_canary_qualifies_against_the_78_gib_guest_advertisement() {
    let _clock = HeldClock::new();
    let waits = crate::logging::Captured::default();
    let _logs = crate::logging::scoped(waits.clone());
    assert_eq!(TENANT_1_STOPPED_FREE_MEM_MIB, 77_824);
    assert_eq!(
        (1..=64u32)
            .filter(|n| motor_lease::memory_max_mib(*n) <= TENANT_1_STOPPED_FREE_MEM_MIB)
            .max(),
        Some(21)
    );
    let h = Harness::new(Behavior::CompleteRun).await;
    // The broker's per-host vCPU ceiling for the build server's tenant host.
    h.broker.lock().unwrap().knobs.max_vcpus = Some(21);
    let mut model = TenantCapacity::new(64, TENANT_1_STOPPED_FREE_MEM_MIB);
    model.heartbeat();
    assert!(model.qualifies(21) && !model.qualifies(22));
    *tenant(&h) = Some(model);
    let (scratch, repo) = committed_repo();
    let config = config(&h);
    let peer = Arc::new(NoSsh(AtomicUsize::new(0)));
    let motor = test_motor(config, &scratch.0.join("state"), peer.clone()).unwrap();
    for (free_mem_mib, placed) in [
        (TENANT_1_STOPPED_FREE_MEM_MIB, true),
        (75_264, true),
        (75_263, false),
    ] {
        with_tenant(&h, |t| {
            t.free_mem_mib = free_mem_mib;
            t.heartbeat();
        });
        let mut canary = request(&repo);
        canary.weight_hint = Some(21);
        canary.timeout = Some(600);
        canary.queue_wait_limit_s = Some(1);
        // Use the ordinary queue budget to exercise expiration at the boundary.
        let stream = motor
            .run_classified_keyed(
                canary,
                (None, None),
                GatePolicy::Ordinary,
                false,
                false,
                Some(control_placement()),
                Default::default(),
                agent_run::Submitter::direct(),
            )
            .unwrap();
        let id = stream.job_id;
        let job = tokio::spawn(records(stream));
        if !placed {
            // Spend the budget only after the broker has actually answered.
            // A busy host must not expire this canary before its lease request.
            until_retry_wait(&waits, 1).await;
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        let terminal = terminal_without_more_time(job).await;
        let state = motor.hosted_state(id).unwrap();
        assert!(state.repository_routed);
        assert!(motor
            .storage
            .job(id)
            .unwrap()
            .routed_direct_reason
            .is_none());
        let body = lease_bodies(&h).pop().unwrap();
        assert_eq!(body["job_id"], id.to_string());
        assert_eq!(body["vcpus"], 21);
        assert_eq!(body["allow_spill"], false);
        let tenant = tenant(&h);
        let tenant = tenant.as_ref().unwrap();
        let answers: Vec<_> = tenant
            .leases
            .iter()
            .filter(|(job, _, _)| *job == id.to_string())
            .map(|(_, answer, _)| answer.clone())
            .collect();
        if placed {
            assert_eq!(
                terminal.outcome,
                Outcome::Exit { code: 23 },
                "{free_mem_mib}"
            );
            assert!(state.run_sent());
            assert_eq!(answers, [LeaseAnswer::Selected]);
            assert_eq!(
                tenant.admissions.last(),
                Some(&(id.to_string(), HostAnswer::Admitted))
            );
        } else {
            assert_eq!(
                terminal.outcome,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::QueueWaitExceeded
                }
            );
            assert!(!state.run_sent());
            assert!(answers.iter().all(|a| *a == LeaseAnswer::NoCapacity));
        }
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 2);
    assert_eq!(peer.0.load(Ordering::SeqCst), 0);
}
