use super::recovery::{Cut, Fixture};
use crate::git_dependency_cache::Cache;
use crate::snapshot::{self, Snapshots};
use cortexkit_test_support::ScratchDir;
use motor_protocol::*;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

fn git(path: &Path, args: &[&str]) -> String {
    snapshot::git(path, args).unwrap()
}

fn seed_motor_cache(f: &Fixture, url: &str, source: &Path) {
    let cache = Cache::new(&f.scratch.join("module-state")).repository(url);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    git(source, &["clone", "--bare", ".", cache.to_str().unwrap()]);
}

fn lock(sources: &[String]) -> String {
    sources
        .iter()
        .enumerate()
        .map(|(i, s)| {
            format!("[[package]]\nname = \"p{i}\"\nversion = \"0.1.0\"\nsource = {s:?}\n")
        })
        .collect()
}
fn bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, path: &Path, result: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                result.insert(path.strip_prefix(root).unwrap().to_owned(), vec![]);
                visit(root, &path, result);
            } else {
                result.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, root, &mut result);
    result
}
#[test]
fn lockfile_parses_queries_escapes_duplicates_and_multiple_commits() {
    let a = "a".repeat(40);
    let b = "b".repeat(64);
    let url = "https://example.invalid/repo%20name.git";
    let mut sources: Vec<_> = ["", "?branch=feature%2Fone", "?tag=v1", "?rev=abc"]
        .into_iter()
        .map(|query| format!("git+{url}{query}#{a}"))
        .collect();
    sources.extend([
        format!("git+{url}#{b}"),
        "registry+https://registry.invalid".into(),
        format!("git+{url}#BAD"),
        format!("git+{url}"),
    ]);
    assert_eq!(
        snapshot::parse_lockfile(&lock(&sources))
            .unwrap()
            .commits_by_url,
        BTreeMap::from([(url.into(), vec![a, b])])
    );
}
#[tokio::test]
async fn run_lockfile_source_is_commit_not_worktree() {
    let f = Fixture::new(Cut::None, 28).await;
    let url = "https://example.invalid/locked.git";
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    fs::write(f.key.join("Cargo.lock"), lock(&[format!("git+{url}#{a}")])).unwrap();
    git(&f.key, &["add", "Cargo.lock"]);
    git(
        &f.key,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "locked",
        ],
    );
    fs::write(f.key.join("Cargo.lock"), lock(&[format!("git+{url}#{a}")])).unwrap();
    let s = Snapshots::build(
        &f.config,
        f.key.to_str().unwrap(),
        f.main.to_str().unwrap(),
        &[],
        &f.scratch.join("spool"),
        Uuid::now_v7(),
        None,
    )
    .unwrap_or_else(|_| panic!("snapshot failed"));
    fs::write(f.key.join("Cargo.lock"), lock(&[format!("git+{url}#{b}")])).unwrap();
    assert_eq!(
        snapshot::lockfile_sources(&s.main.path, &s.main.commit)
            .unwrap()
            .commits_by_url,
        BTreeMap::from([(url.into(), vec![a.clone()])])
    );
    assert_eq!(
        s.git_dependencies,
        BTreeMap::from([(url.into(), vec![a.clone()])])
    );
    assert!(
        snapshot::lockfile_sources(&f.main, &git(&f.main, &["rev-parse", "HEAD"]))
            .unwrap()
            .commits_by_url
            .is_empty()
    );
}
fn isolated_cargo_home(test: &str) -> bool {
    const CHILD: &str = "MOTOR_TEST_DEPENDENCIES_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return false;
    }
    // Cargo-home selection is process-wide; isolate it from parallel tests.
    let home = ScratchDir::new("motor-dependencies-cargo-home");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("tests::git_dependencies::{test}"),
            "--nocapture",
        ])
        .env(CHILD, test)
        .env("CARGO_HOME", home.as_ref())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "dependency job failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

fn commit_all(path: &Path, message: &str) -> String {
    git(path, &["add", "."]);
    git(
        path,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            message,
        ],
    );
    git(path, &["rev-parse", "HEAD"])
}

fn own_cargo_home() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_HOME").unwrap())
}

const COMMONS_URL: &str = "https://example.invalid/commons.git";

