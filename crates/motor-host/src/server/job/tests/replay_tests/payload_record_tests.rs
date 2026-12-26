//! File chunks between a client and the host can travel as payload records:
//! their bytes as they are, instead of as base64 in JSON. A client gets them
//! only if its own Hello asked for them, and the job's runner never does.
use super::*;
use motor_protocol::{
    decode_payload_record, encode_payload_record, BytePayload, DecodedFrame, Frame,
    ReturnManifestEntry,
};
use rand::{rngs::StdRng, RngCore, SeedableRng};

fn payload_hello() -> Value {
    let mut hello = hello();
    hello["payload_records"] = json!(true);
    hello
}

fn random_bytes(length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    StdRng::seed_from_u64(length as u64).fill_bytes(&mut bytes);
    bytes
}

fn upload_chunk(offset: usize, data: &[u8]) -> Frame {
    Frame::BundleChunk {
        index: 0,
        offset: offset as u64,
        data: BytePayload(data.to_vec()),
    }
}

fn return_chunk(seq: u64, offset: usize, data: &[u8]) -> Value {
    serde_json::to_value(Frame::ReturnChunk(motor_protocol::ReturnChunk::new(
        JOB.parse().unwrap(),
        seq,
        0,
        offset as u64,
        BytePayload(data.to_vec()),
    )))
    .unwrap()
}

fn return_manifest(seq: u64, chunks: usize, total: usize) -> Value {
    json!({"type":"return_manifest","seq":seq,"job_id":JOB,"cap_bytes":134217728,"total_bytes":total,
        "files":[ReturnManifestEntry::returned("/out", total as u64, "0".repeat(64)).with_chunks(chunks as u32)]})
}

/// The next frame as it stands on the wire, without assuming that it is JSON.
async fn next_wire(client: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    loop {
        let length = client.read_u32().await.unwrap() as usize;
        let mut wire = vec![0; length + 4];
        wire[..4].copy_from_slice(&(length as u32).to_be_bytes());
        client.read_exact(&mut wire[4..]).await.unwrap();
        if !wire[4..].starts_with(b"{") || !is_heartbeat(&wire) {
            return wire;
        }
    }
}

fn is_heartbeat(wire: &[u8]) -> bool {
    crate::replay::decode(wire).unwrap()["type"] == "heartbeat"
}

fn is_payload_record(wire: &[u8]) -> bool {
    wire[4] == 0
}

fn decoded(wire: &[u8]) -> Frame {
    match motor_protocol::decode_frame(&wire[4..]).unwrap() {
        DecodedFrame::Frame(frame) => frame,
        DecodedFrame::Unknown(_) => panic!("unknown frame"),
    }
}

/// Everything that a new connection with this Hello reads from `from_seq` on.
async fn read_replay(runtime: &Arc<Runtime>, hello: Value, from_seq: u64) -> Vec<Vec<u8>> {
    let mut c = claims(JOB);
    c.purpose = Purpose::Attach;
    let id = claim(runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello).await.unwrap();
    assert_eq!(
        next_type(&mut client, "hello").await["payload_records"],
        true
    );
    write_frame(
        &mut client,
        &json!({"type":"attach","job_id":JOB,"from_seq":from_seq}),
    )
    .await
    .unwrap();
    let mut frames = Vec::new();
    loop {
        frames.push(next_wire(&mut client).await);
        let last = frames.last().unwrap();
        if !is_payload_record(last) && crate::replay::decode(last).unwrap()["type"] == "terminal" {
            break;
        }
    }
    drop(client);
    task.await.unwrap().unwrap();
    runtime.host.lock().unwrap().close(id).unwrap();
    frames
}

