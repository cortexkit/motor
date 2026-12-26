use super::*;
use crate::hosted::{
    boat_tests::{committed_repo, records},
    tests::harness::{Behavior, Harness, NoSsh},
};
use crate::hosted_salt::tests::{direct_motor, motor as test_motor};
use crate::motor::pinned_routing_tests::until;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn a_job_waits_for_its_turn_to_pack_and_a_cancel_ends_the_wait() {
    for cancelled in [false, true] {
        let h = Harness::new(Behavior::CompleteRun).await;
        h.has_no_commits.store(true, Ordering::SeqCst);
        let (scratch, repo) = committed_repo();
        let motor = test_motor(
            h.config(),
            &scratch.0.join("state"),
            Arc::new(NoSsh(AtomicUsize::new(0))),
        )
        .unwrap();
        // Two other jobs are packing.
        let mut busy = Some(motor.packing.occupy());
        let stream = motor.run(Harness::request(&repo)).unwrap();
        let id = stream.job_id;
        until("a job that waits for its turn", || {
            motor.packing.waits.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(h.runs.load(Ordering::SeqCst), 0);
        if cancelled {
            stream.cancel().unwrap();
        } else {
            busy.take();
        }
        let (_, terminal) = tokio::time::timeout(Duration::from_secs(20), records(stream))
            .await
            .expect("the wait for a turn must end");
        if cancelled {
            assert_eq!(terminal.outcome, Outcome::Cancelled, "{terminal:?}");
            assert_eq!(terminal.ran, Some(Ran::None));
        } else {
            assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
        }
        assert_eq!(h.runs.load(Ordering::SeqCst), usize::from(!cancelled));
        assert_eq!(terminal.job_id, id);
        drop(busy);
        motor.close().await;
    }
}

/// The server ends a connection on which no Run arrives within five minutes.
#[tokio::test(start_paused = true)]
async fn a_job_that_packs_for_longer_than_its_server_waits_gets_another_booking() {
    // The paused clock stands still while a blocking task runs.
    let (_release, held) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || held.recv());
    async fn until(ready: impl Fn() -> bool) {
        let started = std::time::Instant::now();
        while !ready() {
            assert!(started.elapsed() < Duration::from_secs(20), "timed out");
            std::thread::sleep(Duration::from_millis(1));
            tokio::task::yield_now().await;
        }
    }
    let h = Harness::new(Behavior::CompleteRun).await;
    h.has_no_commits.store(true, Ordering::SeqCst);
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let busy = motor.packing.occupy();
    let stream = motor.run(Harness::request(&repo)).unwrap();
    until(|| motor.packing.waits.load(Ordering::SeqCst) == 1).await;
    tokio::time::advance(Duration::from_secs(301)).await;
    let job = tokio::spawn(records(stream));
    until(|| job.is_finished()).await;
    let (_, terminal) = job.await.unwrap();
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
    let bookings: Vec<serde_json::Value> = {
        let bodies = h.lease_bodies.lock().unwrap();
        bodies
            .iter()
            .map(|body| serde_json::from_slice(body).unwrap())
            .collect()
    };
    assert_eq!(bookings.len(), 2, "{bookings:?}");
    assert_ne!(bookings[0]["job_id"], bookings[1]["job_id"]);
    assert!(bookings[0]["queue_key"].is_string());
    assert_eq!(bookings[0]["queue_key"], bookings[1]["queue_key"]);
    // Only one server got Run, and the files were packed only once.
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    assert_eq!(motor.packing.waits.load(Ordering::SeqCst), 1);
    drop(busy);
}

/// A directly configured server that has none of the commits it is asked about.
struct EmptyPeer;

impl Connector for EmptyPeer {
    fn connect(
        &self,
        _: Uuid,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = io::Result<Box<dyn crate::Duplex>>> + Send + '_>,
    > {
        Box::pin(async move {
            let (client, mut peer) = tokio::io::duplex(65536);
            tokio::spawn(async move {
                while let Ok(Some(frame)) = read_frame_async(&mut peer).await {
                    let reply = match frame {
                        Frame::Hello { .. } => Frame::Hello {
                            protocol_version: PROTOCOL_VERSION,
                            started: true,
                            default_branch_tip: false,
                            gate_jobs: true,
                            platforms: vec!["linux".into()],
                            return_paths: true,
                            return_chunked_max_bytes: None,
                            job_vm_memory_mib: None,
                            payload_records: false,
                            return_chunked: false,
                            queue_move: false,
                            sibling_paths: false,
                            dependency_deltas: false,
                        },
                        Frame::Have { .. } => Frame::HaveReply {
                            repositories: Vec::new(),
                            git_dependencies: Some(Vec::new()),
                        },
                        Frame::Run(_) => panic!("the job was sent before its files were packed"),
                        _ => continue,
                    };
                    write_frame_async(&mut peer, &reply).await.unwrap();
                }
            });
            Ok(Box::new(client) as Box<dyn crate::Duplex>)
        })
    }
}

/// A job for a directly configured server, which waits for its turn to pack.
async fn waiting_direct_job(scratch: &Path, repo: &Path) -> (Motor, JobStream) {
    let motor = direct_motor(
        Config {
            runner_instance: "test".into(),
            ..Config::default()
        },
        &scratch.join("state"),
        Arc::new(EmptyPeer),
    )
    .unwrap();
    let busy = motor.packing.occupy();
    let stream = motor.run(Harness::request(repo)).unwrap();
    until("a direct job that waits for its turn", || {
        motor.packing.waits.load(Ordering::SeqCst) == 1
    })
    .await;
    // The other jobs go on packing for as long as this one waits.
    busy.forget();
    (motor, stream)
}

#[tokio::test]
async fn a_cancel_ends_a_direct_job_that_waits_to_pack_as_cancelled() {
    let (scratch, repo) = committed_repo();
    let (motor, stream) = waiting_direct_job(&scratch.0, &repo).await;
    let id = stream.job_id;
    stream.cancel().unwrap();
    let (_, terminal) = tokio::time::timeout(Duration::from_secs(20), records(stream))
        .await
        .expect("the cancel must end the wait");
    assert_eq!(terminal.outcome, Outcome::Cancelled, "{terminal:?}");
    assert_eq!(terminal.ran, Some(Ran::None));
    // Nobody is owed the cancel any more, so the record can go after its time.
    assert!(!motor.storage.pending_cancel(id));
    motor.close().await;
}

#[tokio::test]
async fn a_stop_stores_no_result_for_a_direct_job_that_waits_to_pack() {
    let (scratch, repo) = committed_repo();
    let (motor, mut stream) = waiting_direct_job(&scratch.0, &repo).await;
    motor.hosted_cleanup.shutdown.send_replace(true);
    let record = tokio::time::timeout(Duration::from_secs(20), stream.records.recv())
        .await
        .expect("the stop must end the wait")
        .unwrap();
    assert!(record.is_err(), "{record:?}");
    let job = motor.storage.job(stream.job_id).unwrap();
    assert!(job.local_terminal.is_none(), "{:?}", job.local_terminal);
    drop(stream);
    motor.close().await;
}

#[tokio::test]
async fn a_job_that_waited_to_pack_runs_after_a_restart() {
    let h = Harness::new(Behavior::CompleteRun).await;
    h.has_no_commits.store(true, Ordering::SeqCst);
    let (scratch, repo) = committed_repo();
    let state = scratch.0.join("state");
    let open = || test_motor(h.config(), &state, Arc::new(NoSsh(AtomicUsize::new(0)))).unwrap();
    let motor = open();
    let busy = motor.packing.occupy();
    let stream = motor.run(Harness::request(&repo)).unwrap();
    let id = stream.job_id;
    until("a job that waits for its turn", || {
        motor.packing.waits.load(Ordering::SeqCst) == 1
    })
    .await;
    drop(stream);
    motor.close().await;
    drop(busy);
    let motor = open();
    motor.resume_finishes().await;
    let (_, terminal) = records(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(terminal.outcome, Outcome::Exit { code: 23 }, "{terminal:?}");
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    motor.close().await;
}