/// The default branch locks another commit, which is on neither this computer nor
/// the runner. A worktree's job needs only the commit that its own lockfile names.
#[tokio::test]
async fn cached_dependency_is_offered_without_changing_snapshot() {
    if isolated_cargo_home("cached_dependency_is_offered_without_changing_snapshot") {
        return;
    }
    use super::recovery::{collect, terminal};
    let f = Fixture::new(Cut::None, 28).await;
    let dependency = f.scratch.join("dependency");
    fs::create_dir(&dependency).unwrap();
    git(&dependency, &["init"]);
    fs::write(dependency.join("source"), "dependency\n").unwrap();
    let commit = commit_all(&dependency, "dependency");
    let cache = own_cargo_home().join("git/db/commons-test");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    git(
        &dependency,
        &["clone", "--bare", ".", cache.to_str().unwrap()],
    );
    let missing = "b".repeat(40);
    for (checkout, locked) in [(&f.main, &missing), (&f.key, &commit)] {
        fs::write(
            checkout.join("Cargo.lock"),
            lock(&[format!("git+{COMMONS_URL}#{locked}")]),
        )
        .unwrap();
        commit_all(checkout, "lock");
    }
    let snapshot = git(&f.key, &["rev-parse", "HEAD"]);
    let tree = git(&f.key, &["rev-parse", "HEAD^{tree}"]);
    let cache_before = bytes(&own_cargo_home());
    let motor = f.motor();
    for cold in [true, false] {
        f.proxy.frames.lock().unwrap().clear();
        let records = collect(motor.run(f.request("true")).unwrap()).await;
        assert_eq!(terminal(&records).outcome, Outcome::Exit { code: 0 });
        let frames = f.proxy.frames.lock().unwrap();
        let run = frames
            .iter()
            .find_map(|frame| match frame {
                Frame::Run(run) => Some(run),
                _ => None,
            })
            .unwrap();
        assert_eq!(run.snapshot_commit, snapshot);
        assert_eq!(run.tree_hash, tree);
        assert_eq!(run.git_dependencies.len(), 1);
        let dependency = &run.git_dependencies[0];
        assert_eq!(dependency.url, COMMONS_URL);
        assert_eq!(dependency.commits, std::slice::from_ref(&commit));
        assert_eq!(dependency.bundle.is_some(), cold);
        if let Some(bundle) = &dependency.bundle {
            assert_eq!(bundle.repository, COMMONS_URL);
            assert!(bundle.length > 0);
            assert!(frames.iter().any(
                |frame| matches!(frame, Frame::BundleChunk { index, .. } if *index == bundle.index)
            ));
        }
        if cold {
            assert_eq!(bytes(&own_cargo_home()), cache_before);
            // The caller must find the required commit locally before asking
            // the runner. Supply it from ck-motor's cache instead of Cargo's.
            seed_motor_cache(&f, COMMONS_URL, &cache);
            fs::remove_dir_all(&cache).unwrap();
        }
    }
    assert_eq!(git(&f.key, &["rev-parse", "HEAD"]), snapshot);
    assert_eq!(
        fs::read_to_string(f.key.join("Cargo.lock")).unwrap(),
        lock(&[format!("git+{COMMONS_URL}#{commit}")])
    );
}

#[tokio::test]
async fn next_locked_commit_uploads_only_what_the_runner_lacks() {
    if isolated_cargo_home("next_locked_commit_uploads_only_what_the_runner_lacks") {
        return;
    }
    use super::recovery::{collect, terminal};
    use sha2::{Digest, Sha256};
    let f = Fixture::new(Cut::None, 28).await;
    let dependency = f.scratch.join("dependency");
    fs::create_dir(&dependency).unwrap();
    git(&dependency, &["init"]);
    // Hashes do not compress, so a bundle's size shows whether it has this file.
    let large: Vec<u8> = (0..8192u32)
        .flat_map(|block| Sha256::digest(block.to_le_bytes()))
        .collect();
    fs::write(dependency.join("large"), &large).unwrap();
    let oldest = commit_all(&dependency, "oldest");
    fs::write(dependency.join("source"), "held\n").unwrap();
    let held = commit_all(&dependency, "held");
    fs::write(dependency.join("source"), "next\n").unwrap();
    let next = commit_all(&dependency, "next");
    let cache = own_cargo_home().join("git/db/commons-test");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    git(
        &dependency,
        &["clone", "--bare", ".", cache.to_str().unwrap()],
    );
    let motor = f.motor();
    let mut lengths = Vec::new();
    for commit in [&held, &next, &oldest] {
        fs::write(
            f.key.join("Cargo.lock"),
            lock(&[format!("git+{COMMONS_URL}#{commit}")]),
        )
        .unwrap();
        commit_all(&f.key, "lock");
        f.proxy.frames.lock().unwrap().clear();
        let records = collect(motor.run(f.request("true")).unwrap()).await;
        assert_eq!(terminal(&records).outcome, Outcome::Exit { code: 0 });
        let frames = f.proxy.frames.lock().unwrap();
        let run = frames
            .iter()
            .find_map(|frame| match frame {
                Frame::Run(run) => Some(run),
                _ => None,
            })
            .unwrap();
        assert_eq!(run.git_dependencies.len(), 1);
        assert_eq!(
            run.git_dependencies[0].commits,
            std::slice::from_ref(commit)
        );
        lengths.push(run.git_dependencies[0].bundle.as_ref().map(|b| b.length));
    }
    let large = large.len() as u64;
    assert!(
        matches!(lengths[..], [Some(full), Some(delta), None] if full > large && delta < large / 20),
        "{large} bytes of history: {lengths:?}"
    );
}

