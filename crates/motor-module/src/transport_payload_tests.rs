//! File chunks go to a server as payload records only on a connection whose
//! Hello offered them, and come from a server in either form.
use super::*;
use serde_json::Value;

struct Connections(StdMutex<Vec<tokio::io::DuplexStream>>);
impl Connector for Connections {
    fn connect(&self, _: Uuid) -> ConnectFuture<'_> {
        Box::pin(async {
            let pipe = self.0.lock().unwrap().pop().unwrap();
            Ok(Box::new(pipe) as Box<dyn Duplex>)
        })
    }
}

/// The body of the next frame that isn't a heartbeat, as it was sent.
async fn body(peer: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    loop {
        let mut body = vec![0; peer.read_u32().await? as usize];
        peer.read_exact(&mut body).await?;
        if json(&body).is_none_or(|frame| frame["type"] != "heartbeat") {
            return Ok(body);
        }
    }
}

fn json(body: &[u8]) -> Option<Value> {
    body.starts_with(b"{")
        .then(|| serde_json::from_slice(body).unwrap())
}

/// A new connection to a server of today or, without the offer, of an earlier
/// version. That one doesn't know the field and leaves it out.
async fn connected(hosted: bool, offered: bool) -> (Channel, tokio::io::DuplexStream) {
    let (client, mut peer) = tokio::io::duplex(1 << 20);
    let opening = async {
        if hosted {
            return Channel::from_hosted(Box::new(client)).await.unwrap();
        }
        let connector = Connections(StdMutex::new(vec![client]));
        Channel::open(&connector, Uuid::now_v7(), HandshakeContext::TEST)
            .await
            .unwrap()
    };
    let answering = async {
        let hello = json(&body(&mut peer).await.unwrap()).unwrap();
        assert_eq!(hello["payload_records"], true, "{hello}");
        let mut answer = serde_json::json!({"type":"hello","protocol_version":1});
        if offered {
            answer["payload_records"] = true.into();
        }
        let answer = serde_json::to_vec(&answer).unwrap();
        peer.write_u32(answer.len() as u32).await.unwrap();
        peer.write_all(&answer).await.unwrap();
    };
    let (channel, ()) = tokio::join!(opening, answering);
    (channel, peer)
}

fn chunk(offset: u64) -> Frame {
    Frame::BundleChunk {
        index: 0,
        offset,
        data: BytePayload(vec![0xff; 60_000]),
    }
}

#[tokio::test]
async fn uploads_are_payload_records_only_on_a_connection_that_offered_them() {
    for hosted in [true, false] {
        // Each entry is a new connection of the same upload, as after a cut and
        // a server that was put back to an earlier version, and then updated.
        for (turn, offered) in [true, false, true].into_iter().enumerate() {
            let (mut channel, mut peer) = connected(hosted, offered).await;
            assert_eq!(channel.payload_records, offered);
            for (part, uploading) in [true, false].into_iter().enumerate() {
                let sent = chunk((turn * 2 + part) as u64 * 60_000);
                if uploading {
                    channel.send_upload(sent.clone(), |_| {}).await.unwrap();
                } else {
                    channel.send(sent.clone()).await.unwrap();
                }
                let body = body(&mut peer).await.unwrap();
                assert_eq!(json(&body).is_none(), offered);
                assert_eq!(
                    motor_protocol::decode_frame(&body).unwrap(),
                    Incoming::Frame(sent)
                );
            }
            // Everything else stays JSON.
            for frame in [
                Frame::Status,
                Frame::Cancel(CancelRequest::new(Uuid::now_v7())),
            ] {
                channel.send(frame).await.unwrap();
                assert!(json(&body(&mut peer).await.unwrap()).is_some());
            }
            // The connection breaks inside the next chunk.
            let (_, cut) = tokio::join!(channel.send_upload(chunk(1), |_| {}), async {
                loop {
                    let length = peer.read_u32().await.unwrap() as usize;
                    if length > 60_000 {
                        break;
                    }
                    peer.read_exact(&mut vec![0; length]).await.unwrap();
                }
                let first = peer.read_u8().await.unwrap();
                drop(peer);
                first
            });
            assert_eq!(cut == 0, offered);
            channel.close().await;
        }
    }
}

/// A server of an earlier version sends returned files as JSON although this
/// client says that it reads payload records.
#[tokio::test]
async fn returned_chunks_are_read_in_either_form() {
    let (mut channel, mut peer) = connected(true, true).await;
    let returned = |seq| {
        Frame::ReturnChunk(ReturnChunk::new(
            Uuid::nil(),
            seq,
            0,
            0,
            BytePayload(vec![seq as u8; 70_000]),
        ))
    };
    peer.write_all(&motor_protocol::encode_payload_record(&returned(1)).unwrap())
        .await
        .unwrap();
    write_active(&mut peer, &returned(2)).await.unwrap();
    for seq in [1, 2] {
        assert_eq!(
            channel.next().await.unwrap(),
            Incoming::Frame(returned(seq))
        );
    }
    // A record cut in half is a broken connection, like a cut JSON frame.
    let record = motor_protocol::encode_payload_record(&returned(3)).unwrap();
    peer.write_all(&record[..record.len() / 2]).await.unwrap();
    drop(peer);
    assert_eq!(
        channel.next().await.unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}
