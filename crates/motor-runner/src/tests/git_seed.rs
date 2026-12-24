//! `seed-git` puts published Git history into a machine image. The image is
//! restored days later on a machine whose runner has no record of any job, so
//! the seed must survive that runner's first start by itself.
use super::*;
use crate::git_seed::command;
use crate::workspace::dependencies::locked_dependencies;
use serde_json::{json, Value};

const URL: &str = "https://github.com/example/dependency.git";
const REPOSITORY_REF: &str = "refs/ck-motor/seed";

fn runner_config(f: &Fixture) -> Config {
    let mut config = f.config();
    config.manual_tick = true;
    config
}

/// Start and stop a runner once, as the image build does before seeding.
fn state(f: &Fixture) -> Config {
    let config = runner_config(f);
    drop(Runner::open(config.clone()).unwrap());
    config
}

/// One bundle of `source` under `reference`, and its manifest entry.
fn entry(f: &Fixture, source: &Path, reference: &str, extra: &[&str]) -> Value {
    let commit = git(source, &["rev-parse", "HEAD"]);
    let bundles = f.scratch.join("bundles");
    fs::create_dir_all(&bundles).unwrap();
    let made = bundles.join("made");
    git(source, &["update-ref", reference, &commit]);
    let mut args = vec!["bundle", "create", text(&made), reference];
    args.extend(extra);
    git(source, &args);
    git(source, &["update-ref", "-d", reference]);
    let bytes = fs::read(&made).unwrap();
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    fs::rename(&made, bundles.join(format!("{sha256}.bundle"))).unwrap();
    json!({"commit": commit, "bytes": bytes.len(), "sha256": sha256})
}

fn repository(f: &Fixture) -> Value {
    let mut entry = entry(f, &f.main, REPOSITORY_REF, &[]);
    entry["kind"] = "repository".into();
    entry["path"] = f.root.clone().into();
    entry
}

fn dependency(f: &Fixture) -> Value {
    let commit = git(&f.sibling, &["rev-parse", "HEAD"]);
    let mut entry = entry(f, &f.sibling, &format!("refs/ck-motor/dep/{commit}"), &[]);
    entry["kind"] = "dependency".into();
    entry["url"] = URL.into();
    entry
}

/// Run `seed-git` on a manifest of `entries`, with the bundles or `--check`.
fn seed_once(f: &Fixture, config: &Config, entries: &[Value], check: bool) -> io::Result<Value> {
    let total: u64 = entries.iter().map(|e| e["bytes"].as_u64().unwrap()).sum();
    let manifest = serde_json::to_vec(&json!({
        "schema": 1,
        "captured_at": "2026-12-22T00:00:00+00:00",
        "entries": entries,
        "total_bytes": total,
    }))
    .unwrap();
    let path = f.scratch.join("git-seed.json");
    fs::write(&path, &manifest).unwrap();
    let bundles = f.scratch.join("bundles");
    let sha256 = format!("{:x}", Sha256::digest(&manifest));
    let mut args = vec![
        "--state-root",
        text(&config.state_root),
        "--instance",
        &config.instance,
        "--manifest",
        text(&path),
        "--manifest-sha256",
        &sha256,
    ];
    if check {
        args.push("--check");
    } else {
        args.extend(["--bundles", text(&bundles)]);
    }
    let args: Vec<_> = args.into_iter().map(str::to_owned).collect();
    command(&args).map(|report| serde_json::from_str(&report).unwrap())
}

/// `seed_once`, waiting out the moment a dropped runner's threads can still
/// hold its lock.
fn seed(f: &Fixture, config: &Config, entries: &[Value], check: bool) -> io::Result<Value> {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match seed_once(f, config, entries, check) {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && std::time::Instant::now() < end =>
            {
                std::thread::park_timeout(Duration::from_millis(5))
            }
            result => return result,
        }
    }
}

fn mirrors(config: &Config) -> Vec<PathBuf> {
    ["mirrors", "git-deps"]
        .into_iter()
        .filter_map(|kind| fs::read_dir(config.state_dir().join(kind)).ok())
        .flatten()
        .map(|entry| entry.unwrap().path())
        .collect()
}