#[tokio::test]
async fn returned_files_are_payload_records_only_for_the_connection_that_asked() {
    const CHUNKS: usize = 20;
    const CHUNK: usize = 500_000;
    let file = random_bytes(CHUNKS * CHUNK);
    let (runtime, fake, _storage) = fixture();
    let (client, task, mut guest) = launched(&runtime, &fake).await;
    drop(client);
    task.await.unwrap().unwrap();
    let mut sent = vec![json!({"type":"started","seq":0,"job_id":JOB})];
    for (index, data) in file.chunks(CHUNK).enumerate() {
        sent.push(return_chunk(1 + index as u64, index * CHUNK, data));
    }
    sent.push(return_manifest(1 + CHUNKS as u64, CHUNKS, file.len()));
    for frame in &sent {
        write_frame(&mut guest, frame).await.unwrap();
    }
    guest.write_all(records().last().unwrap()).await.unwrap();
    assert_eq!(guest_frame(&mut guest).await["type"], "terminal_stored");
    power_off(&runtime, &fake);

    let old = read_replay(&runtime, hello(), 0).await;
    assert_eq!(old.len(), CHUNKS + 3);
    for (wire, frame) in old.iter().zip(&sent) {
        assert_eq!(crate::replay::decode(wire).unwrap(), *frame);
    }

    let new = read_replay(&runtime, payload_hello(), 0).await;
    assert_eq!(new.len(), old.len());
    let mut received = Vec::new();
    for (new, old) in new.iter().zip(&old) {
        if !is_payload_record(new) {
            assert_eq!(new, old);
            assert_ne!(
                crate::replay::decode(new).unwrap()["type"],
                "return_chunk",
                "a chunk came as JSON although the client asked for records"
            );
            continue;
        }
        let frame = decoded(new);
        assert_eq!(frame, decoded(old));
        let Frame::ReturnChunk(chunk) = frame else {
            panic!("only chunks are payload records")
        };
        received.extend_from_slice(chunk.data());
    }
    assert!(received == file);
    let on_the_wire: usize = new.iter().map(Vec::len).sum();
    assert!(on_the_wire < file.len() + file.len() / 100, "{on_the_wire}");
    assert!(old.iter().map(Vec::len).sum::<usize>() > file.len() * 13 / 10);

    // The client went on with an older version, in the middle of the files. It
    // reads the same stored frames as if nobody had asked for records before.
    assert!(read_replay(&runtime, hello(), 7).await == old[7..]);
    // And the other way around.
    assert!(read_replay(&runtime, payload_hello(), 7).await == new[7..]);
}

