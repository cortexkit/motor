use super::*;
use ed25519_dalek::{Signer, SigningKey};
use motor_lease::{Jwks, JwksKey, RequesterJwk};
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio::io::{DuplexStream, ReadBuf};

async fn challenge(
    client: &mut DuplexStream,
    claims: &Claims,
    broker: &SigningKey,
    requester: &SigningKey,
    signer: &SigningKey,
) -> Value {
    let token = motor_lease::sign_token(claims, "key", broker).unwrap();
    let requester_jwk = RequesterJwk::from_key(&requester.verifying_key());
    write_frame(
        client,
        &json!({"type":"lease_hello","v":1,"token":token,"requester_jwk":requester_jwk}),
    )
    .await
    .unwrap();
    let challenge: Challenge = serde_json::from_value(read_frame(client).await.unwrap()).unwrap();
    let sig = motor_lease::base64url(
        &signer
            .sign(&motor_lease::challenge_bytes(&challenge, claims).unwrap())
            .to_bytes(),
    );
    write_frame(client, &json!({"type":"challenge_response","sig":sig}))
        .await
        .unwrap();
    read_frame(client).await.unwrap()
}

async fn request_replay(client: &mut DuplexStream, from_seq: u64) {
    write_frame(client, &hello()).await.unwrap();
    next_type(client, "hello").await;
    attach(client, from_seq).await;
}

async fn attach(client: &mut DuplexStream, from_seq: u64) {
    write_frame(
        client,
        &json!({"type":"attach","job_id":JOB,"from_seq":from_seq}),
    )
    .await
    .unwrap();
}

async fn append(runtime: &Runtime, frame: Value) {
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &frame).await.unwrap();
    runtime
        .job_stream(JOB)
        .unwrap()
        .with_store(|store| store.append(&bytes))
        .unwrap();
}

fn signed_fixture() -> (Arc<Runtime>, SigningKey, SigningKey, Claims) {
    let (runtime, _, _) = fixture();
    let broker = SigningKey::from_bytes(&[7; 32]);
    let requester = SigningKey::from_bytes(&[8; 32]);
    runtime
        .keys
        .write()
        .unwrap()
        .refresh(Ok(Jwks {
            keys: vec![JwksKey::from_key("key", &broker.verifying_key())],
        }))
        .unwrap();
    let mut c = claims(JOB);
    c.mem_mib = 16384;
    c.mem_burst_mib = Some(8192);
    c.cnf.jkt = RequesterJwk::from_key(&requester.verifying_key())
        .thumbprint()
        .unwrap();
    runtime
        .host
        .lock()
        .unwrap()
        .record_host_resources(HostResources {
            at_ms: unix_ms(),
            job_vm_headroom_mib: u64::MAX,
            available_mem_mib: 100_000,
            vcpu_ceiling: 2,
            permit_budget: 4,
        });
    (runtime, broker, requester, c)
}