fn objects(mirror: &Path) -> usize {
    git(
        mirror,
        &["cat-file", "--batch-all-objects", "--batch-check"],
    )
    .lines()
    .count()
}

#[tokio::test]
async fn seeded_repository_survives_the_first_start_and_an_upload_carries_only_new_objects() {
    let f = Fixture::new();
    commit(&f.main, "published\n");
    let config = state(&f);
    let entries = [repository(&f)];
    let seeded = entries[0]["commit"].as_str().unwrap().to_owned();
    let report = seed(&f, &config, &entries, false).unwrap();
    assert_eq!(
        (
            &report["entries"],
            &report["repositories"],
            &report["dependencies"]
        ),
        (&json!(1), &json!(1), &json!(0))
    );
    assert!(!report.to_string().contains(&f.root), "{report}");
    assert!(!config.state_dir().join("spools/git-seed").exists());

    // Days pass before a machine is restored from the image. Opening a runner
    // repairs mirrors, prunes refs and retires unused mirrors.
    f.clock
        .fetch_add(20 * 24 * 60 * 60 * 1000, Ordering::SeqCst);
    let runner = reopen(config.clone());
    runner.maintenance().unwrap();
    let mirror = runner.core.trees.mirror(&f.root);
    assert_eq!(
        git(&mirror, &["for-each-ref", "--format=%(refname)"]),
        format!("refs/seeds/{seeded}")
    );
    assert_eq!(
        workspace::mirror_identity(&mirror).0.as_deref(),
        Some(f.root.as_str())
    );
    // The check reads only, so it works while the runner serves.
    seed(&f, &config, &entries, true).unwrap();
    {
        let inner = runner.core.inner.lock().unwrap();
        assert!(inner.catalog.repositories.is_empty());
        assert!(inner.catalog.workspaces.is_empty());
        assert!(inner.jobs.is_empty(), "a seed must not start a warm build");
    }

    let (next, _) = commit(&f.main, "new work\n");
    let held = runner.have(vec![RepositoryCandidates {
        repository: f.root.clone(),
        commits: vec![next.clone(), seeded.clone()],
    }]);
    assert_eq!(held[0].commits, vec![seeded.clone()]);
    let before = objects(&mirror);
    let (mut run, mut bytes) = f.run("true");
    let (manifest, thin) = held_prerequisites::thin_bundle(&f, &seeded);
    run.bundles[0] = manifest;
    bytes[0] = thin;
    f.submit(&runner, &run, &bytes);
    assert_eq!(git(&mirror, &["cat-file", "-t", &next]), "commit");
    // The new commit, its tree and its one changed file.
    assert_eq!(objects(&mirror) - before, 3);
}

#[test]
fn seeded_dependency_is_reported_after_the_first_start() {
    let f = Fixture::new();
    let config = state(&f);
    let entries = [dependency(&f)];
    seed(&f, &config, &entries, false).unwrap();
    let runner = reopen(config.clone());
    runner.maintenance().unwrap();
    let held = runner.have_dependencies(vec![URL.into()]).unwrap();
    assert_eq!(held[0].commits, [entries[0]["commit"].as_str().unwrap()]);
    seed(&f, &config, &entries, true).unwrap();
}

/// An upload may continue history the mirror already holds, but an image must
/// not depend on what an earlier image left there.
#[test]
fn seed_refuses_a_dependency_delta_even_on_held_history() {
    let f = Fixture::new();
    let config = state(&f);
    seed(&f, &config, &[dependency(&f)], false).unwrap();
    let (next, _) = commit(&f.sibling, "next\n");
    let mut delta = entry(
        &f,
        &f.sibling,
        &format!("refs/ck-motor/dep/{next}"),
        &["^HEAD~1"],
    );
    delta["kind"] = "dependency".into();
    delta["url"] = URL.into();
    let error = seed(&f, &config, &[delta], false).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("bundle does not carry its full history"),
        "{error}"
    );
}

