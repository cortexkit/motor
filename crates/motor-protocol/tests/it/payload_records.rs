//! Payload records carry a file chunk's bytes as they are, instead of as base64
//! inside JSON. A reader hands out the same `Frame` for both.
use motor_protocol::*;
use rand::{rngs::StdRng, Rng, SeedableRng};
use serde_json::json;
use std::{collections::BTreeSet, fs, io, path::PathBuf};

const READABLE: &[&str] = &[
    "bundle-chunk",
    "bundle-chunk-empty",
    "return-chunk",
    "return-chunk-empty",
];
const REFUSED: &[&str] = &[
    "refuse-no-header-length",
    "refuse-cut-header-length",
    "refuse-header-longer-than-body",
    "refuse-largest-header-length",
    "refuse-empty-header",
    "refuse-broken-header",
    "refuse-header-takes-in-the-bytes",
    "refuse-filled-data",
    "refuse-no-data-field",
    "refuse-other-type",
    "refuse-output",
    "refuse-future-type",
];

fn records() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test-vectors/exec-remote-v1/records")
}

fn recorded(name: &str) -> Vec<u8> {
    fs::read(records().join(format!("{name}.bin"))).unwrap()
}

fn bundle_chunk(data: Vec<u8>) -> Frame {
    Frame::BundleChunk {
        index: 3,
        offset: 1 << 40,
        data: BytePayload(data),
    }
}

fn return_chunk(data: Vec<u8>) -> Frame {
    let job = serde_json::from_value(json!("0192a64a-1234-7000-8000-000000000001")).unwrap();
    Frame::ReturnChunk(ReturnChunk::new(job, 9, 2, 1 << 40, BytePayload(data)))
}

#[tokio::test]
async fn both_chunk_kinds_round_trip_as_payload_records() {
    let mut random = StdRng::seed_from_u64(7);
    for length in [0, 1, 2, 3, 4096, 65536, 524_288] {
        let mut data = vec![0; length];
        random.fill(&mut data[..]);
        for frame in [bundle_chunk(data.clone()), return_chunk(data.clone())] {
            let wire = encode_payload_record(&frame).unwrap();
            assert_eq!(wire[4], 0);
            assert!(wire.ends_with(&data), "the bytes travel as they are");
            // Header and lengths, whatever the size of the data.
            assert!(wire.len() - data.len() < 200);
            assert_eq!(read_frame(&mut &wire[..]).unwrap(), Some(frame.clone()));
            assert_eq!(
                read_frame_async(&mut &wire[..]).await.unwrap(),
                Some(frame.clone())
            );
            assert_eq!(
                decode_payload_record(&wire[4..]).unwrap(),
                Some(frame.clone())
            );
            let mut json = Vec::new();
            write_frame(&mut json, &frame).unwrap();
            assert_eq!(decode_payload_record(&json[4..]).unwrap(), None);
        }
    }
}