/// A client sends requests while the host writes returned files to it. The
/// answers go between two records, never into one.
#[tokio::test]
async fn an_answer_never_splits_a_payload_record() {
    const CHUNKS: u64 = 12;
    const CHUNK: usize = 60_000;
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
    let file = random_bytes(CHUNKS as usize * CHUNK);
    let mut stored = vec![json!({"type":"started","job_id":JOB,"seq":0})];
    for (index, data) in file.chunks(CHUNK).enumerate() {
        stored.push(return_chunk(1 + index as u64, index * CHUNK, data));
    }
    stored.push(return_manifest(1 + CHUNKS, CHUNKS as usize, file.len()));
    let stream = runtime.job_stream(JOB).unwrap();
    for frame in &stored {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, frame).await.unwrap();
        stream.with_store(|store| store.append(&bytes)).unwrap();
    }
    let mut runner = stream.runner_for_test();
    // Smaller than a record, so that every record is on its way for a while.
    let (mut client, mut server) = tokio::io::duplex(8192);
    let r = runtime.clone();
    let task = tokio::spawn(async move {
        serve_stream(&r, &c, &mut server, true, Reader::default(), false).await
    });
    write_frame(&mut client, &payload_hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    write_frame(
        &mut client,
        &json!({"type":"attach","job_id":JOB,"from_seq":0}),
    )
    .await
    .unwrap();
    assert_eq!(read_frame(&mut client).await.unwrap()["type"], "started");

    let status = json!({"type":"job_status","job_id":JOB});
    let answer = json!({"type":"job_status_reply","job_id":JOB,"state":"running","terminal":null,
        "unit":null,"unit_alive":null});
    let mut answer_bytes = Vec::new();
    write_frame(&mut answer_bytes, &answer).await.unwrap();
    let mut received = Vec::new();
    let mut asked = 0;
    let mut answered_after = Vec::new();
    let reading = async {
        loop {
            let length = client.read_u32().await.unwrap() as usize;
            // The host can't finish a record before the client reads on, so
            // this request comes while the host writes one.
            if asked < 3 && length > CHUNK {
                asked += 1;
                write_frame(&mut client, &status).await.unwrap();
                let (request, reply) = runner.recv().await.unwrap();
                assert_eq!(request, status);
                reply.send(answer_bytes.clone()).unwrap();
            }
            let mut wire = (length as u32).to_be_bytes().to_vec();
            wire.resize(length + 4, 0);
            client.read_exact(&mut wire[4..]).await.unwrap();
            if is_payload_record(&wire) {
                let Frame::ReturnChunk(chunk) = decoded(&wire) else {
                    panic!("only chunks are payload records")
                };
                assert_eq!(chunk.offset(), received.len() as u64);
                received.extend_from_slice(chunk.data());
                continue;
            }
            match crate::replay::decode(&wire).unwrap()["type"].as_str() {
                Some("job_status_reply") => {
                    assert_eq!(wire, answer_bytes);
                    answered_after.push(received.len());
                }
                Some("return_manifest") => break,
                other => assert_eq!(other, Some("heartbeat")),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), reading)
        .await
        .expect("a request waits for the client to read its files");
    assert!(received == file);
    assert_eq!(answered_after, [CHUNK, 2 * CHUNK, 3 * CHUNK]);
    task.abort();
}

/// One upload whose first half waits in the spool for the VM, sent partly as
/// payload records and partly as JSON.
#[tokio::test]
async fn an_upload_in_payload_records_reaches_the_runner_as_json_frames() {
    const CHUNK: usize = 65_536;
    let bundle = random_bytes(3_000_000);
    let (runtime, fake, storage) = fixture();
    hold_boot(&fake, "runner");
    let mut guest = peer(&fake);
    let c = claims(JOB);
    let id = claim(&runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &payload_hello()).await.unwrap();
    assert_eq!(
        next_type(&mut client, "hello").await["payload_records"],
        true
    );
    let mut request = run(JOB);
    request["bundles"] = json!([{
        "index": 0, "repository": request["repository_root"],
        "length": bundle.len(), "sha256": "0".repeat(64),
    }]);
    request["siblings"] = json!([]);
    write_frame(&mut client, &request).await.unwrap();
    next_type(&mut client, "accepted").await;

    let chunks: Vec<Frame> = bundle
        .chunks(CHUNK)
        .enumerate()
        .map(|(index, data)| upload_chunk(index * CHUNK, data))
        .collect();
    let half = chunks.len() / 2;
    let mut wire = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        wire.push(if index % 3 == 2 {
            let mut json = Vec::new();
            motor_protocol::write_frame(&mut json, chunk).unwrap();
            json
        } else {
            encode_payload_record(chunk).unwrap()
        });
    }
    for frame in &wire[..half] {
        client.write_all(frame).await.unwrap();
    }
    // The answer shows that the frames before it are in the spool.
    write_frame(&mut client, &json!({"type":"withdraw","job_id":JOB}))
        .await
        .unwrap();
    next_type(&mut client, "withdraw_reply").await;
    // An earlier version of this host reads the same spool format.
    let mut spool = tokio::fs::File::open(storage.spool(JOB)).await.unwrap();
    let mut spooled = 0;
    while let Ok(frame) = raw(&mut spool).await {
        spooled += usize::from(frame.value["type"] == "bundle_chunk");
    }
    assert_eq!(spooled, half);
    *fake.gate.0.lock().unwrap() = true;
    fake.gate.1.notify_all();

    let forwarded = async {
        assert_eq!(guest_frame(&mut guest).await["type"], "verified_lease");
        let asked = guest_frame(&mut guest).await;
        assert_eq!(asked["type"], "hello");
        assert!(
            asked.get("payload_records").is_none(),
            "the connection to the runner carries only JSON: {asked}"
        );
        write_frame(&mut guest, &hello()).await.unwrap();
        assert_eq!(guest_frame(&mut guest).await, request);
        let mut received = Vec::new();
        while received.len() < bundle.len() {
            // `guest_frame` reads JSON only.
            let frame = guest_frame(&mut guest).await;
            if frame["type"] == "withdraw" {
                continue;
            }
            let Frame::BundleChunk {
                index: 0,
                offset,
                data,
            } = serde_json::from_value(frame).unwrap()
            else {
                panic!("expected a bundle chunk")
            };
            assert_eq!(offset, received.len() as u64);
            received.extend_from_slice(&data.0);
        }
        assert!(received == bundle);
    };
    let sending = async {
        for frame in &wire[half..] {
            client.write_all(frame).await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(forwarded, sending)
    })
    .await
    .expect("the upload reaches the runner");
    task.abort();
    drop(guest);
    runtime.stop_job(JOB, true, true).unwrap();
}