async fn check_replacement(client_closed: bool) {
    let (runtime, broker, requester, mut c) = signed_fixture();
    let run_id = {
        let mut host = runtime.host.lock().unwrap();
        let id = host.claim(c.clone(), unix_ms()).unwrap().0;
        host.delivered(id).unwrap();
        id
    };
    c.purpose = Purpose::Attach;

    append(&runtime, json!({"type":"started","job_id":JOB,"seq":0})).await;

    let (mut old_client, old_server) = tokio::io::duplex(8192);
    let mut old_task = std::pin::pin!(super::super::super::serve(runtime.clone(), old_server));
    tokio::select! {
        biased;
        outcome = &mut old_task => panic!("initial Attach closed: {outcome:?}"),
        () = async {
            assert_eq!(challenge(&mut old_client, &c, &broker, &requester, &requester).await,
                json!({"type":"lease_ok"}));
            request_replay(&mut old_client, 0).await;
            assert_eq!(next_type(&mut old_client, "started").await["seq"], 0);
        } => {}
    }
    let old_id = run_id + 1;

    // Let admission proceed before polling the earlier relay again. Closing
    // the client does not itself remove the server's admission record.
    let mut old_client = if client_closed {
        drop(old_client);
        None
    } else {
        Some(old_client)
    };
    assert!(runtime.host.lock().unwrap().connection_live(old_id));
    append(
        &runtime,
        json!({"type":"output","seq":1,"stream":"stdout","bytes":"b25l"}),
    )
    .await;
    append(
        &runtime,
        json!({"type":"output","seq":2,"stream":"stdout","bytes":"dHdv"}),
    )
    .await;

    let (mut unverified, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(super::super::super::serve(runtime.clone(), server));
    assert_eq!(
        challenge(&mut unverified, &c, &broker, &requester, &broker).await,
        json!({"type":"lease_refused","reason":"auth"})
    );
    task.await.unwrap().unwrap();
    assert!(runtime.host.lock().unwrap().connection_live(old_id));

    let mut other_workspace = c.clone();
    other_workspace.workspace_key_hash = Some(motor_lease::base64url(&[6; 32]));
    let (mut mismatched, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(super::super::super::serve(runtime.clone(), server));
    assert_eq!(
        challenge(
            &mut mismatched,
            &other_workspace,
            &broker,
            &requester,
            &requester
        )
        .await,
        json!({"type":"lease_refused","reason":"auth"})
    );
    task.await.unwrap().unwrap();
    assert!(runtime.host.lock().unwrap().connection_live(old_id));

    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(super::super::super::serve(runtime.clone(), server));
    assert_eq!(
        challenge(&mut client, &c, &broker, &requester, &requester).await,
        json!({"type":"lease_ok"}),
        "verified replacement must be admitted"
    );
    old_task.await.unwrap();
    if let Some(client) = old_client.as_mut() {
        // The silent peer never closes; the host must end its old stream.
        let mut remaining = Vec::new();
        client.read_to_end(&mut remaining).await.unwrap();
        assert!(remaining.is_empty());
    }
    {
        let host = runtime.host.lock().unwrap();
        assert!(!host.connection_live(old_id));
        assert!(host.connection_live(run_id));
    }
    request_replay(&mut client, 1).await;
    assert_eq!(next_type(&mut client, "output").await["seq"], 1);
    assert_eq!(next_type(&mut client, "output").await["seq"], 2);
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn verified_attach_replaces_disconnected_client_before_connection_cleanup() {
    tokio::time::timeout(Duration::from_secs(10), check_replacement(true))
        .await
        .unwrap();
}

#[tokio::test]
async fn verified_attach_replaces_vanished_client_without_waiting_for_eof() {
    tokio::time::timeout(Duration::from_secs(10), check_replacement(false))
        .await
        .unwrap();
}

#[derive(Default)]
struct Blackhole {
    active: AtomicBool,
    blocked: tokio::sync::Notify,
}

struct BlackholeSocket(DuplexStream, Arc<Blackhole>);

impl AsyncRead for BlackholeSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for BlackholeSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.1.active.load(Ordering::Acquire) {
            self.1.blocked.notify_one();
            return Poll::Pending;
        }
        Pin::new(&mut self.0).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

async fn blackholed_run(
    runtime: &Arc<Runtime>,
    c: &Claims,
    broker: &SigningKey,
    requester: &SigningKey,
) -> (DuplexStream, tokio::task::JoinHandle<Result<()>>) {
    {
        let mut host = runtime.host.lock().unwrap();
        let id = host.claim(c.clone(), unix_ms()).unwrap().0;
        host.begin_job_boot(JOB).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
        host.close(id).unwrap();
    }
    append(runtime, json!({"type":"started","job_id":JOB,"seq":0})).await;

    let (mut run_client, run_server) = tokio::io::duplex(8192);
    let blackhole = Arc::new(Blackhole::default());
    let run_task = tokio::spawn(super::super::super::serve(
        runtime.clone(),
        BlackholeSocket(run_server, blackhole.clone()),
    ));
    assert_eq!(
        challenge(&mut run_client, c, broker, requester, requester).await,
        json!({"type":"lease_ok"})
    );
    write_frame(&mut run_client, &hello()).await.unwrap();
    next_type(&mut run_client, "hello").await;
    blackhole.active.store(true, Ordering::Release);
    attach(&mut run_client, 0).await;
    // The Run relay now waits inside a replay write. Keep the peer open so
    // only a host-side detach can free it.
    blackhole.blocked.notified().await;
    (run_client, run_task)
}

#[tokio::test]
async fn verified_attach_gets_keepalive_and_terminal_behind_blackholed_run() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (runtime, broker, requester, mut c) = signed_fixture();
        let (mut run_client, run_task) = blackholed_run(&runtime, &c, &broker, &requester).await;
        c.purpose = Purpose::Attach;
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(super::super::super::serve(runtime.clone(), server));
        assert_eq!(
            challenge(&mut client, &c, &broker, &requester, &requester).await,
            json!({"type":"lease_ok"})
        );
        request_replay(&mut client, 1).await;
        let keepalive = tokio::time::timeout(
            stream::CLIENT_HEARTBEAT + Duration::from_secs(2),
            read_frame(&mut client),
        )
        .await
        .expect("Attach missed its keepalive behind a blackholed Run write")
        .unwrap();
        assert_eq!(keepalive["type"], "heartbeat");
        run_task.await.unwrap().unwrap();
        assert_eq!(run_client.read(&mut [0]).await.unwrap(), 0);

        let terminal = json!({"type":"terminal","job_id":JOB,"outcome":{"type":"exit","code":0},
            "wall_ms":1,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote",
            "tree_hash":null,"workspace_changes":null,"last_seq":0});
        runtime.observe_job_frame(JOB, &terminal).unwrap();
        append(&runtime, terminal.clone()).await;
        assert_eq!(next_type(&mut client, "terminal").await, terminal);
        drop(client);
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn blackholed_replay_write_times_out_without_ending_job() {
    let (runtime, broker, requester, c) = signed_fixture();
    let (mut run_client, task) = tokio::time::timeout(
        Duration::from_secs(10),
        blackholed_run(&runtime, &c, &broker, &requester),
    )
    .await
    .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(!task.is_finished());
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("a replay write went on beyond its 30 s timeout")
        .unwrap()
        .unwrap();
    assert_eq!(run_client.read(&mut [0]).await.unwrap(), 0);
    let host = runtime.host.lock().unwrap();
    assert!(!host.snapshot.per_job.executions[JOB].ended);
    assert!(host.snapshot.leases[JOB].delivered);
}

#[tokio::test(start_paused = true)]
async fn a_slow_caller_that_keeps_reading_gets_its_whole_frame() {
    let frame = json!({"type":"started","job_id":JOB,"seq":0});
    let length = serde_json::to_vec(&frame).unwrap().len() + 4;
    let (runtime, _, _) = fixture();
    let c = claims(JOB);
    claim(&runtime, &c);
    append(&runtime, frame.clone()).await;
    let (mut client, mut server) = tokio::io::duplex(8);
    let server = tokio::spawn(async move {
        serve_stream(&runtime, &c, &mut server, false, Reader::default(), true).await
    });
    let started = tokio::time::Instant::now();
    let mut bytes = vec![0; length];
    for part in bytes.chunks_mut(8) {
        // Longer than a 30-second limit for the whole frame would allow.
        tokio::time::sleep(Duration::from_secs(20)).await;
        client.read_exact(part).await.unwrap();
    }
    assert!(started.elapsed() > Duration::from_secs(60));
    assert_eq!(crate::replay::decode(&bytes).unwrap(), frame);
    server.abort();
}

/// Checks that a cancel reaches the runner although a caller has read almost
/// none of a long replay: that caller's own cancel, or another connection's.
async fn cancel_during_a_long_replay(from_another_connection: bool) {
    const OUTPUTS: u64 = 40;
    let (runtime, _, _) = fixture();
    let mut c = claims(JOB);
    let id = claim(&runtime, &c);
    c.purpose = Purpose::Attach;
    {
        let mut host = runtime.host.lock().unwrap();
        host.begin_job_boot(JOB).unwrap().unwrap();
        host.job_runner_hello(JOB).unwrap();
        host.delivered(id).unwrap();
    }
    append(&runtime, json!({"type":"started","job_id":JOB,"seq":0})).await;
    let bytes = "A".repeat(64 * 1024);
    for seq in 1..=OUTPUTS {
        append(
            &runtime,
            json!({"type":"output","seq":seq,"stream":"stdout","bytes":bytes}),
        )
        .await;
    }
    let mut runner = runtime.job_stream(JOB).unwrap().runner_for_test();
    let connect = || {
        let (runtime, c) = (runtime.clone(), c.clone());
        let (client, mut server) = tokio::io::duplex(8192);
        let task = tokio::spawn(async move {
            serve_stream(&runtime, &c, &mut server, true, Reader::default(), false).await
        });
        (client, task)
    };
    let (mut slow, slow_task) = connect();
    request_replay(&mut slow, 0).await;
    // The first frame shows that the replay has begun. The rest of it waits
    // for this caller to read on.
    assert_eq!(read_frame(&mut slow).await.unwrap()["seq"], 0);
    let cancel = json!({"type":"cancel","job_id":JOB});
    let other = if from_another_connection {
        let (mut other, other_task) = connect();
        request_replay(&mut other, OUTPUTS + 1).await;
        write_frame(&mut other, &cancel).await.unwrap();
        Some((other, other_task))
    } else {
        write_frame(&mut slow, &cancel).await.unwrap();
        None
    };
    let (request, reply) = tokio::time::timeout(Duration::from_secs(20), runner.recv())
        .await
        .expect("a cancel waits for a slow caller to read its replay")
        .unwrap();
    assert_eq!(request, cancel);
    let answer = json!({"type":"cancel_reply","job_id":JOB});
    let mut answer_bytes = Vec::new();
    write_frame(&mut answer_bytes, &answer).await.unwrap();
    reply.send(answer_bytes).unwrap();
    if let Some((mut other, other_task)) = other {
        assert_eq!(next_type(&mut other, "cancel_reply").await, answer);
        other_task.abort();
    }
    // The slow caller still gets every frame whole and in order.
    let mut seen = Vec::new();
    let mut answered_after = None;
    while seen.len() < OUTPUTS as usize {
        let frame = read_frame(&mut slow).await.unwrap();
        match frame["type"].as_str() {
            Some("output") => seen.push(frame["seq"].as_u64().unwrap()),
            Some("cancel_reply") => answered_after = Some(seen.len()),
            other => assert_eq!(other, Some("heartbeat")),
        }
    }
    assert_eq!(seen, (1..=OUTPUTS).collect::<Vec<_>>());
    if from_another_connection {
        assert_eq!(answered_after, None);
    } else {
        assert!(answered_after.is_some_and(|frames| frames <= 2));
    }
    slow_task.abort();
}

#[tokio::test]
async fn a_slow_callers_cancel_does_not_wait_until_it_has_read_the_replay() {
    cancel_during_a_long_replay(false).await;
}

#[tokio::test]
async fn a_slow_caller_does_not_hold_up_the_cancel_of_another_connection() {
    cancel_during_a_long_replay(true).await;
}

#[tokio::test]
async fn an_idle_caller_reads_the_replay_only_when_it_changes() {
    let (runtime, _, _) = fixture();
    let c = claims(JOB);
    claim(&runtime, &c);
    let started = json!({"type":"started","job_id":JOB,"seq":0});
    append(&runtime, started.clone()).await;
    let stream = runtime.job_stream(JOB).unwrap();
    let (mut client, mut server) = tokio::io::duplex(8192);
    let serving = runtime.clone();
    let server = tokio::spawn(async move {
        serve_stream(&serving, &c, &mut server, false, Reader::default(), true).await
    });
    assert_eq!(read_frame(&mut client).await.unwrap(), started);
    let reads = || stream.with_store(|store| Ok(store.cursor_reads())).unwrap();
    // After the first frame the host looks once more before it waits. On a
    // loaded machine that can take a while.
    let before = tokio::time::timeout(Duration::from_secs(5), async {
        let mut last = reads();
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = reads();
            if now == last {
                return now;
            }
            last = now;
        }
    })
    .await
    .expect("an idle caller must stop reading the replay");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(reads(), before);

    // Below the host's heartbeat interval, which would also wake the caller.
    let limit = Duration::from_secs(5);
    for seq in 1..=50 {
        let output = json!({"type":"output","seq":seq,"stream":"stdout","bytes":"eA=="});
        append(&runtime, output.clone()).await;
        let frame = tokio::time::timeout(limit, read_frame(&mut client))
            .await
            .expect("a stored frame must wake the caller")
            .unwrap();
        assert_eq!(frame, output);
    }
    // A replay that fails wakes the caller too.
    assert!(stream
        .with_store(|_| Err::<(), _>(anyhow::anyhow!("disk failed")))
        .is_err());
    let frame = tokio::time::timeout(limit, read_frame(&mut client))
        .await
        .expect("a failed replay must wake the caller")
        .unwrap();
    assert_eq!(frame["outcome"]["type"], "outcome_unknown");
    assert!(matches!(
        server.await.unwrap().unwrap(),
        ConnectionEnd::SentFinalFrames
    ));
}

#[test]
fn replay_timeout_logs_frame_progress() {
    let frame = json!({"type":"started","job_id":JOB,"seq":0});
    let frame_bytes = serde_json::to_vec(&frame).unwrap().len() + 4;
    let logs = crate::test_logs::capture(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let (runtime, _, _) = fixture();
                let c = claims(JOB);
                claim(&runtime, &c);
                append(&runtime, frame).await;
                let (_client, mut server) = tokio::io::duplex(3);
                let end = serve_stream(&runtime, &c, &mut server, false, Reader::default(), true)
                    .await
                    .unwrap();
                assert!(matches!(end, ConnectionEnd::ReplayWriteTimedOut));
            });
    });
    let line = logs
        .iter()
        .find(|line| line.contains("job_stream_ended"))
        .expect("missing stream end log");
    for expected in [
        "WARN".to_string(),
        format!("jti=\"{JOB}\""),
        "reason=\"ReplayWriteTimedOut\"".to_string(),
        "attached=true".to_string(),
        "replay_cursor=1".to_string(),
        "last_delivered_seq=None".to_string(),
        format!("frame_bytes=Some({frame_bytes})"),
        "accepted_bytes=Some(3)".to_string(),
    ] {
        assert!(line.contains(&expected), "missing {expected} in {line}");
    }
}

