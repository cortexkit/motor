use std::{
    io::{Cursor, Write},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use zip::{write::SimpleFileOptions, ZipWriter};

use crate::go_modules::{manifest::ModuleVersion, name::escape_pin};

use super::*;

const MODULE: &str = "example.org/Fixture";
const VERSION: &str = "v1.2.3";
const A: &str = "example.org/Fixture@v1.2.3/a.txt";
const B: &str = "example.org/Fixture@v1.2.3/b.txt";
const Z: &str = "example.org/Fixture@v1.2.3/z.txt";
const MOD: &[u8] = b"module example.org/Fixture\n\ngo 1.17\n";
const ALPHA: &[u8] = b"alpha\n";
const ZETA: &[u8] = b"zeta\n";

// Go 1.26.4 `go mod download -json` from a fixture-only file:// proxy.
// The ZIP lists z then a, and the digest of z sorts before the digest of a.
const GO_MOD_H1: &str = "h1:3NqjSO8QJJsKU2BIB2NByZF3lEwTHhjKJX4hlFhLGDw=";
const GO_ZIP_H1: &str = "h1:X/hPaj95/jONSryDU0f5fYliOzI0sc/Vy9UNeixECX4=";
const A_H1: &str = "h1:eWOLhFwRqdr7txbKJlNV3JP8OBk4m7w4DZYv4Wo7ItY=";

fn control() -> Control<'static> {
    Control::new(&|| Ok(()), Instant::now() + Duration::from_secs(60))
}

fn request(kind: RequestKind, h1: &str) -> Request {
    Request {
        kind,
        pin: ModuleVersion {
            path: MODULE.into(),
            version: VERSION.into(),
        },
        escaped: escape_pin(MODULE, VERSION).unwrap(),
        h1: h1.into(),
    }
}

fn writer() -> ZipWriter<Cursor<Vec<u8>>> {
    ZipWriter::new(Cursor::new(Vec::new()))
}

fn deflate() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)
}