#[test]
fn refused_seed_leaves_no_mirror() {
    let f = Fixture::new();
    commit(&f.main, "second\n");
    let config = state(&f);
    let good = repository(&f);
    let refuse = |bad: Value, reason: &str| {
        let error = seed(&f, &config, &[good.clone(), bad], false).unwrap_err();
        assert!(
            error.to_string().contains(&format!("entry 2: {reason}")),
            "{error}"
        );
        assert!(!error.to_string().contains(&f.root), "{error}");
        assert!(mirrors(&config).is_empty(), "{reason}");
        assert!(!config.state_dir().join("spools/git-seed").exists());
    };
    // These bundles match their digests, so the entry before them is already
    // imported when they are refused.
    let mut wrong_commit = dependency(&f);
    wrong_commit["commit"] = "a".repeat(40).into();
    refuse(
        wrong_commit,
        "bundle does not carry exactly the manifest commit",
    );
    let mut partial = entry(&f, &f.main, REPOSITORY_REF, &["^HEAD~1"]);
    partial["kind"] = "repository".into();
    partial["path"] = f.canonical.clone().into();
    refuse(partial, "bundle does not carry its full history");

    let mut relative = good.clone();
    relative["path"] = "relative".into();
    refuse(relative, "needs one valid path or URL");
    refuse(good.clone(), "repeats an earlier entry");

    let tampered = dependency(&f);
    let path = f.scratch.join(format!(
        "bundles/{}.bundle",
        tampered["sha256"].as_str().unwrap()
    ));
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, &bytes).unwrap();
    refuse(tampered, "bundle SHA-256 differs from the manifest");

    let error = seed(&f, &config, std::slice::from_ref(&good), true).unwrap_err();
    assert!(error.to_string().contains("1 of 1"), "{error}");
}

#[test]
fn a_running_runner_and_a_wrong_manifest_digest_are_refused() {
    let f = Fixture::new();
    let config = runner_config(&f);
    let runner = Runner::open(config.clone()).unwrap();
    let entries = [repository(&f)];
    let error = seed_once(&f, &config, &entries, false).unwrap_err();
    assert!(error.to_string().contains("a runner is using"), "{error}");
    drop(runner);
    seed(&f, &config, &entries, false).unwrap();
    let args = [
        "--state-root",
        text(&config.state_root),
        "--manifest",
        text(&f.scratch.join("git-seed.json")),
        "--manifest-sha256",
        &"0".repeat(64),
        "--check",
    ]
    .map(str::to_owned);
    let error = command(&args).unwrap_err();
    assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
}

/// A refreshed image can be built from the previous one, seed included.
#[test]
fn a_newer_seed_replaces_the_older_one_and_repeating_it_changes_nothing() {
    let f = Fixture::new();
    let config = state(&f);
    seed(&f, &config, &[repository(&f)], false).unwrap();
    let (newer, _) = commit(&f.main, "newer\n");
    let entries = [repository(&f)];
    let mirror = config
        .state_dir()
        .join("mirrors")
        .join(workspace::name(&f.root));
    for _ in 0..2 {
        seed(&f, &config, &entries, false).unwrap();
        assert_eq!(
            git(&mirror, &["for-each-ref", "--format=%(refname)"]),
            format!("refs/seeds/{newer}")
        );
    }
    assert_eq!(workspace::packs(&mirror), 2);
}

/// The seed export, the client and the runner must derive the same dependency
/// URLs from a lockfile, or a seeded dependency is never found.
#[test]
fn lockfile_vectors_match_the_seed_export() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../../script/boat-image/git-seed-vectors.json"
    ))
    .unwrap();
    let lines: Vec<&str> = vectors["lockfile"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    let found: Vec<_> = locked_dependencies(&lines.join("\n"))
        .unwrap()
        .into_iter()
        .map(|d| json!({"url": d.url, "commit": d.commits[0]}))
        .collect();
    assert_eq!(Value::from(found), vectors["sources"]);
}
