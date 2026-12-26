//! What an upload costs on the person's own line, with this client and this
//! server.
use super::*;
use rand::{rngs::StdRng, RngCore, SeedableRng};

#[tokio::test]
async fn ten_megabytes_of_random_data_cost_less_than_ten_point_one_on_the_line() {
    const LENGTH: usize = 10_000_000;
    let (fixture, motor, mut channel, _) = queued_upload(LENGTH as u64).await;
    assert!(channel.payload_records);
    let mut bundle = vec![0; LENGTH];
    StdRng::seed_from_u64(1).fill_bytes(&mut bundle);
    std::fs::write(fixture.snapshots.spool.0.join("bundle-0"), &bundle).unwrap();
    motor
        .upload(
            &mut channel,
            &fixture.snapshots,
            std::slice::from_ref(&fixture.bundle),
            None,
        )
        .await
        .unwrap();
    let written = fixture.connector.written.load(Ordering::SeqCst);
    assert!(
        (LENGTH..LENGTH + LENGTH / 100).contains(&written),
        "{written}"
    );

    // The host keeps the upload as the JSON frames that it always kept.
    let path = fixture.scratch.join("host").join(fixture.id.to_string());
    let mut spool = tokio::fs::File::open(path).await.unwrap();
    let mut spooled = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        while spooled.len() < LENGTH {
            use tokio::io::AsyncSeekExt;
            let at = spool.stream_position().await.unwrap();
            let Ok(frame) = read_frame(&mut spool).await else {
                // The host hasn't written the rest of this frame yet.
                spool.seek(io::SeekFrom::Start(at)).await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            };
            if let Frame::BundleChunk { offset, data, .. } = serde_json::from_value(frame).unwrap()
            {
                assert_eq!(offset, spooled.len() as u64);
                spooled.extend_from_slice(&data.0);
            }
        }
    })
    .await
    .expect("the host keeps the whole upload");
    assert!(spooled == bundle);
    drop(channel);
    motor.close().await;
    fixture.wait_for_connections_to_close().await;
}
