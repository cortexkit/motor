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
async fn local_git_dependency_refuses_before_requesting_a_lease() {
    use crate::hosted::{
        boat_tests::{committed_repo, records},
        tests::harness::{Behavior, Harness, NoSsh},
    };
    use std::sync::atomic::AtomicUsize;

    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let mut config = h.config();
    config.network_routing = true;
    let motor = crate::hosted_salt::tests::motor(
        config,
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();

    for lock in [nested_lockfile(), PathBuf::from("Cargo.lock")] {
        write_lockfile(&repo, &lock, true);
        let request = Harness::request(&repo).with_network(Network::Outbound);
        let (_, terminal) = records(motor.run(request).unwrap()).await;
        assert_local_git_refusal(&terminal, "main checkout repo", &lock, &[&repo]);
        std::fs::remove_file(repo.join(lock)).unwrap();
    }
    assert_no_remote_requests(&h);
    motor.close().await;
}

#[tokio::test]
async fn local_git_dependency_identifies_the_sibling_with_the_nested_lockfile() {
    use crate::hosted::{
        boat_tests::{committed_repo, records},
        tests::harness::{Behavior, Harness, NoSsh},
    };
    use std::sync::atomic::AtomicUsize;

    let h = Harness::new(Behavior::CompleteRun).await;
    let (scratch, repo) = committed_repo();
    let (_first_scratch, first) = committed_repo();
    let (_second_scratch, second) = committed_repo();
    assert_ne!(first, second);
    assert_eq!(first.file_name(), second.file_name());
    let lock = nested_lockfile();
    write_lockfile(&repo, &lock, false);
    write_lockfile(&first, &lock, false);
    write_lockfile(&second, &lock, true);
    let motor = crate::hosted_salt::tests::motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();

    let request = Harness::request(&repo).with_siblings(vec![
        first.to_str().unwrap().into(),
        second.to_str().unwrap().into(),
    ]);
    let (_, terminal) = records(motor.run(request).unwrap()).await;
    assert_local_git_refusal(
        &terminal,
        "sibling checkout #2 repo",
        &lock,
        &[&repo, &first, &second],
    );
    assert_no_remote_requests(&h);
    motor.close().await;
}

fn nested_lockfile() -> PathBuf {
    Path::new("fixtures").join("local-build").join("Cargo.lock")
}

const LOCAL_DEPENDENCY_URL: &str =
    "file://private-user:private-token@localhost/private-checkout/dep-secret.git";

fn write_lockfile(repo: &Path, lock: &Path, local: bool) {
    if lock != Path::new("Cargo.lock") {
        std::fs::create_dir_all(repo.join(lock.parent().unwrap())).unwrap();
        std::fs::write(
            repo.join(lock.with_file_name("Cargo.toml")),
            "[workspace]\n",
        )
        .unwrap();
    }
    let mut content = "version=4\n".to_owned();
    if local {
        let commit = "a".repeat(40);
        content.push_str(&format!(
            "[[package]]\nname=\"local-trust-kit\\t\\u001B\"\nversion='0.1.0'\nsource='git+{LOCAL_DEPENDENCY_URL}?rev=hidden-revision#{commit}'\n"
        ));
    }
    std::fs::write(repo.join(lock), content).unwrap();
}

fn assert_no_remote_requests(h: &crate::hosted::tests::harness::Harness) {
    assert!(
        h.lease_bodies.lock().unwrap().is_empty(),
        "requested a lease"
    );
    assert!(h.frames.lock().unwrap().is_empty(), "contacted the runner");
}

fn assert_local_git_refusal(
    terminal: &TerminalRecord,
    checkout: &str,
    lock: &Path,
    repos: &[&Path],
) {
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::SnapshotFailed
        }
    );
    assert_eq!(terminal.ran, Some(Ran::None));
    let detail = terminal
        .refusal_detail()
        .expect("dependency refusal detail");
    let lock: String = crate::local_files::to_git(lock)
        .to_string_lossy()
        .escape_debug()
        .collect();
    for expected in [
        "local-trust-kit",
        checkout,
        &lock,
        "https://",
        "ssh://",
        "path dependency",
    ] {
        assert!(detail.contains(expected), "missing {expected} in {detail}");
    }
    for forbidden in [
        LOCAL_DEPENDENCY_URL,
        "private-user",
        "private-token",
        "/private-checkout/dep-secret.git",
        "hidden-revision",
    ] {
        assert!(
            !detail.contains(forbidden),
            "leaked {forbidden} in {detail}"
        );
    }
    for repo in repos {
        let parent = repo.parent().unwrap().to_str().unwrap();
        let escaped: String = parent.escape_debug().collect();
        assert!(
            !detail.contains(parent) && !detail.contains(&escaped),
            "{detail}"
        );
    }
    assert!(!detail.chars().any(char::is_control), "{detail:?}");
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
    let url = "https://example.invalid/dependency.git";
    let write_lock = |url: &str| {
        fs::write(repo.join("Cargo.lock"), format!("version=4\n[[package]]\nname='dependency'\nversion='0.1.0'\nsource='git+{url}#{commit}'\n")).unwrap();
    };
    write_lock(url);

    let state = scratch.0.join("state");
    let ssh = Arc::new(NoSsh(AtomicUsize::new(0)));
    let mut motor = crate::hosted_salt::tests::motor(h.config(), &state, ssh.clone()).unwrap();
    motor.git_dependency_cache = motor.git_dependency_cache.with_fixture_source(url, &source);
    let (lock, waiting) = motor.git_dependency_cache.hold_fetch_lock(url);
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
    motor.git_dependency_cache = motor
        .git_dependency_cache
        .with_fixture_source(&uncached, &source);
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
    assert!(
        detail.contains(&format!("locked git dependency {uncached} at {commit}")),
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