/// A connection that breaks inside a record is a cut upload like any other. The
/// next connection's own Hello decides again.
#[tokio::test]
async fn an_upload_cut_inside_a_payload_record_proves_that_nothing_started() {
    let (runtime, _fake, _storage) = fixture();
    // The other job holds the checkout, so this one stays in the queue.
    claim(&runtime, &claims(JOB));
    runtime
        .host
        .lock()
        .unwrap()
        .begin_job_boot(JOB)
        .unwrap()
        .unwrap();
    let mut c = claims(JOB2);
    let id = claim(&runtime, &c);
    let (mut client, task) = start(runtime.clone(), c.clone(), id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &payload_hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    write_frame(&mut client, &run(JOB2)).await.unwrap();
    next_type(&mut client, "accepted").await;
    let record = encode_payload_record(&upload_chunk(0, &[7; 5000])).unwrap();
    client.write_all(&record).await.unwrap();
    client.write_all(&record[..2000]).await.unwrap();
    drop(client);
    assert!(task.await.unwrap().is_err());
    let expected = json!({"type":"refused_before_start","reason":"transfer_interrupted"});
    {
        let host = runtime.host.lock().unwrap();
        let terminal = host.snapshot.billing[JOB2].terminal.as_ref().unwrap();
        assert_eq!(terminal["outcome"], expected);
        assert_eq!(terminal["ran"], "none");
        assert!(!host.snapshot.leases[JOB2].delivered);
    }
    runtime.host.lock().unwrap().close(id).unwrap();
    c.purpose = Purpose::Attach;
    let id = claim(&runtime, &c);
    let (mut client, task) = start(runtime.clone(), c, id).await;
    next_type(&mut client, "lease_ok").await;
    write_frame(&mut client, &hello()).await.unwrap();
    next_type(&mut client, "hello").await;
    write_frame(
        &mut client,
        &json!({"type":"attach","job_id":JOB2,"from_seq":0}),
    )
    .await
    .unwrap();
    assert_eq!(
        next_type(&mut client, "terminal").await["outcome"],
        expected
    );
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_client_connection_ends_on_a_record_the_runner_could_not_take() {
    async fn read(wire: Vec<u8>) -> Result<Raw> {
        Reader::default().next(&mut &wire[..]).await
    }
    // The largest chunk whose JSON frame is within the limit, and the next one.
    let json_length = |length| {
        serde_json::to_vec(&upload_chunk(0, &vec![0; length]))
            .unwrap()
            .len()
    };
    let mut largest = FRAME_LIMIT / 4 * 3;
    while json_length(largest) > FRAME_LIMIT {
        largest -= 1;
    }
    let chunk = upload_chunk(0, &vec![0; largest]);
    let frame = read(encode_payload_record(&chunk).unwrap()).await.unwrap();
    assert!(frame.bytes.len() <= FRAME_LIMIT + 4);
    assert_eq!(decoded(&frame.bytes), chunk);
    assert_eq!(crate::replay::decode(&frame.bytes).unwrap(), frame.value);

    let too_large = encode_payload_record(&upload_chunk(0, &vec![0; largest + 3])).unwrap();
    let returned = serde_json::from_value(return_chunk(1, 0, b"abc")).unwrap();
    let mut broken = encode_payload_record(&upload_chunk(0, b"abc")).unwrap();
    let at = broken.windows(2).position(|pair| pair == b"\"\"").unwrap();
    broken[at + 1] = b'A';
    for wire in [
        too_large,
        encode_payload_record(&returned).unwrap(),
        broken,
        // Malformed JSON, for comparison.
        [2u32.to_be_bytes().as_slice(), b"{{"].concat(),
    ] {
        let error = read(wire).await.err().expect("a refused frame");
        // An I/O error would be recorded as a connection that broke.
        assert!(
            error.downcast_ref::<std::io::Error>().is_none(),
            "{error:#}"
        );
    }
}

/// The runner sends only JSON, whatever the client asked for. A record from it
/// must not get into the replay, which an earlier version of this host reads.
#[tokio::test]
async fn a_payload_record_from_the_runner_is_a_malformed_frame() {
    let returned: Frame = serde_json::from_value(return_chunk(1, 0, b"abc")).unwrap();
    let wire = encode_payload_record(&returned).unwrap();
    assert!(decode_payload_record(&wire[4..]).unwrap().is_some());
    assert!(raw(&mut &wire[..]).await.is_err());
}