#[test]
fn a_payload_record_body_may_be_exactly_one_mebibyte() {
    for chunk in [bundle_chunk, return_chunk] {
        let overhead = encode_payload_record(&chunk(Vec::new())).unwrap().len() - 4;
        let largest = chunk(vec![0x7b; MAX_FRAME_BYTES - overhead]);
        let wire = encode_payload_record(&largest).unwrap();
        assert_eq!(wire.len(), MAX_FRAME_BYTES + 4);
        assert_eq!(read_frame(&mut &wire[..]).unwrap(), Some(largest));

        let larger = chunk(vec![0x7b; MAX_FRAME_BYTES - overhead + 1]);
        assert_eq!(
            encode_payload_record(&larger).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut wire = wire;
        wire[..4].copy_from_slice(&(MAX_FRAME_BYTES as u32 + 1).to_be_bytes());
        wire.push(0);
        assert_eq!(
            read_frame(&mut &wire[..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(decode_payload_record(&wire[4..]).is_err());
    }
}

#[test]
fn only_file_chunks_can_be_written_as_payload_records() {
    let output = Frame::Output(Output::new(1, OutputStream::Stdout, BytePayload(vec![1])));
    for frame in [Frame::Status, output] {
        assert!(encode_payload_record(&frame).is_err(), "{frame:?}");
    }
}

#[test]
fn recorded_payload_records_keep_their_bytes_and_meaning() {
    let known: BTreeSet<_> = READABLE
        .iter()
        .chain(REFUSED)
        .map(|name| name.to_string())
        .collect();
    let recorded_names: BTreeSet<_> = fs::read_dir(records())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "bin"))
        .map(|path| path.file_stem().unwrap().to_str().unwrap().to_owned())
        .collect();
    assert_eq!(recorded_names, known, "missing or unchecked records");
    for name in READABLE {
        let wire = recorded(name);
        let frame: Frame =
            serde_json::from_slice(&fs::read(records().join(format!("{name}.json"))).unwrap())
                .unwrap();
        assert_eq!(encode_payload_record(&frame).unwrap(), wire, "{name}");
        assert_eq!(
            read_record(&mut &wire[..]).unwrap(),
            Some(DecodedFrame::Frame(frame)),
            "{name}"
        );
    }
}

/// A frame of a type that a reader doesn't know is skipped when it comes as
/// JSON. As a payload record it is an error like the rest.
#[tokio::test]
async fn malformed_payload_records_end_the_connection() {
    for name in REFUSED {
        let wire = recorded(name);
        assert_eq!(
            u32::from_be_bytes(wire[..4].try_into().unwrap()) as usize,
            wire.len() - 4,
            "{name}: only the body is malformed"
        );
        for error in [
            read_record(&mut &wire[..]).unwrap_err(),
            read_record_async(&mut &wire[..]).await.unwrap_err(),
            decode_payload_record(&wire[4..]).unwrap_err(),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{name}");
        }
    }
}

#[tokio::test]
async fn a_payload_record_cut_anywhere_is_a_truncated_frame() {
    let wire = encode_payload_record(&bundle_chunk(vec![0; 40])).unwrap();
    for end in 1..wire.len() {
        for error in [
            read_frame(&mut &wire[..end]).unwrap_err(),
            read_frame_async(&mut &wire[..end]).await.unwrap_err(),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{end}");
        }
    }
}

#[test]
fn random_bodies_never_panic_a_reader() {
    let mut random = StdRng::seed_from_u64(20_261_226);
    let valid = [
        encode_payload_record(&bundle_chunk(vec![5; 30])).unwrap(),
        encode_payload_record(&return_chunk(vec![5; 30])).unwrap(),
    ];
    for round in 0..200_000 {
        let body = if round % 2 == 0 {
            let mut body = vec![0; random.gen_range(1..80)];
            random.fill(&mut body[..]);
            body[0] = 0;
            // Mostly small header lengths, so that the header is looked at too.
            for byte in body.iter_mut().skip(1).take(3) {
                *byte = 0;
            }
            body
        } else {
            let mut body = valid[random.gen_range(0..2)][4..].to_vec();
            let at = random.gen_range(0..body.len());
            body[at] = random.gen();
            body.truncate(random.gen_range(1..=body.len()));
            body
        };
        let _ = decode_payload_record(&body);
        let _ = decode_frame(&body);
    }
}

#[test]
fn hello_payload_records_capability_is_additive_and_defaults_false() {
    let frames = records().join("../frames");
    for (name, enabled) in [("hello", false), ("hello-payload-records", true)] {
        let wire: serde_json::Value =
            serde_json::from_slice(&fs::read(frames.join(format!("{name}.json"))).unwrap())
                .unwrap();
        let frame: Frame = serde_json::from_value(wire.clone()).unwrap();
        assert!(
            matches!(frame, Frame::Hello { payload_records, .. } if payload_records == enabled)
        );
        assert_eq!(serde_json::to_value(frame).unwrap(), wire);
    }
}