#[test]
fn cache_lookup_bundle_is_complete_single_ref_and_cache_byte_identical() {
    let scratch = ScratchDir::new("motor-dependency-cache");
    let source = scratch.join("source");
    fs::create_dir_all(&source).unwrap();
    git(&source, &["init"]);
    fs::write(source.join("lib.rs"), "pub fn x() {}\n").unwrap();
    git(&source, &["add", "."]);
    git(
        &source,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "source",
        ],
    );
    let commit = git(&source, &["rev-parse", "HEAD"]);
    let home = scratch.join("cargo");
    let db = home.join("git/db");
    fs::create_dir_all(&db).unwrap();
    let wrong = db.join("private-aaa");
    fs::create_dir(&wrong).unwrap();
    git(&wrong, &["init", "--bare"]);
    let cache = db.join("private-zzz");
    git(
        &source,
        &[
            "clone",
            "--bare",
            source.to_str().unwrap(),
            cache.to_str().unwrap(),
        ],
    );
    let url = "https://unroutable.invalid/private.git";
    assert_eq!(
        snapshot::cached_commit(&home, url, &commit),
        Some(cache.clone())
    );
    let remote_only = "a".repeat(40);
    let sources = BTreeMap::from([(url.into(), vec![commit.clone(), remote_only.clone()])]);
    let held = [GitDependencyCandidates {
        url: url.into(),
        commits: vec![remote_only.clone()],
    }];
    let motor_cache = Cache::new(&scratch);
    let before = bytes(&home);
    let spool = scratch.join("spool");
    fs::create_dir(&spool).unwrap();
    let mut upload = vec![];
    let deps = snapshot::dependency_bundles(
        &sources,
        Some(&held),
        false,
        &home,
        &motor_cache,
        &spool,
        &mut upload,
        Uuid::now_v7(),
        false,
    )
    .unwrap();
    assert_eq!(bytes(&home), before);
    assert_eq!(deps.len(), 2);
    assert_eq!(deps[1].commits, std::slice::from_ref(&remote_only));
    assert!(deps[1].bundle.is_none());
    assert_eq!(upload.len(), 1);
    let bundle = spool.join("bundle-0");
    assert_eq!(
        git(&source, &["bundle", "list-heads", bundle.to_str().unwrap()]),
        format!("{commit} refs/ck-motor/dep/{commit}")
    );
    let empty = scratch.join("empty");
    fs::create_dir(&empty).unwrap();
    git(&empty, &["init", "--bare"]);
    git(&empty, &["bundle", "verify", bundle.to_str().unwrap()]);
    git(
        &empty,
        &[
            "fetch",
            bundle.to_str().unwrap(),
            &format!("refs/ck-motor/dep/{commit}:refs/ck-motor/dep/{commit}"),
        ],
    );
    assert_eq!(git(&empty, &["cat-file", "-t", &commit]), "commit");
    let mut upload = vec![];
    let held = [GitDependencyCandidates {
        url: url.into(),
        commits: vec![commit, remote_only],
    }];
    assert!(snapshot::dependency_bundles(
        &sources,
        Some(&held),
        false,
        &home,
        &motor_cache,
        &spool,
        &mut upload,
        Uuid::now_v7(),
        false,
    )
    .unwrap()
    .iter()
    .all(|d| d.bundle.is_none()));
    assert!(upload.is_empty());
}