fn zip_bytes(files: &[(&str, &[u8])], comment: &str) -> Vec<u8> {
    let mut zip = writer();
    zip.set_comment(comment).unwrap();
    for (name, body) in files {
        zip.start_file(name, deflate()).unwrap();
        zip.write_all(body).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn verify(bytes: &[u8], h1: &str) -> Result<(), VerifyError> {
    verify_zip(
        &control(),
        &request(RequestKind::Zip, h1),
        Cursor::new(bytes),
        &ExpandedBudget::default(),
    )
}

fn signature(bytes: &[u8], signature: &[u8; 4]) -> usize {
    bytes
        .windows(4)
        .position(|bytes| bytes == signature)
        .unwrap()
}

#[test]
fn mod_and_replay_match_go_and_reject_altered_content() {
    for kind in [RequestKind::Mod, RequestKind::ReplayMod] {
        let req = request(kind, GO_MOD_H1);
        assert_eq!(verify_mod(&control(), &req, MOD).unwrap(), MOD);
        let mut altered = MOD.to_vec();
        altered[MOD.len() - 2] = b'8';
        assert_eq!(
            verify_mod(&control(), &req, &*altered),
            Err(VerifyError::Digest)
        );
    }
}

#[test]
fn zip_matches_go_by_unescaped_name_order_and_ignores_comment() {
    let plain = zip_bytes(&[(Z, ZETA), (A, ALPHA)], "");
    let commented = zip_bytes(&[(Z, ZETA), (A, ALPHA)], "an archive comment");
    assert_ne!(plain, commented);
    assert_eq!(verify(&plain, GO_ZIP_H1), Ok(()));
    assert_eq!(verify(&commented, GO_ZIP_H1), Ok(()));

    let altered = zip_bytes(&[(Z, ZETA), (A, b"alpha!")], "");
    assert_eq!(verify(&altered, GO_ZIP_H1), Err(VerifyError::Digest));
}

#[test]
fn stream_written_zip_checks_go_content_with_data_descriptor() {
    let mut zip = ZipWriter::new_stream(Vec::new());
    zip.start_file(A, deflate()).unwrap();
    zip.write_all(ALPHA).unwrap();
    assert_eq!(verify(&zip.finish().unwrap().into_inner(), A_H1), Ok(()));
}

#[test]
fn rejects_matching_pin_for_wrong_prefix() {
    // Independently computed directory hash of the literal wrong name and ALPHA.
    let wrong = zip_bytes(&[("example.org/Wrongxx@v1.2.3/a.txt", ALPHA)], "");
    let h1 = "h1:/DSK/viKsJNSrH1VdD0gCZhLFh6CLqx8da4FEUZVWXs=";
    let mut req = request(RequestKind::Zip, h1);
    req.pin.path = "example.org/Wrongxx".into();
    req.escaped = escape_pin(&req.pin.path, VERSION).unwrap();
    assert_eq!(
        verify_zip(
            &control(),
            &req,
            Cursor::new(&wrong),
            &ExpandedBudget::default()
        ),
        Ok(())
    );
    assert_eq!(verify(&wrong, h1), Err(VerifyError::Structure));
}

#[test]
fn rejects_duplicate_even_when_collapsed_view_matches_pin() {
    let mut zip = zip_bytes(&[(A, ALPHA), (B, ALPHA)], "");
    let b_offsets: Vec<_> = zip
        .windows(B.len())
        .enumerate()
        .filter_map(|(offset, name)| (name == B.as_bytes()).then_some(offset))
        .collect();
    assert_eq!(b_offsets.len(), 2);
    for offset in b_offsets {
        zip[offset..][..A.len()].copy_from_slice(A.as_bytes());
    }
    let collapsed = ZipArchive::new(Cursor::new(&zip)).unwrap();
    assert_eq!(collapsed.len(), 1);
    assert!(collapsed.has_duplicate_names());
    assert_eq!(verify(&zip_bytes(&[(A, ALPHA)], ""), A_H1), Ok(()));
    assert_eq!(verify(&zip, A_H1), Err(VerifyError::Structure));
}

#[test]
fn matching_hash_does_not_replace_crc_check() {
    let mut zip = zip_bytes(&[(A, ALPHA)], "");
    let central = signature(&zip, b"PK\x01\x02");
    // Give both headers the same wrong CRC without changing any file data.
    zip[14] ^= 1;
    zip[central + 16] ^= 1;
    assert_eq!(verify(&zip, A_H1), Err(VerifyError::Structure));
}

#[test]
fn validates_entry_paths_encoding_and_types() {
    for paths in [
        vec!["a/../b"],
        vec!["a//b"],
        vec!["a\\b"],
        vec!["/abs"],
        vec!["C:/abs"],
        vec!["a\nb"],
        vec!["AUX.txt"],
        vec!["NUL .txt"],
        vec!["\u{0345}.txt"],
        vec!["a."],
        vec!["a "],
        vec!["Go.mod"],
        vec!["a/go.mod"],
        vec!["A/a", "a/b"],
        vec!["Å", "å"],
        vec!["a", "a!", "a/b"],
    ] {
        let names: Vec<_> = paths
            .iter()
            .map(|path| format!("{MODULE}@{VERSION}/{path}"))
            .collect();
        let entries: Vec<_> = names.iter().map(|name| (name.as_str(), ALPHA)).collect();
        assert_eq!(
            verify(&zip_bytes(&entries, ""), A_H1),
            Err(VerifyError::Structure),
            "{paths:?}"
        );
    }
    let mut invalid_utf8 = zip_bytes(&[(A, ALPHA)], "");
    let central = signature(&invalid_utf8, b"PK\x01\x02");
    invalid_utf8[30 + A.len() - 1] = 0xff;
    invalid_utf8[central + 46 + A.len() - 1] = 0xff;
    assert_eq!(verify(&invalid_utf8, A_H1), Err(VerifyError::Structure));

    let mut zip = writer();
    zip.add_symlink(A, "target", deflate()).unwrap();
    assert_eq!(
        verify(&zip.finish().unwrap().into_inner(), A_H1),
        Err(VerifyError::Structure)
    );
}

#[test]
fn accepts_unicode_and_hashes_explicit_directory_names() {
    let mut zip = writer();
    zip.start_file(A, deflate()).unwrap();
    zip.write_all(ALPHA).unwrap();
    zip.add_directory(format!("{MODULE}@{VERSION}/sub/"), deflate())
        .unwrap();
    zip.start_file(format!("{MODULE}@{VERSION}/sub/é.txt"), deflate())
        .unwrap();
    zip.write_all(b"e\n").unwrap();
    let h1 = "h1:bNXAaZHTtoDmeprOAU0yq69GK+rftUugq4z6rsPG+EI=";
    assert_eq!(verify(&zip.finish().unwrap().into_inner(), h1), Ok(()));
}

#[test]
fn rejects_size_and_entry_limits_before_expansion() {
    let mod_req = request(RequestKind::Mod, GO_MOD_H1);
    let oversized = io::repeat(0).take(MAX_MOD_BYTES as u64 + 1);
    assert_eq!(
        verify_mod(&control(), &mod_req, oversized),
        Err(VerifyError::ArtifactLimit)
    );

    struct OversizedZip;
    impl Read for OversizedZip {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("oversized zip was read")
        }
    }
    impl Seek for OversizedZip {
        fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
            assert_eq!(seek, SeekFrom::End(0));
            Ok(MAX_ZIP_BYTES + 1)
        }
    }
    let budget = ExpandedBudget::default();
    let req = request(RequestKind::Zip, A_H1);
    assert_eq!(
        verify_zip(&control(), &req, OversizedZip, &budget),
        Err(VerifyError::ArtifactLimit)
    );

    let mut expanded = zip_bytes(&[(A, ALPHA)], "");
    let central = signature(&expanded, b"PK\x01\x02");
    expanded[central + 24..][..4].copy_from_slice(&(MAX_EXPANDED_BYTES as u32 + 1).to_le_bytes());
    assert_eq!(verify(&expanded, A_H1), Err(VerifyError::ArtifactLimit));

    let mut entries = zip_bytes(&[(A, ALPHA)], "");
    let end = signature(&entries, b"PK\x05\x06");
    let count = (MAX_ENTRIES as u16 + 1).to_le_bytes();
    entries[end + 8..][..2].copy_from_slice(&count);
    entries[end + 10..][..2].copy_from_slice(&count);
    assert_eq!(verify(&entries, A_H1), Err(VerifyError::ArtifactLimit));
}

