use super::{heartbeats, *};
use tokio::time::{self, Instant};

const QUEUE_LIMIT_S: u64 = 45;
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

async fn event_channel(f: &mut Fixture) -> tokio::net::UnixStream {
    f.runtime.recover().unwrap();
    let mut events = f.peer(53).await;
    write_frame(&mut events, &json!({"type":"event_replay","through_seq":0}))
        .await
        .unwrap();
    events
}

async fn emit(events: &mut tokio::net::UnixStream, seq: u64, kind: TenantEventKind, job: &str) {
    let mut frame = serde_json::to_value(event(seq, kind, Some(job), None)).unwrap();
    frame["type"] = json!("event");
    write_frame(events, &frame).await.unwrap();
    assert_eq!(
        read_frame(events).await.unwrap(),
        json!({"type":"ack","event_seq":seq})
    );
}

async fn attempt(
    f: &mut Fixture,
    events: &mut tokio::net::UnixStream,
    completed: &mut Vec<String>,
) -> Value {
    let (mut client, task) = tls_loopback(f.runtime.clone()).await;
    let challenge =
        super::super::transport::hello(&mut client, &f.broker_key, &f.requester, &f.claims).await;
    let auth =
        super::super::transport::respond(&mut client, &f.requester, &f.claims, challenge).await;
    if auth["type"] == "lease_refused" {
        drop(client);
        task.await.unwrap().unwrap();
        assert!(
            f.peers.try_recv().is_err(),
            "refused lease reached the runner's job channel"
        );
        assert!(!f
            .runtime
            .host
            .lock()
            .unwrap()
            .snapshot
            .leases
            .contains_key(&f.claims.jti));
        return auth;
    }
    assert_eq!(auth, json!({"type":"lease_ok"}));
    let hello = json!({"type":"hello","protocol_version":1});
    write_frame(&mut client, &hello).await.unwrap();
    let mut runner = f.peer(52).await;
    let verified = read_frame(&mut runner).await.unwrap();
    assert_eq!(verified["type"], "verified_lease");
    assert_eq!(verified["jti"], f.claims.jti);
    assert_eq!(read_frame(&mut runner).await.unwrap(), hello);
    write_frame(&mut runner, &hello).await.unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap(), hello);

    let job = &f.claims.jti;
    write_frame(
        &mut client,
        &json!({"type":"run", "job_id":job, "timeout":f.claims.max_s,
        "queue_wait_limit_s":QUEUE_LIMIT_S}),
    )
    .await
    .unwrap();
    let run = read_frame(&mut runner).await.unwrap();
    assert_eq!(run["job_id"], *job);
    assert_eq!(run["timeout"], f.claims.max_s);
    let accepted = json!({"type":"accepted","job_id":job,"queue_position":0});
    write_frame(&mut runner, &accepted).await.unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap(), accepted);
    let bundle = json!({"type":"bundle_chunk","index":0,"offset":0,"data":"AA=="});
    write_frame(&mut client, &bundle).await.unwrap();
    assert_eq!(read_frame(&mut runner).await.unwrap(), bundle);
    for (seq, kind) in [
        (1, TenantEventKind::Admitted),
        (2, TenantEventKind::Started),
        (3, TenantEventKind::Terminal),
    ] {
        emit(events, seq, kind, job).await;
    }
    completed.push(job.clone());
    let terminal =
        json!({"type":"terminal","job_id":job,"seq":1,"outcome":{"type":"exit","code":0}});
    write_frame(&mut runner, &terminal).await.unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap(), terminal);
    assert_eq!(
        read_frame(&mut client).await.unwrap()["type"],
        "hosted_terminal"
    );
    client.shutdown().await.unwrap();
    task.await.unwrap().unwrap();
    terminal
}