#[tokio::test]
async fn run_replay_timeout_before_delivery_settles_as_never_started() {
    let (runtime, _, storage) = fixture();
    let id = claim(&runtime, &claims(JOB));
    assert!(!runtime.host.lock().unwrap().snapshot.leases[JOB].delivered);

    // Simulate the relay reporting a timed-out replay write. A Run whose
    // reservation has not been delivered still needs ordinary cleanup.
    let guard = super::super::super::ConnectionGuard {
        runtime: runtime.clone(),
        id,
        alive: Arc::new(AtomicBool::new(true)),
        tenant: JOB.into(),
        jti: JOB.into(),
        purpose: Purpose::Run,
        armed: true,
    };
    guard
        .finish_per_job(Ok(ConnectionEnd::ReplayWriteTimedOut))
        .await
        .unwrap();

    let host = runtime.host.lock().unwrap();
    assert!(!host.connection_live(id));
    assert!(host.snapshot.per_job.executions[JOB].ended);
    let frames = host.host_settled_frames(JOB, 0).unwrap();
    let terminal = frames
        .iter()
        .find(|frame| frame["type"] == "terminal")
        .unwrap();
    assert_eq!(terminal["ran"], "none");
    assert_eq!(terminal["outcome"]["type"], "refused_before_start");
    assert_eq!(storage.releases.lock().unwrap()[JOB], 1);
}