#[test]
fn zip64_directory_has_the_same_go_digest_and_entry_limit() {
    // A streaming writer can choose ZIP64 before it knows the archive size.
    // Change only the directory footer, leaving the same one-file Go module.
    let mut zip = zip_bytes(&[(A, ALPHA)], "");
    let start = signature(&zip, b"PK\x01\x02") as u64;
    let end = signature(&zip, b"PK\x05\x06") as u64;
    let mut classic = zip.split_off(end as usize);
    classic[8..20].fill(0xff);
    zip.extend_from_slice(b"PK\x06\x06");
    zip.extend_from_slice(&44u64.to_le_bytes());
    zip.extend_from_slice(&[45, 0, 45, 0]);
    zip.extend_from_slice(&[0; 8]); // Both disk numbers are zero.
    let counts = zip.len();
    for field in [1, 1, end - start, start] {
        zip.extend_from_slice(&field.to_le_bytes());
    }
    zip.extend_from_slice(b"PK\x06\x07");
    zip.extend_from_slice(&0u32.to_le_bytes());
    zip.extend_from_slice(&end.to_le_bytes());
    zip.extend_from_slice(&1u32.to_le_bytes());
    zip.extend_from_slice(&classic);
    assert_eq!(verify(&zip, A_H1), Ok(()));

    for offset in [counts, counts + 8] {
        zip[offset..offset + 8].copy_from_slice(&(MAX_ENTRIES as u64 + 1).to_le_bytes());
    }
    assert_eq!(verify(&zip, A_H1), Err(VerifyError::ArtifactLimit));
}

#[test]
fn rejects_central_directory_undercount() {
    let mut zip = zip_bytes(&[(A, ALPHA), (B, ALPHA)], "");
    let end = signature(&zip, b"PK\x05\x06");
    zip[end + 8] = 1;
    zip[end + 10] = 1;
    assert_eq!(verify(&zip, A_H1), Err(VerifyError::Structure));
}

#[test]
fn expanded_budget_is_shared_by_four_workers_and_charges_bad_pins() {
    let zip = zip_bytes(&[(A, ALPHA)], "");
    let budget = ExpandedBudget(Mutex::new(2 * ALPHA.len() as u64));
    let run = |h1| {
        verify_zip(
            &control(),
            &request(RequestKind::Zip, h1),
            Cursor::new(&zip),
            &budget,
        )
    };
    assert_eq!(run(GO_ZIP_H1), Err(VerifyError::Digest));
    thread::scope(|scope| {
        let workers: Vec<_> = (0..4).map(|_| scope.spawn(|| run(A_H1))).collect();
        let results: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == Err(VerifyError::TotalExpandedLimit))
                .count(),
            3
        );
    });
}

#[test]
fn stops_during_mod_read_and_zip_metadata_read() {
    for (kind, polls) in [(RequestKind::Mod, 2), (RequestKind::Zip, 4)] {
        let calls = AtomicUsize::new(0);
        let stop = || {
            if calls.fetch_add(1, Ordering::Relaxed) == polls {
                Err(io::Error::other("private detail not for diagnostics"))
            } else {
                Ok(())
            }
        };
        let control = Control::new(&stop, Instant::now() + Duration::from_secs(60));
        let result = if kind == RequestKind::Mod {
            verify_mod(&control, &request(kind, GO_MOD_H1), MOD).map(|_| ())
        } else {
            let zip = zip_bytes(&[(A, ALPHA)], "");
            verify_zip(
                &control,
                &request(kind, A_H1),
                Cursor::new(&zip),
                &ExpandedBudget::default(),
            )
        };
        assert_eq!(result, Err(VerifyError::Stopped));
    }
}

#[test]
fn reports_step_expiry_separately_from_enclosing_deadline() {
    let req = request(RequestKind::Mod, GO_MOD_H1);
    let mut step_expired = control();
    step_expired.deadline = Instant::now();
    assert_eq!(
        verify_mod(&step_expired, &req, MOD),
        Err(VerifyError::StepLimit)
    );
    let setup_expired = Control::new(&|| Ok(()), Instant::now());
    assert_eq!(
        verify_mod(&setup_expired, &req, MOD),
        Err(VerifyError::Stopped)
    );
}