#[tokio::test]
async fn hold_granted_after_free_heartbeat_retries_before_upload_and_runs_once() {
    let start = Instant::now();
    time::timeout_at(start + TEST_TIMEOUT, async {
        let mut f = Fixture::new();
        let mut events = event_channel(&mut f).await;
        let at = unix_ms();
        let mut publisher = Heartbeats::new(f.runtime.clone());
        f.set_memory(6144);
        publisher.step(at).unwrap();
        let free = heartbeats::latest(&f);
        assert_eq!(free.free_vcpus, 8);

        let mut granted = heartbeats::reply(0);
        granted["status"]["hold"] = json!({"state":"granted"});
        f.reply(granted);
        let mut completed = Vec::new();
        // The last heartbeat still advertises free slots; only the live status
        // read can see this hold before the caller sends Run.
        assert_eq!(
            attempt(&mut f, &mut events, &mut completed).await,
            json!({"type":"lease_refused","reason":"capacity"})
        );
        assert!(completed.is_empty());

        publisher.step(at + 15_000).unwrap();
        let held = heartbeats::latest(&f);
        assert!(held.healthy);
        assert_eq!(held.free_vcpus, 0);
        let (broker, mut placement) = tokio::sync::watch::channel(held);
        let next_lease = placement.wait_for(|h| h.healthy && h.free_vcpus >= 4);
        tokio::pin!(next_lease);
        tokio::select! {
            biased;
            _ = &mut next_lease => panic!("the broker placed a retry during the hold"),
            _ = std::future::ready(()) => {},
        }
        assert!(f.peers.try_recv().is_err());

        f.set_memory(6144);
        let release_ms = at + 30_000;
        publisher.step(release_ms).unwrap();
        broker.send(heartbeats::latest(&f)).unwrap();
        assert_eq!(next_lease.await.unwrap().free_vcpus, 8);
        // A broker issues a distinct lease ID for the same caller's retry.
        f.claims.jti = super::super::JOB2.into();
        let retry_ms = release_ms + 1;
        assert!(retry_ms < at + QUEUE_LIMIT_S * 1000);
        let result = attempt(&mut f, &mut events, &mut completed).await;
        assert_eq!(result["outcome"], json!({"type":"exit","code":0}));
        assert_eq!(completed, [super::super::JOB2]);
        assert!(f.peers.try_recv().is_err());
    })
    .await
    .expect("release and the retry must fit the original queue limit");
}

#[tokio::test]
async fn waiting_hold_admits_only_jobs_that_fit_the_advertised_deadline() {
    time::timeout(TEST_TIMEOUT, async {
        let mut f = Fixture::new();
        let mut events = event_channel(&mut f).await;
        let at = unix_ms();
        let until = at + 90_000;
        let mut waiting = heartbeats::reply(1);
        waiting["status"]["hold"] = json!({"state":"waiting","accept_until_ms":until});
        f.reply(waiting);
        Heartbeats::new(f.runtime.clone()).step(at).unwrap();
        let published = heartbeats::latest(&f);
        assert_eq!(published.free_vcpus, 4);
        assert_eq!(published.accept_until_ms, Some(until));

        let mut completed = Vec::new();
        // Even a lease that arrives despite the deadline must not upload.
        f.claims.max_s = 120;
        let late = attempt(&mut f, &mut events, &mut completed).await;
        assert_eq!(late, json!({"type":"lease_refused","reason":"capacity"}));
        assert!(completed.is_empty());

        f.claims.jti = super::super::JOB2.into();
        f.claims.max_s = 30;
        let fits = attempt(&mut f, &mut events, &mut completed).await;
        assert_eq!(fits["outcome"], json!({"type":"exit","code":0}));
        assert_eq!(completed, [super::super::JOB2]);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn live_status_failure_refuses_a_verified_run_but_bad_signatures_do_not_probe() {
    time::timeout(TEST_TIMEOUT, async {
        let f = Fixture::new();
        f.set_memory(6144);
        Heartbeats::new(f.runtime.clone()).step(unix_ms()).unwrap();
        *f.runner.status.lock().unwrap() = Err("local runner channel timed out");
        let wrong_key = SigningKey::from_bytes(&[7; 32]);
        for (requester, reason, reads) in [(&wrong_key, "auth", 1), (&f.requester, "capacity", 2)] {
            let (mut client, task) = tls_loopback(f.runtime.clone()).await;
            let challenge =
                super::super::transport::hello(&mut client, &f.broker_key, &f.requester, &f.claims)
                    .await;
            let response =
                super::super::transport::respond(&mut client, requester, &f.claims, challenge)
                    .await;
            assert_eq!(response, json!({"type":"lease_refused","reason":reason}));
            assert_eq!(f.runner.status_reads.load(Ordering::Relaxed), reads);
            task.await.unwrap().unwrap();
        }
        assert!(f.runtime.host.lock().unwrap().snapshot.leases.is_empty());
    })
    .await
    .unwrap();
}
