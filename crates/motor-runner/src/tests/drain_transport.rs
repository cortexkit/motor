use super::*;
use tokio::io::{AsyncWriteExt, DuplexStream};

async fn reply(socket: &mut DuplexStream) -> Frame {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = read_frame_async(socket).await.unwrap().expect("drain EOF");
            if !matches!(frame, Frame::Heartbeat { .. }) {
                return frame;
            }
        }
    })
    .await
    .expect("drain reply did not arrive")
}

async fn open(
    runner: &Runner,
    deadline_s: u64,
) -> (DuplexStream, tokio::task::JoinHandle<io::Result<()>>) {
    let (mut socket, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(crate::server::local_channel(
        runner.clone(),
        server,
        std::time::Instant::now(),
        false,
    ));
    write_frame_async(
        &mut socket,
        &crate::runner_hello(runner.config(), true, false, false),
    )
    .await
    .unwrap();
    assert!(matches!(reply(&mut socket).await, Frame::Hello { .. }));
    write_frame_async(
        &mut socket,
        &Frame::Drain {
            deadline_s,
            exit_after: false,
        },
    )
    .await
    .unwrap();
    (socket, task)
}

#[tokio::test]
async fn silent_drains_survive_wire_inactivity_and_detach_on_eof() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    config.disable_warm_builds = true;
    let runner = Runner::open(config).unwrap();
    let (request, bytes) = f.run("exec sleep 300");
    f.submit(&runner, &request, &bytes);
    wait_for(|| {
        runner.tick().unwrap();
        runner.core.inner.lock().unwrap().jobs[&request.job_id]
            .started
            .is_some()
    })
    .await;

    let (mut waiting, waiting_task) = open(&runner, 1200).await;
    wait_for(|| runner.is_draining()).await;
    let (mut disconnecting, disconnecting_task) = open(&runner, 600).await;
    wait_for(|| runner.drain_retry_after_ms() <= 600_000).await;

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(runner.drain_result(), None);

    // Only close the client's write half: the server can still send heartbeats.
    // The reader must detect EOF even after more than 60 seconds of silence.
    disconnecting.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), disconnecting_task)
        .await
        .expect("drain waiter did not detach on client EOF")
        .unwrap()
        .unwrap();
    assert_eq!(runner.drain_result(), None);

    // The engine uses a real monotonic clock. Shorten the existing episode's
    // deadline through another owner connection while the job is still running.
    let (mut expiring, expiring_task) = open(&runner, 0).await;
    let timed_out = Frame::DrainReply {
        timed_out: true,
        restart_recoverable_jobs: Some(0),
    };
    assert_eq!(reply(&mut expiring).await, timed_out);
    assert_eq!(reply(&mut waiting).await, timed_out);
    expiring_task.await.unwrap().unwrap();
    waiting_task.await.unwrap().unwrap();
    assert!(runner
        .job_status(request.job_id)
        .unwrap()
        .terminal
        .is_none());
    assert!(runner.is_draining());
    assert!(!runner.drain_should_exit());
}