/// A peer that stops acknowledging writes on demand, like a client whose
/// address changed under an open connection.
async fn blackholed_attach(
    runtime: &Arc<Runtime>,
    c: &Claims,
    broker: &SigningKey,
    requester: &SigningKey,
) -> (
    DuplexStream,
    Arc<Blackhole>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (mut client, server) = tokio::io::duplex(8192);
    let blackhole = Arc::new(Blackhole::default());
    let task = tokio::spawn(super::super::super::serve(
        runtime.clone(),
        BlackholeSocket(server, blackhole.clone()),
    ));
    assert_eq!(
        challenge(&mut client, c, broker, requester, requester).await,
        json!({"type":"lease_ok"})
    );
    request_replay(&mut client, 1).await;
    (client, blackhole, task)
}

// The original Run relay and then the first reattach both lose their client
// without a close reaching the host, and each blocks in a replay write. The
// next verified reattach must still be admitted, and must replay at once
// instead of waiting behind the stuck connections. Restoring the older rule
// that refused an Attach while another Attach for the job was registered
// makes the second reattach fail with `auth`.
#[tokio::test]
async fn reattach_after_stuck_attach_and_blackholed_run_is_admitted_and_replays() {
    let logs = crate::test_logs::Capture::start();
    tokio::time::timeout(Duration::from_secs(30), async {
        let (runtime, broker, requester, mut c) = signed_fixture();
        let (_run_client, run_task) = blackholed_run(&runtime, &c, &broker, &requester).await;
        c.purpose = Purpose::Attach;

        let (mut first, first_hole, first_task) =
            blackholed_attach(&runtime, &c, &broker, &requester).await;
        run_task.await.unwrap().unwrap();
        append(
            &runtime,
            json!({"type":"output","seq":1,"stream":"stdout","bytes":"b25l"}),
        )
        .await;
        assert_eq!(next_type(&mut first, "output").await["seq"], 1);

        // The first reattach's client vanishes while the host is writing to it.
        first_hole.active.store(true, Ordering::Release);
        append(
            &runtime,
            json!({"type":"output","seq":2,"stream":"stdout","bytes":"dHdv"}),
        )
        .await;
        first_hole.blocked.notified().await;
        assert!(!first_task.is_finished());

        let (mut second, server) = tokio::io::duplex(8192);
        let second_task = tokio::spawn(super::super::super::serve(runtime.clone(), server));
        assert_eq!(
            challenge(&mut second, &c, &broker, &requester, &requester).await,
            json!({"type":"lease_ok"}),
            "a reattach must not be refused because an earlier one is stuck"
        );
        request_replay(&mut second, 2).await;
        // Well inside the replay write timeout: admission itself must free
        // the replay lock the stuck connection held.
        let output = tokio::time::timeout(Duration::from_secs(5), next_type(&mut second, "output"))
            .await
            .expect("the new reattach waited behind the stuck one");
        assert_eq!(output["seq"], 2);
        tokio::time::timeout(Duration::from_secs(5), first_task)
            .await
            .expect("the displaced reattach kept running")
            .unwrap()
            .unwrap();

        let terminal = json!({"type":"terminal","job_id":JOB,"outcome":{"type":"exit","code":0},
            "wall_ms":1,"queue_wait_ms":0,"bundle_bytes":0,"ran":"remote",
            "tree_hash":null,"workspace_changes":null,"last_seq":2});
        runtime.observe_job_frame(JOB, &terminal).unwrap();
        append(&runtime, terminal.clone()).await;
        assert_eq!(next_type(&mut second, "terminal").await, terminal);
        drop(second);
        second_task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
    assert!(
        !logs
            .lines()
            .iter()
            .any(|line| line.contains("job_claim_refused")),
        "{:?}",
        logs.lines()
    );
}

#[test]
fn refused_job_claim_logs_its_check() {
    let (runtime, _, _, c) = signed_fixture();
    let mut host = runtime.host.lock().unwrap();
    host.claim(c.clone(), unix_ms()).unwrap();
    let lines = crate::test_logs::capture(|| {
        assert!(matches!(
            host.claim(c.clone(), unix_ms()),
            Err(crate::state::Error::Refused(Refusal::Auth))
        ));
    });
    assert!(
        lines.iter().any(|line| line.contains("job_claim_refused")
            && line.contains("check=\"run_connection_live\"")
            && line.contains("purpose=\"run\"")
            && line.contains(&format!("jti={JOB}"))),
        "{lines:?}"
    );

    let mut unknown = c;
    unknown.jti = "00000000-0000-4000-8000-0000000000ff".into();
    unknown.purpose = Purpose::Attach;
    let lines = crate::test_logs::capture(|| {
        assert!(host.claim(unknown, unix_ms()).is_err());
    });
    assert!(
        lines.iter().any(|line| line.contains("job_claim_refused")
            && line.contains("check=\"attach_without_execution\"")
            && line.contains("purpose=\"attach\"")),
        "{lines:?}"
    );
}
