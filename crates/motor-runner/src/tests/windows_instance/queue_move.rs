use super::*;

fn queue(runner: &Runner, f: &Fixture) -> [Uuid; 3] {
    let (request, _) = f.run("must not start during queue inspection");
    let now = runner.now();
    let mut inner = runner.core.inner.lock().unwrap();
    [1, 2, 3].map(|order| {
        let mut request = request.clone();
        let id = Uuid::now_v7();
        request.job_id = id;
        request.workspace_key = format!("{}/queue-{order}", f.key);
        request.cwd.clone_from(&request.workspace_key);
        request.gate_job = order == 2;
        request.queue_wait_limit_s = 30;
        let mut job = Job::new(id, Some(request), now, order, 4);
        job.state = JobState::Queued;
        job.queued_ms = Some(now);
        inner.jobs.insert(id, job);
        id
    })
}

fn windows_runner(f: &Fixture) -> Runner {
    let mut config = config(f);
    config.manual_tick = true;
    Runner::open_with_backend(config, Box::new(InProcessWindows)).unwrap()
}

async fn queued_heartbeat(mut stream: UnixStream, id: Uuid) -> QueueStatus {
    write_frame_async(&mut stream, &Frame::Attach(AttachRequest::new(id, 0)))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Frame::Heartbeat {
                queue_status: Some(status),
                ..
            } = read_frame_async(&mut stream).await.unwrap().unwrap()
            {
                assert_eq!(status.state, "queued");
                return status;
            }
        }
    })
    .await
    .expect("queued heartbeat not sent")
}

#[tokio::test]
async fn queue_move_heartbeats_report_dispatch_order() {
    let f = Fixture::new();
    let runner = windows_runner(&f);
    let [older, gate, later] = queue(&runner, &f);
    let (socket, server) = listener(&f, &runner);

    for (id, expected) in [(gate, 0), (older, 1), (later, 2)] {
        let status = queued_heartbeat(windows_connection(&socket).await, id).await;
        assert_eq!(status.jobs_ahead, Some(expected));
    }
    server.abort();
}

#[tokio::test]
async fn heartbeats_omit_queue_order_without_queue_move_capability() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let [older, _, _] = queue(&runner, &f);
    let (socket, server) = listener(&f, &runner);

    let status = queued_heartbeat(connect(&socket).await, older).await;
    assert_eq!(status.jobs_ahead, None);
    server.abort();
}

#[tokio::test]
async fn queue_move_withdraws_only_the_dispatch_head() {
    let f = Fixture::new();
    let runner = windows_runner(&f);
    let [older, gate, _] = queue(&runner, &f);
    let (socket, server) = listener(&f, &runner);
    let reason = RefusalReason::Unknown(QUEUE_MOVE_REASON.into());

    for (job_id, expected) in [
        (older, WithdrawOutcome::Started),
        (gate, WithdrawOutcome::Withdrawn),
    ] {
        let mut stream = windows_connection(&socket).await;
        write_frame_async(
            &mut stream,
            &Frame::Withdraw {
                job_id,
                reason: Some(reason.clone()),
                spill: false,
            },
        )
        .await
        .unwrap();
        let reply = read_next(&mut stream).await;
        let Frame::WithdrawReply { outcome } = reply else {
            panic!("expected withdraw reply for {job_id}, got {reply:?}");
        };
        assert_eq!(outcome, expected, "withdraw outcome for {job_id}");
    }
    let terminal = runner.job_status(gate).unwrap().terminal.unwrap();
    assert_eq!(terminal.outcome, Outcome::RefusedBeforeStart { reason });
    assert_eq!(terminal.ran, Some(Ran::None));
    assert!(runner.job_status(older).unwrap().terminal.is_none());
    server.abort();
}
