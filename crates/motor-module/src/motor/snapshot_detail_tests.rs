use super::*;

#[test]
fn snapshot_refusal_keeps_first_error_line_and_redacts_before_bounding() {
    let secret = "private-first-line\nprivate-second-line";
    let state = Path::new("/snapshot-test-state/spools");
    let detail = snapshot_refusal_detail(
        format!("snapshot capture failed: fatal: {secret} at /snapshot-test-state/spools/index\nsecond stderr line"),
        state,
        [secret.to_owned()],
    );
    assert_eq!(
        detail,
        "snapshot capture failed: fatal: client environment at snapshot state/index"
    );
    let long = snapshot_refusal_detail(
        format!("snapshot capture failed: {}", "é".repeat(1000)),
        state,
        [],
    );
    assert!(long.len() <= REFUSAL_DETAIL_MAX_BYTES);
    assert!(long.len() >= REFUSAL_DETAIL_MAX_BYTES - 1);
}

#[tokio::test]
async fn offline_locked_git_dependency_is_fetched_before_requesting_a_lease() {
    use crate::hosted::{
        boat_tests::{committed_repo, records},
        tests::harness::{Behavior, Harness, NoSsh},
    };
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
    };

    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let (_source_scratch, source) = committed_repo();
    fs::write(source.join("source"), "locked dependency\n").unwrap();
    snapshot::git(&source, &["add", "source"]).unwrap();
    snapshot::git(
        &source,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "locked dependency",
        ],
    )
    .unwrap();
    let commit = snapshot::git(&source, &["rev-parse", "HEAD"]).unwrap();
    let url = reqwest::Url::from_file_path(&source).unwrap().to_string();
    let write_lock = |url: &str| {
        fs::write(repo.join("Cargo.lock"), format!("version=4\n[[package]]\nname='dependency'\nversion='0.1.0'\nsource='git+{url}#{commit}'\n")).unwrap();
    };
    write_lock(&url);

    let state = scratch.0.join("state");
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut motor = crate::hosted_salt::tests::motor(h.config(), &state, ssh.clone()).unwrap();
    motor.git_dependency_cache = motor.git_dependency_cache.with_file_urls();
    let (lock, waiting) = motor.git_dependency_cache.hold_fetch_lock(&url);
    let stream = motor.run(Harness::request(&repo)).unwrap();
    tokio::task::spawn_blocking(move || waiting.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("job reached the dependency fetch lock");
    assert!(
        h.lease_bodies.lock().unwrap().is_empty(),
        "lease already requested while fetch was blocked"
    );
    assert!(h.client_hellos.lock().unwrap().is_empty());
    drop(lock);
    assert_eq!(records(stream).await.1.outcome, Outcome::Exit { code: 23 });
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 1);
    {
        let frames = h.frames.lock().unwrap();
        let run = frames
            .iter()
            .find_map(|frame| match frame {
                Frame::Run(run) => Some(run),
                _ => None,
            })
            .expect("host received Run after the fetch");
        let dependency = run
            .git_dependencies
            .iter()
            .find(|dep| dep.url == url)
            .unwrap();
        assert_eq!(dependency.commits, std::slice::from_ref(&commit));
        assert!(dependency.bundle.is_some());
    }

    fs::remove_dir_all(&source).unwrap();
    let warm = motor.run(Harness::request(&repo)).unwrap();
    assert_eq!(records(warm).await.1.outcome, Outcome::Exit { code: 23 });
    assert_eq!(h.lease_bodies.lock().unwrap().len(), 2);

    let uncached = format!("{url}/unreachable-git-dependency");
    write_lock(&uncached);
    let failed = motor.run(Harness::request(&repo)).unwrap();
    let (_, terminal) = records(failed).await;
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::SnapshotFailed
        }
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    let detail = terminal.refusal_detail.as_deref().unwrap();
    // The test checkout can be under CARGO_MANIFEST_DIR, which is redacted.
    assert!(detail.contains("locked git dependency file://"), "{detail}");
    assert!(
        detail.contains(&format!("/unreachable-git-dependency at {commit}")),
        "{detail}"
    );
    assert!(detail.contains("git fetch failed"), "{detail}");
    assert_eq!(
        h.lease_bodies.lock().unwrap().len(),
        2,
        "failed fetch requested a lease"
    );
    assert_eq!(h.runs.load(Ordering::SeqCst), 2);
    assert_eq!(ssh.0.load(Ordering::SeqCst), 0);
}