#[tokio::test]
async fn locked_git_fetch_failure_refuses_before_upload() {
    use super::recovery::{collect, terminal};

    let remote = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/unreachable.git", remote.local_addr().unwrap());
    let contacted = tokio::spawn(async move {
        // Close before TLS can start. The port belongs to the test for the
        // whole attempt; it cannot be claimed by an unrelated server.
        let (connection, _) = remote.accept().await.unwrap();
        drop(connection);
    });
    let f = Fixture::new(Cut::None, 28).await;
    let commit = "a".repeat(40);
    fs::write(
        f.key.join("Cargo.lock"),
        lock(&[format!("git+{url}#{commit}")]),
    )
    .unwrap();
    let records = collect(f.motor().run(f.request("true")).unwrap()).await;
    let result = terminal(&records);
    assert_eq!(
        result.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::SnapshotFailed
        }
    );
    assert_eq!(result.ran, Some(Ran::None));
    let detail = result
        .refusal_detail
        .as_deref()
        .expect("dependency refusal detail");
    assert!(
        detail.starts_with(&format!("locked git dependency {url} at {commit}")),
        "{detail}"
    );
    assert!(detail.contains("git fetch failed"), "{detail}");
    assert!(
        detail.ends_with(
            "fetch it with `cargo fetch` in this checkout, or run the job with network access"
        ),
        "{detail}"
    );
    {
        let frames = f.proxy.frames.lock().unwrap();
        assert!(
            frames.is_empty(),
            "fetch failed after contacting the runner"
        );
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), contacted)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn old_runner_without_capability_receives_no_dependency_chunks() {
    let scratch = ScratchDir::new("motor-old-runner-dependencies");
    let spool = scratch.join("spool");
    fs::create_dir(&spool).unwrap();
    let home = scratch.join("cargo");
    let cache = home.join("git/db/private-fakehash");
    fs::create_dir_all(&cache).unwrap();
    git(&cache, &["init"]);
    fs::write(cache.join("source"), "dependency").unwrap();
    git(&cache, &["add", "."]);
    git(
        &cache,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "cache",
        ],
    );
    let commit = git(&cache, &["rev-parse", "HEAD"]);
    let sources = BTreeMap::from([("https://example.invalid/private.git".into(), vec![commit])]);
    let motor_cache = Cache::new(&scratch);
    let mut upload = vec![];
    assert!(snapshot::dependency_bundles(
        &sources,
        None,
        false,
        &home,
        &motor_cache,
        &spool,
        &mut upload,
        Uuid::now_v7(),
        false,
    )
    .unwrap()
    .is_empty());
    assert!(upload.is_empty());
    assert_eq!(
        snapshot::dependency_bundles(
            &sources,
            Some(&[]),
            false,
            &home,
            &motor_cache,
            &spool,
            &mut upload,
            Uuid::now_v7(),
            false,
        )
        .unwrap()
        .len(),
        1
    );
    assert_eq!(upload.len(), 1);
}

#[test]
fn dependency_submodules_warning_names_url() {
    let scratch = ScratchDir::new("motor-dependency-submodules");
    git(&scratch, &["init"]);
    fs::write(
        scratch.join(".gitmodules"),
        "[submodule \"private\"]\npath = sub\nurl = https://example.invalid/sub.git\n",
    )
    .unwrap();
    git(&scratch, &["add", "."]);
    git(
        &scratch,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "submodules",
        ],
    );
    let commit = git(&scratch, &["rev-parse", "HEAD"]);
    let url = "https://example.invalid/private.git";
    let warning = snapshot::submodule_warning(&scratch, url, &commit).unwrap();
    assert!(warning.contains(url));
    assert!(warning.contains("submodule repositories are not shipped"));
}

#[tokio::test]
async fn legacy_runner_capability_suppresses_run_dependency_frames() {
    use super::recovery::{collect, terminal};
    use std::sync::atomic::Ordering;
    let f = Fixture::new(Cut::None, 28).await;
    f.proxy.legacy_have.store(true, Ordering::SeqCst);
    let url = "https://example.invalid/private.git";
    let commit = git(&f.key, &["rev-parse", "HEAD"]);
    seed_motor_cache(&f, url, &f.key);
    fs::write(
        f.key.join("Cargo.lock"),
        lock(&[format!("git+{url}#{commit}")]),
    )
    .unwrap();
    git(&f.key, &["add", "Cargo.lock"]);
    git(
        &f.key,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "locked",
        ],
    );
    let motor = f.motor();
    let records = collect(motor.run(f.request("true")).unwrap()).await;
    assert_eq!(terminal(&records).outcome, Outcome::Exit { code: 0 });
    let frames = f.proxy.frames.lock().unwrap();
    assert!(frames.iter().any(
        |frame| matches!(frame, Frame::Have { git_dependencies, .. } if git_dependencies == &[url])
    ));
    let manifests = frames
        .iter()
        .find_map(|frame| match frame {
            Frame::Run(r) => {
                assert!(r.git_dependencies.is_empty());
                Some(&r.bundles)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(manifests.len(), 2);
    assert!(frames
        .iter()
        .any(|frame| matches!(frame, Frame::BundleChunk { index: 1, .. })));
    assert!(!frames
        .iter()
        .any(|frame| matches!(frame, Frame::BundleChunk { index, .. } if *index >= 2)));
}
