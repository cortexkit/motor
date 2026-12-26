use super::{setup, trees, Backend, Config, HostBackend, Trees};
use crate::{cargo_gc::fixture, workspace::git};
use cortexkit_test_support::ScratchDir;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

fn commit(source: &Path, lock: Option<&str>) -> String {
    let path = source.join("Cargo.lock");
    if let Some(lock) = lock {
        fs::write(path, lock).unwrap();
    } else {
        fs::remove_file(path).unwrap();
    }
    git(source, &["add", "-A", "-f"]).unwrap();
    git(
        source,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "fixture",
        ],
    )
    .unwrap();
    git(source, &["rev-parse", "HEAD"]).unwrap()
}

struct Repo {
    root: ScratchDir,
    config: Config,
    trees: Trees,
    source: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let root = ScratchDir::new("version-sweep");
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        git(&source, &["init"]).unwrap();
        let mut config = Config::new(root.join("runner"), "version-sweep");
        config.per_job = true;
        config.owned_workspace_roots = vec![root.join("checkouts")];
        fs::create_dir_all(&config.owned_workspace_roots[0]).unwrap();
        let trees = trees(&config);
        Self {
            root,
            config,
            trees,
            source,
        }
    }

    fn mirror(&self) -> PathBuf {
        let mirror = self.trees.mirror(self.source.to_str().unwrap());
        fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        git(
            &self.root,
            &[
                "clone",
                "--bare",
                self.source.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        )
        .unwrap();
        mirror
    }

    fn checkout(&self, mirror: &Path, name: &str, previous: &str) -> PathBuf {
        let checkout = self.config.owned_workspace_roots[0].join(name);
        git(
            &self.root,
            &[
                "clone",
                mirror.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        )
        .unwrap();
        git(&checkout, &["checkout", "--detach", previous]).unwrap();
        checkout
    }

    fn materialize(&self, checkout: &Path, previous: Option<&str>, incoming: &str) {
        let mut setup = setup(checkout);
        setup.previous_snapshot = previous.map(str::to_string);
        setup.request.repository_root = self.source.to_str().unwrap().to_string();
        setup.request.snapshot_commit = incoming.to_string();
        setup.request.base_commit = Some(incoming.to_string());
        setup.request.tree_hash = git(
            &self.source,
            &["rev-parse", &format!("{incoming}^{{tree}}")],
        )
        .unwrap();
        let prepared = HostBackend
            .materialize(&self.config, &self.trees, &setup)
            .unwrap();
        assert_eq!(prepared.target, checkout.join("target"));
    }
}

const OLD: &str = r#"
version = 4
[[package]]
name = "layout-app"
version = "0.1.0"
[[package]]
name = "layout-dep"
version = "0.1.0"
[[package]]
name = "layout-mac"
version = "0.1.0"
[[package]]
name = "removed"
version = "0.1.0"
"#;

const NEW: &str = r#"
version = 4
[[package]]
name = "layout-app"
version = "0.2.0"
[[package]]
name = "layout-dep"
version = "0.1.0"
[[package]]
name = "layout-mac"
version = "0.2.0"
[[package]]
name = "layout-mac"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

#[test]
fn setup_sweeps_changed_and_removed_local_crates_in_both_layouts() {
    let repo = Repo::new();
    let old = commit(&repo.source, Some(OLD));
    let new = commit(&repo.source, Some(NEW));
    let mirror = repo.mirror();
    let checkout = repo.checkout(&mirror, "warm", &old);
    let v1 = checkout.join("target");
    let v2 = v1.join("bd/ab/0123456789abcd");
    fixture::materialize(&v1, fixture::V1);
    fixture::materialize(&v2, fixture::V2);
    fixture::materialize(
        &v1,
        concat!(
            "debug/build/layout-app-0123456789abcdef/output\n",
            "debug/deps/layout-app-0123456789abcdef\n",
            "debug/deps/liblayout_app-0123456789abcdef.unknown\n",
            "debug/deps/liblayout_app-extra-0123456789abcdef.rlib\n",
            "debug/incremental/layout_app-09abczdef1234/cache\n",
            "debug/incremental/layout_app-0123456789abcdef/cache\n",
            "debug/incremental/layout_dep-09abczdef1234/cache\n",
            "debug/deps/libremoved-0123456789abcdef.rlib\n",
            "debug/build/removed/0123456789abcdef/out/data\n",
            "aarch64-unknown-linux-gnu/release/deps/libremoved-0123456789abcdef.rlib\n",
            "release/build/layout-app/not-a-unit/out/data\n",
            "bd/ab/not-a-build/debug/deps/libremoved-0123456789abcdef.rlib\n",
        ),
    );

    let outside = repo.root.join("outside");
    fs::create_dir(&outside).unwrap();
    let link = v1.join("debug/.fingerprint/layout-app-0123456789abcdef");
    symlink(&outside, &link).unwrap();
    let nested = v1.join("release/build/removed/0123456789abcdef/out");
    fs::create_dir_all(nested.parent().unwrap()).unwrap();
    symlink(&outside, &nested).unwrap();

    repo.materialize(&checkout, Some(&old), &new);

    for path in [
        v1.join("debug/deps/liblayout_app-3a6bf1534f17adfe.rlib"),
        v1.join("debug/deps/layout-app-0123456789abcdef"),
        v1.join("debug/.fingerprint/layout-app-3a6bf1534f17adfe"),
        v1.join("debug/build/layout-app-0123456789abcdef"),
        v1.join("debug/incremental/layout_app-09abczdef1234"),
        v1.join("debug/deps/libremoved-0123456789abcdef.rlib"),
        v1.join("debug/build/removed"),
        v1.join("aarch64-unknown-linux-gnu/release/deps/libremoved-0123456789abcdef.rlib"),
        v2.join("debug/build/layout-app"),
    ] {
        assert!(!path.exists(), "superseded output still exists: {path:?}");
    }
    for path in [
        v1.join("debug/deps/liblayout_dep-bfba641ef5327106.rlib"),
        v1.join("debug/deps/liblayout_mac-1cda89f657f0a4b6.so"),
        v1.join("debug/deps/liblayout_app-0123456789abcdef.unknown"),
        v1.join("debug/deps/liblayout_app-extra-0123456789abcdef.rlib"),
        v1.join("debug/incremental/layout_dep-09abczdef1234/cache"),
        v1.join("debug/incremental/layout_app-0123456789abcdef/cache"),
        v1.join("release/build/layout-app/not-a-unit/out/data"),
        v1.join("bd/ab/not-a-build/debug/deps/libremoved-0123456789abcdef.rlib"),
        v2.join("debug/build/layout-dep"),
        v2.join("debug/build/layout-mac"),
    ] {
        assert!(path.exists(), "unrelated output was removed: {path:?}");
    }
    assert_eq!(fs::read_link(link).unwrap(), outside);
    assert_eq!(fs::read_link(nested).unwrap(), outside);
}

fn lock(packages: &[(&str, &str)]) -> String {
    let packages: String = packages
        .iter()
        .map(|(name, version)| format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n"))
        .collect();
    format!("version = 4\n{packages}")
}

/// Commits these lock files and no others.
fn commit_locks(source: &Path, locks: &[(&str, String)]) -> String {
    for folder in ["", "one", "two"] {
        let path = source.join(folder).join("Cargo.lock");
        if path.exists() {
            fs::remove_file(path).unwrap();
        }
    }
    for (folder, lock) in locks {
        fs::create_dir_all(source.join(folder)).unwrap();
        fs::write(source.join(folder).join("Cargo.lock"), lock).unwrap();
    }
    // A repository may be without any lock file.
    fs::write(source.join("README"), format!("{locks:?}")).unwrap();
    git(source, &["add", "-A", "-f"]).unwrap();
    let identity = [
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=f@example.invalid",
    ];
    let commit = ["-c", "commit.gpgsign=false", "commit", "-m", "fixture"];
    git(source, &[&identity[..], &commit[..]].concat()).unwrap();
    git(source, &["rev-parse", "HEAD"]).unwrap()
}

/// Every project of a checkout builds into the top target folder, because jobs
/// get one fixed `CARGO_TARGET_DIR`.
#[test]
fn setup_sweeps_the_crates_of_every_lock_file_unless_one_still_has_the_version() {
    let app = |version| lock(&[("app", version)]);
    let both = |version| lock(&[("app", version), ("other", "0.1.0")]);
    let other = || lock(&[("other", "0.1.0")]);
    let registry = "version = 4\n[[package]]\nname = \"app\"\nversion = \"0.3.0\"\nsource = \"registry+https://example.invalid\"\n";
    let too_many = (0..129)
        .map(|index| (format!("many/{index}"), other()))
        .collect::<Vec<_>>();
    let cases = [
        (
            "changed beside an unchanged top lock file",
            vec![("", other()), ("one", app("0.1.0"))],
            vec![("", other()), ("one", app("0.2.0"))],
            true,
        ),
        (
            "changed without a top lock file",
            vec![("one", app("0.1.0"))],
            vec![("one", app("0.2.0"))],
            true,
        ),
        (
            "removed from a nested lock file",
            vec![("one", both("0.1.0"))],
            vec![("one", other())],
            true,
        ),
        (
            "moved to another project at the same version",
            vec![("one", both("0.1.0")), ("two", other())],
            vec![("one", other()), ("two", both("0.1.0"))],
            false,
        ),
        (
            "another project still has the old version",
            vec![("one", app("0.1.0")), ("two", app("0.1.0"))],
            vec![("one", app("0.2.0")), ("two", app("0.1.0"))],
            false,
        ),
        (
            "another project already had the new version",
            vec![("one", app("0.1.0")), ("two", app("0.2.0"))],
            vec![("one", app("0.2.0")), ("two", app("0.2.0"))],
            false,
        ),
        (
            "another project has the name from a registry",
            vec![("one", app("0.1.0")), ("two", registry.into())],
            vec![("one", app("0.2.0")), ("two", registry.into())],
            false,
        ),
        (
            "the lock file is gone",
            vec![("", other()), ("one", app("0.1.0"))],
            vec![("", other())],
            false,
        ),
        (
            "another lock file can't be read",
            vec![("", app("0.1.0")), ("one", "[[package]".into())],
            vec![("", app("0.2.0")), ("one", "[[package]".into())],
            false,
        ),
    ];
    for (name, before, after, swept) in cases {
        let repo = Repo::new();
        let old = commit_locks(&repo.source, &before);
        let new = commit_locks(&repo.source, &after);
        assert_sweep(&repo, name, &old, &new, swept);
    }

    let repo = Repo::new();
    for (folder, lock) in &too_many {
        fs::create_dir_all(repo.source.join(folder)).unwrap();
        fs::write(repo.source.join(folder).join("Cargo.lock"), lock).unwrap();
    }
    let old = commit_locks(&repo.source, &[("", app("0.1.0"))]);
    let new = commit_locks(&repo.source, &[("", app("0.2.0"))]);
    assert_sweep(&repo, "too many lock files", &old, &new, false);
}

fn assert_sweep(repo: &Repo, name: &str, old: &str, new: &str, swept: bool) {
    let mirror = repo.mirror();
    let checkout = repo.checkout(&mirror, "warm", old);
    let target = checkout.join("target");
    fixture::materialize(
        &target,
        concat!(
            "debug/deps/libapp-0123456789abcdef.rlib\n",
            "debug/deps/libother-0123456789abcdef.rlib\n",
        ),
    );
    repo.materialize(&checkout, Some(old), new);
    let kept = |file: &str| target.join("debug/deps").join(file).exists();
    assert_eq!(!kept("libapp-0123456789abcdef.rlib"), swept, "{name}");
    assert!(kept("libother-0123456789abcdef.rlib"), "{name}");
}

#[test]
fn setup_keeps_build_outputs_when_snapshot_lockfiles_are_unavailable() {
    let repo = Repo::new();
    let old = commit(&repo.source, Some(OLD));
    let new = commit(&repo.source, Some(NEW));
    let absent = commit(&repo.source, None);
    let malformed = commit(&repo.source, Some("[[package]"));
    let unrelated = commit(&repo.source, Some("[another-table]\nvalue = 1\n"));
    fs::remove_file(repo.source.join("Cargo.lock")).unwrap();
    symlink("version = 4", repo.source.join("Cargo.lock")).unwrap();
    git(&repo.source, &["add", "-f", "Cargo.lock"]).unwrap();
    git(
        &repo.source,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "symlinked lockfile",
        ],
    )
    .unwrap();
    let symlinked = git(&repo.source, &["rev-parse", "HEAD"]).unwrap();
    let mirror = repo.mirror();
    let missing = "f".repeat(40);
    for (name, previous, incoming) in [
        ("no-record", None, new.as_str()),
        ("empty-record", Some(""), &new),
        ("missing-commit", Some(missing.as_str()), &new),
        ("missing-previous-lock", Some(absent.as_str()), &new),
        ("missing-incoming-lock", Some(old.as_str()), &absent),
        ("bad-previous-lock", Some(malformed.as_str()), &new),
        ("bad-incoming-lock", Some(old.as_str()), &malformed),
        ("unrelated-toml", Some(old.as_str()), &unrelated),
        ("symlinked-incoming-lock", Some(old.as_str()), &symlinked),
    ] {
        let checkout = repo.checkout(&mirror, name, &old);
        fixture::materialize(&checkout.join("target"), fixture::V1);
        repo.materialize(&checkout, previous, incoming);
        assert!(
            checkout
                .join("target/debug/deps/liblayout_app-3a6bf1534f17adfe.rlib")
                .is_file(),
            "{name}"
        );
    }
}

#[test]
fn setup_does_not_sweep_shared_runner_build_outputs() {
    let mut repo = Repo::new();
    repo.config.per_job = false;
    let old = commit(&repo.source, Some(OLD));
    let new = commit(&repo.source, Some(NEW));
    let mirror = repo.mirror();
    let checkout = repo.checkout(&mirror, "shared", &old);
    fixture::materialize(&checkout.join("target"), fixture::V1);
    repo.materialize(&checkout, Some(&old), &new);
    assert!(checkout
        .join("target/debug/deps/liblayout_app-3a6bf1534f17adfe.rlib")
        .is_file());
}
