use super::*;
use crate::workspace::dependencies::{configure_fetch_git, fetch_command};

const URL: &str = "https://unroutable.invalid/private.git";
fn declaration(url: &str, commits: &[&str]) -> GitDependency {
    GitDependency {
        url: url.into(),
        commits: commits.iter().map(|c| c.to_string()).collect(),
        bundle: None,
    }
}
fn dep_bundle(
    f: &Fixture,
    source: &Path,
    oid: &str,
    index: u32,
    extra: &[&str],
) -> (GitDependency, Vec<u8>) {
    let reference = format!("refs/ck-motor/dep/{oid}");
    git(source, &["update-ref", &reference, oid]);
    let path = f.scratch.join(format!("dep-{index}.bundle"));
    let mut args = vec!["bundle", "create", text(&path), &reference];
    args.extend(extra);
    git(source, &args);
    git(source, &["update-ref", "-d", &reference]);
    let bytes = fs::read(path).unwrap();
    let mut d = declaration(URL, &[oid]);
    d.bundle = Some(BundleManifest {
        index,
        repository: URL.into(),
        length: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(&bytes)),
    });
    (d, bytes)
}
fn stage(f: &Fixture, d: &GitDependency, bytes: &[u8]) -> PathBuf {
    let directory = f.scratch.join(format!("upload-{}", Uuid::now_v7()));
    fs::create_dir(&directory).unwrap();
    fs::write(
        directory.join(d.bundle.as_ref().unwrap().index.to_string()),
        bytes,
    )
    .unwrap();
    directory
}
fn import(runner: &Runner, directory: &Path, deps: &[GitDependency]) {
    runner
        .core
        .trees
        .validate_dependency_bundles(directory, deps)
        .unwrap();
    runner
        .core
        .trees
        .import_dependencies(directory, deps)
        .unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn sibling_git_lockfile_pins_routed_bundle_aliases() {
    let f = Fixture::new();
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    fs::write(
        f.sibling.join("Cargo.lock"),
        format!("version=4\n[[package]]\nname='private'\nversion='0.1.0'\nsource='git+{URL}?branch=sibling#{oid}'\n"),
    ).unwrap();
    commit(&f.sibling, "sibling locked dependency");
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let (mut request, bytes) = f.run("true");
    let (mut dependency, bundle) = dep_bundle(&f, &f.main, &oid, 2, &[]);
    let directory = stage(&f, &dependency, &bundle);
    import(&runner, &directory, std::slice::from_ref(&dependency));
    dependency.bundle = None;
    request.git_dependencies = vec![dependency];
    upload_and_fetch(&runner, &request, &bytes);
    let trees = &runner.core.trees;
    let lockfiles = trees.checkout_dependency_lockfiles(
        &request.repository_root,
        &request.snapshot_commit,
        &request.siblings,
    );
    assert!(lockfiles[0].is_empty(), "main has no git dependencies");
    assert_eq!(lockfiles.len(), 2);
    let (routes, missing) = trees
        .dependency_fetch_routes_for_lockfiles(&request.git_dependencies, &lockfiles)
        .unwrap();
    assert!(missing.is_empty(), "{missing:?}");
    trees
        .refresh_dependency_aliases_for_lockfiles(&lockfiles, &routes)
        .unwrap();
    let mirror = &routes[URL];
    assert_eq!(git(mirror, &["rev-parse", "refs/heads/sibling"]), oid);
    assert_eq!(git(mirror, &["rev-parse", "HEAD"]), oid);
    assert_eq!(
        git(mirror, &["rev-parse", &format!("refs/ck-motor/dep/{oid}")]),
        oid
    );
}

#[test]
#[cfg(target_os = "linux")]
fn nested_lockfiles_in_main_and_sibling_block_incomplete_mirror_routes() {
    for sibling in [false, true] {
        let f = Fixture::new();
        let checkout = if sibling { &f.sibling } else { &f.main };
        let a = git(&f.main, &["rev-parse", "HEAD"]);
        let (b, _) = commit(&f.main, "unshipped dependency");
        let root_lock = lock_sources(&[format!("git+{URL}?rev={a}#{a}")]);
        fs::write(checkout.join("Cargo.lock"), &root_lock).unwrap();
        fs::create_dir(checkout.join("nested")).unwrap();
        fs::write(checkout.join("nested/Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(
            checkout.join("nested/Cargo.lock"),
            lock_sources(&[format!("git+{URL}?rev={b}#{b}")]),
        )
        .unwrap();
        commit(checkout, "nested lock");
        let mut config = f.config();
        config.manual_tick = true;
        let runner = Runner::open(config).unwrap();
        let (request, bytes) = f.run("true");
        let (dependency, bundle) = dep_bundle(&f, &f.main, &a, 2, &[]);
        import(
            &runner,
            &stage(&f, &dependency, &bundle),
            std::slice::from_ref(&dependency),
        );
        upload_and_fetch(&runner, &request, &bytes);
        let locks = runner.core.trees.checkout_dependency_lockfiles(
            &request.repository_root,
            &request.snapshot_commit,
            &request.siblings,
        );
        let (routes, missing) = runner
            .core
            .trees
            .dependency_fetch_routes_for_lockfiles(&[dependency], &locks)
            .unwrap();
        assert!(
            !routes.contains_key(URL),
            "nested commit B is absent (sibling={sibling})"
        );
        assert!(missing.iter().any(|s| s.contains(&b)), "{missing:?}");
    }
}

#[test]
fn dependency_bad_commit_and_local_urls_are_refused() {
    for oid in [
        "ABC",
        &"A".repeat(40),
        &"a".repeat(39),
        &"b".repeat(65),
        "--help",
    ] {
        assert!(workspace::validate_dependencies(&[declaration(URL, &[oid])]).is_err());
    }
    for url in [
        "file:///tmp/repo",
        "https:///",
        "repo",
        "git@host:repo",
        "https://host/repo\n",
        "ext::command",
        "https://user:secret@host/repo",
        "ssh://user:secret@host/repo",
    ] {
        assert!(workspace::validate_dependencies(&[declaration(url, &[&"a".repeat(40)])]).is_err());
    }
    for url in [
        URL,
        "http://host/repo",
        "ssh://git@host/repo",
        "git://host/repo",
    ] {
        assert!(workspace::validate_dependencies(&[declaration(
            url,
            &[&"a".repeat(40), &"b".repeat(64)]
        )])
        .is_ok());
    }
}
#[test]
fn two_ref_dependency_bundle_is_refused_before_any_import() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    git(&f.main, &["update-ref", "refs/extra", &oid]);
    let (d, bytes) = dep_bundle(&f, &f.main, &oid, 0, &["refs/extra"]);
    let directory = stage(&f, &d, &bytes);
    assert!(runner
        .core
        .trees
        .validate_dependency_bundles(&directory, &[d])
        .is_err());
    assert!(!runner.core.trees.dependency_mirror(URL).exists());
}
#[test]
fn dependency_wrong_ref_annotated_tag_and_prerequisites_are_refused() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let first = git(&f.main, &["rev-parse", "HEAD"]);
    let (mut wrong, bytes) = dep_bundle(&f, &f.main, &first, 0, &[]);
    let directory = stage(&f, &wrong, &bytes);
    wrong.commits = vec!["a".repeat(40)];
    assert!(runner
        .core
        .trees
        .validate_dependency_bundles(&directory, &[wrong])
        .is_err());
    git(
        &f.main,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "tag",
            "-a",
            "v1",
            "-m",
            "tag",
        ],
    );
    let tag = git(&f.main, &["rev-parse", "v1"]);
    let (d, bytes) = dep_bundle(&f, &f.main, &tag, 1, &[]);
    let directory = stage(&f, &d, &bytes);
    assert!(runner
        .core
        .trees
        .validate_dependency_bundles(&directory, &[d])
        .is_err());
    let (second, _) = commit(&f.main, "second\n");
    let excluded = format!("^{first}");
    let (d, bytes) = dep_bundle(&f, &f.main, &second, 2, &[&excluded]);
    let directory = stage(&f, &d, &bytes);
    assert!(runner
        .core
        .trees
        .validate_dependency_bundles(&directory, &[d])
        .is_err());
}

/// A stop during the first import of a dependency leaves its mirror half set up.
#[test]
fn a_dependency_mirror_left_half_created_accepts_the_next_upload() {
    for stopped in ["before git init", "during git init", "before the settings"] {
        let f = Fixture::new();
        let mut config = f.config();
        config.manual_tick = true;
        let mirror = config
            .state_dir()
            .join("git-deps")
            .join(format!("{}.git", workspace::name(URL)));
        fs::create_dir_all(&mirror).unwrap();
        if stopped != "before git init" {
            git(&mirror, &["init", "--bare"]);
        }
        if stopped == "during git init" {
            fs::remove_dir_all(mirror.join("objects")).unwrap();
        }
        let runner = Runner::open(config).unwrap();
        assert_eq!(runner.core.trees.dependency_mirror(URL), mirror);
        let held = || runner.have_dependencies(vec![URL.into()]).unwrap();
        assert!(held()[0].commits.is_empty(), "{stopped}");

        let commit = git(&f.main, &["rev-parse", "HEAD"]);
        let (dependency, bytes) = dep_bundle(&f, &f.main, &commit, 0, &[]);
        let directory = stage(&f, &dependency, &bytes);
        import(&runner, &directory, std::slice::from_ref(&dependency));
        assert_eq!(held()[0].commits, [commit], "{stopped}");
        for setting in ["gc.auto", "maintenance.auto"] {
            let expected = if setting == "gc.auto" { "0" } else { "false" };
            assert_eq!(git(&mirror, &["config", "--local", setting]), expected);
        }
    }
}

/// A stop in the middle of a Git write leaves lock files in complete mirrors.
#[tokio::test]
async fn uploads_work_again_after_a_stop_during_a_git_write() {
    let f = Fixture::new();
    let config = f.config();
    let runner = Runner::open(config.clone()).unwrap();
    let commit = git(&f.main, &["rev-parse", "HEAD"]);
    let (dependency, bytes) = dep_bundle(&f, &f.main, &commit, 0, &[]);
    let directory = stage(&f, &dependency, &bytes);
    import(&runner, &directory, std::slice::from_ref(&dependency));
    let (first, bundles) = f.run("true");
    f.submit(&runner, &first, &bundles);
    assert_eq!(
        terminal(&runner, first.job_id).await.outcome,
        Outcome::Exit { code: 0 }
    );
    let repository = runner.core.trees.mirror(&first.repository_root);
    let packages = runner.core.trees.dependency_mirror(URL);
    drop(runner);

    let mut left = Vec::new();
    for (mirror, reference) in [
        (
            &repository,
            format!("refs/snapshots/{}", first.snapshot_commit),
        ),
        (&packages, format!("refs/ck-motor/dep/{commit}")),
    ] {
        for file in [
            "config.lock",
            "HEAD.lock",
            "packed-refs.lock",
            "packed-refs.new",
            "shallow.lock",
            &format!("{reference}.lock"),
        ] {
            left.push(mirror.join(file));
        }
    }
    for file in &left {
        fs::write(file, "").unwrap();
    }
    // The checkout is the job's, whose own Git may be writing in it.
    let checkout = Path::new(&f.key).join(".git/config.lock");
    fs::write(&checkout, "").unwrap();

    let runner = reopen(config);
    for file in &left {
        assert!(!file.exists(), "{}", file.display());
    }
    assert!(checkout.exists());
    fs::remove_file(&checkout).unwrap();
    import(&runner, &directory, std::slice::from_ref(&dependency));
    let (second, bundles) = f.run("true");
    f.submit(&runner, &second, &bundles);
    assert_eq!(
        terminal(&runner, second.job_id).await.outcome,
        Outcome::Exit { code: 0 }
    );
}

#[test]
fn a_dependency_reply_names_only_refs_whose_commits_are_there() {
    let f = Fixture::new();
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let mut expected = BTreeSet::new();
    for index in 0..3 {
        let (oid, _) = commit(&f.main, &format!("dependency {index}\n"));
        let (dependency, bytes) = dep_bundle(&f, &f.main, &oid, index, &[]);
        let directory = stage(&f, &dependency, &bytes);
        import(&runner, &directory, std::slice::from_ref(&dependency));
        expected.insert(oid);
    }
    let mirror = runner.core.trees.dependency_mirror(URL);
    let kept = expected.first().unwrap().clone();
    let tree = git(&mirror, &["rev-parse", &format!("{kept}^{{tree}}")]);
    let missing = "a".repeat(40);
    for object in [&tree, &missing] {
        let reference = mirror.join("refs/ck-motor/dep").join(object);
        fs::create_dir_all(reference.parent().unwrap()).unwrap();
        fs::write(reference, format!("{object}\n")).unwrap();
    }
    // A ref whose name doesn't match its commit proves nothing about the name.
    let misnamed = "b".repeat(40);
    let reference = format!("refs/ck-motor/dep/{misnamed}");
    git(&mirror, &["update-ref", &reference, &kept]);
    let reply = runner.have_dependencies(vec![URL.into()]).unwrap();
    assert_eq!(reply.len(), 1);
    assert_eq!(reply[0].commits.len(), expected.len());
    assert_eq!(
        reply[0].commits.iter().cloned().collect::<BTreeSet<_>>(),
        expected
    );
}

/// Commits named as prerequisites in a bundle's header.
fn header_prerequisites(bundle: &[u8]) -> Vec<String> {
    bundle
        .split(|&byte| byte == b'\n')
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.strip_prefix(b"-"))
        .map(|line| String::from_utf8(line[..40].to_vec()).unwrap())
        .collect()
}

/// Check out `parent`, then commit a crate whose `value()` returns `value`.
fn dependency_revision(source: &Path, parent: Option<&str>, value: u32) -> String {
    if let Some(parent) = parent {
        git(source, &["checkout", "--detach", parent]);
    }
    fs::write(
        source.join("src/lib.rs"),
        format!("pub fn value() -> u32 {{ {value} }}\n"),
    )
    .unwrap();
    commit(source, &format!("revision {value}")).0
}

fn dependency_source(f: &Fixture) -> PathBuf {
    let source = f.scratch.join("delta-dep");
    fs::create_dir_all(source.join("src")).unwrap();
    git(&source, &["init"]);
    fs::write(
        source.join("Cargo.toml"),
        "[package]\nname = \"tiny_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    source
}

#[test]
fn dependency_delta_on_held_history_builds_offline() {
    let f = Fixture::new();
    let source = dependency_source(&f);
    let base = dependency_revision(&source, None, 1);
    let held = dependency_revision(&source, Some(&base), 2);
    let newer = dependency_revision(&source, Some(&held), 3);
    // Not an ancestor or descendant of any held commit: they share only `base`,
    // which has no ref of its own in the mirror.
    let diverged = dependency_revision(&source, Some(&base), 4);
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let (full, bytes) = dep_bundle(&f, &source, &held, 0, &[]);
    import(
        &runner,
        &stage(&f, &full, &bytes),
        std::slice::from_ref(&full),
    );
    let mirror = runner.core.trees.dependency_mirror(URL);
    let excluded = format!("^{held}");
    let rustup = PathBuf::from(std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".rustup")
            .into_os_string()
    }));
    for (index, wanted, value, prerequisite) in [(1, &newer, 3, &held), (2, &diverged, 4, &base)] {
        let (delta, bytes) = dep_bundle(&f, &source, wanted, index, &[&excluded]);
        assert_eq!(
            header_prerequisites(&bytes),
            std::slice::from_ref(prerequisite)
        );
        import(
            &runner,
            &stage(&f, &delta, &bytes),
            std::slice::from_ref(&delta),
        );
        git(&mirror, &["fsck", "--connectivity-only", wanted]);

        let workspace = f.scratch.join(format!("delta-workspace-{index}"));
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("Cargo.toml"), format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ntiny_dep = {{ git = \"{URL}\", rev = \"{wanted}\" }}\n")).unwrap();
        fs::write(
            workspace.join("src/main.rs"),
            format!("const _: () = assert!({value} > 0);\nfn main() {{ assert_eq!(tiny_dep::value(), {value}); }}\n"),
        )
        .unwrap();
        let lock = format!("version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"tiny_dep\"]\n[[package]]\nname = \"tiny_dep\"\nversion = \"0.1.0\"\nsource = \"git+{URL}?rev={wanted}#{wanted}\"\n");
        fs::write(workspace.join("Cargo.lock"), &lock).unwrap();
        let cargo = f.scratch.join(format!("delta-cargo-{index}"));
        fs::create_dir_all(&cargo).unwrap();
        let trees = &runner.core.trees;
        let (routes, missing) = trees.dependency_fetch_routes(&[delta], &lock).unwrap();
        assert!(missing.is_empty(), "{missing:?}");
        trees.refresh_dependency_aliases(&lock, &routes).unwrap();
        let fetch = fetch_command(&trees.state, &workspace, &routes, &cargo, &rustup)
            .unwrap()
            .env("CARGO_NET_OFFLINE", "false")
            .output()
            .unwrap();
        assert!(
            fetch.status.success(),
            "{}",
            String::from_utf8_lossy(&fetch.stderr)
        );
        let run = Command::new("cargo")
            .args(["run", "--locked", "--offline"])
            .current_dir(&workspace)
            .env("CARGO_HOME", &cargo)
            .env("RUSTUP_HOME", &rustup)
            .env("CARGO_TARGET_DIR", workspace.join("target"))
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
    }
    let refs = git(
        &mirror,
        &["for-each-ref", "--format=%(refname)", "refs/ck-motor/"],
    );
    let mut expected = [&held, &newer, &diverged].map(|c| format!("refs/ck-motor/dep/{c}"));
    expected.sort();
    assert_eq!(refs.lines().collect::<Vec<_>>(), expected);
}

/// A root project and a nested one can lock one branch at different commits when
/// only one of them was updated.
#[test]
fn two_lock_files_with_one_branch_at_two_commits_both_resolve_offline() {
    let f = Fixture::new();
    let source = dependency_source(&f);
    let base = dependency_revision(&source, None, 1);
    let later = dependency_revision(&source, Some(&base), 2);
    // The branch was rewritten: neither of these two reaches the other.
    let rewritten = dependency_revision(&source, Some(&base), 3);
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let mut dependencies = Vec::new();
    for (index, commit) in [&base, &later, &rewritten].into_iter().enumerate() {
        let (dependency, bytes) = dep_bundle(&f, &source, commit, index as u32, &[]);
        import(
            &runner,
            &stage(&f, &dependency, &bytes),
            std::slice::from_ref(&dependency),
        );
        dependencies.push(dependency);
    }
    let rustup = PathBuf::from(std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".rustup")
            .into_os_string()
    }));
    let trees = &runner.core.trees;
    let mut case = 0;
    for (query, selector) in [("", ""), ("?branch=main", ", branch = \"main\"")] {
        for commits in [
            [&base, &later],
            [&later, &base],
            [&later, &rewritten],
            [&rewritten, &later],
        ] {
            case += 1;
            let projects = commits.map(|commit| {
                let workspace = f.scratch.join(format!("pinned-{case}-{commit}"));
                fs::create_dir_all(workspace.join("src")).unwrap();
                fs::write(workspace.join("src/lib.rs"), "").unwrap();
                fs::write(workspace.join("Cargo.toml"), format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ntiny_dep = {{ git = \"{URL}\"{selector} }}\n")).unwrap();
                let lock = format!("version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"tiny_dep\"]\n[[package]]\nname = \"tiny_dep\"\nversion = \"0.1.0\"\nsource = \"git+{URL}{query}#{commit}\"\n");
                fs::write(workspace.join("Cargo.lock"), &lock).unwrap();
                (workspace, lock)
            });
            let locks = projects.each_ref().map(|(_, lock)| lock.as_str());
            let (routes, missing) = trees
                .dependency_fetch_routes(&dependencies, locks[0])
                .unwrap();
            assert!(missing.is_empty(), "{missing:?}");
            trees
                .refresh_dependency_aliases_for_lockfiles(&locks, &routes)
                .unwrap();
            // A job fetches every graph into one Cargo home.
            let cargo = f.scratch.join(format!("pinned-cargo-{case}"));
            fs::create_dir_all(&cargo).unwrap();
            for ((workspace, lock), commit) in projects.iter().zip(commits) {
                let fetch = fetch_command(&trees.state, workspace, &routes, &cargo, &rustup)
                    .unwrap()
                    .env("CARGO_NET_OFFLINE", "false")
                    .output()
                    .unwrap();
                assert!(
                    fetch.status.success(),
                    "{query} {commit}: {}",
                    String::from_utf8_lossy(&fetch.stderr)
                );
                let metadata = Command::new("cargo")
                    .args(["metadata", "--locked", "--offline", "--format-version", "1"])
                    .current_dir(workspace)
                    .env("CARGO_HOME", &cargo)
                    .env("RUSTUP_HOME", &rustup)
                    .output()
                    .unwrap();
                assert!(
                    metadata.status.success(),
                    "{query} {commit}: {}",
                    String::from_utf8_lossy(&metadata.stderr)
                );
                let metadata = String::from_utf8_lossy(&metadata.stdout);
                assert!(
                    metadata.contains(&format!("git+{URL}{query}#{commit}")),
                    "{query} {commit}: {metadata}"
                );
                assert_eq!(
                    &fs::read_to_string(workspace.join("Cargo.lock")).unwrap(),
                    lock
                );
            }
        }
    }
}

#[test]
fn dependency_prerequisite_without_a_dependency_ref_is_missing_history() {
    let f = Fixture::new();
    let source = dependency_source(&f);
    let held = dependency_revision(&source, None, 1);
    let unproven = dependency_revision(&source, Some(&held), 2);
    let wanted = dependency_revision(&source, Some(&unproven), 3);
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let trees = &runner.core.trees;
    let (full, bytes) = dep_bundle(&f, &source, &held, 0, &[]);
    import(&runner, &stage(&f, &full, &bytes), &[full]);
    let mirror = trees.dependency_mirror(URL);
    let (delta, bytes) = dep_bundle(&f, &source, &wanted, 1, &[&format!("^{unproven}")]);
    assert_eq!(
        header_prerequisites(&bytes),
        std::slice::from_ref(&unproven)
    );
    let upload = stage(&f, &delta, &bytes);
    let validate = || trees.validate_dependency_bundles(&upload, std::slice::from_ref(&delta));
    let refused = |state: &str| {
        let error = validate().unwrap_err();
        assert_eq!(
            crate::engine::transfer_refusal(&error),
            RefusalReason::TransferInterrupted,
            "{state}: {error}"
        );
        assert!(error.to_string().contains(&unproven), "{state}: {error}");
    };
    refused("absent");
    // The object and all its ancestors arrive, but no dependency ref reaches it.
    git(&mirror, &["fetch", text(&source), &unproven]);
    git(&mirror, &["cat-file", "-e", &unproven]);
    refused("present as an object");
    git(&mirror, &["update-ref", "refs/heads/alias", &unproven]);
    refused("reachable from another kind of ref");
    let reference = format!("refs/ck-motor/dep/{unproven}");
    git(&mirror, &["update-ref", &reference, &unproven]);
    validate().unwrap();
}

#[test]
fn dependency_delta_that_hides_a_missing_parent_is_refused() {
    let f = Fixture::new();
    let source = dependency_source(&f);
    let held = dependency_revision(&source, None, 1);
    let side = dependency_revision(&source, Some(&held), 2);
    let main = dependency_revision(&source, Some(&held), 3);
    let tree = git(&source, &["rev-parse", &format!("{main}^{{tree}}")]);
    let merge = git(
        &source,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            &tree,
            "-p",
            &main,
            "-p",
            &side,
            "-m",
            "merge",
        ],
    );
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let trees = &runner.core.trees;
    let (full, bytes) = dep_bundle(&f, &source, &held, 0, &[]);
    import(&runner, &stage(&f, &full, &bytes), &[full]);
    let (delta, bytes) = dep_bundle(
        &f,
        &source,
        &merge,
        1,
        &[&format!("^{held}"), &format!("^{side}")],
    );
    let mut named = header_prerequisites(&bytes);
    named.sort();
    let mut expected = [held.clone(), side.clone()];
    expected.sort();
    assert_eq!(named, expected);
    // Drop the header line that admits the second parent is not in the bundle.
    let marker = format!("\n-{side}");
    let start = bytes
        .windows(marker.len())
        .position(|window| window == marker.as_bytes())
        .unwrap();
    let end = start + 1 + bytes[start + 1..].iter().position(|&b| b == b'\n').unwrap();
    let lying = [&bytes[..start], &bytes[end..]].concat();
    assert_eq!(header_prerequisites(&lying), std::slice::from_ref(&held));
    let error = trees
        .validate_dependency_bundles(&stage(&f, &delta, &lying), std::slice::from_ref(&delta))
        .unwrap_err();
    assert!(error.to_string().contains(&side), "{error}");

    let excluded = format!("^{held}");
    let (honest, bytes) = dep_bundle(&f, &source, &merge, 2, &[&excluded]);
    import(&runner, &stage(&f, &honest, &bytes), &[honest]);
}

#[test]
fn unterminated_or_malformed_dependency_header_is_refused() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    let (d, bytes) = dep_bundle(&f, &f.main, &oid, 0, &[]);
    let end = bytes.windows(2).position(|w| w == b"\n\n").unwrap();
    let mut malformed = bytes.clone();
    malformed.splice(end + 1..end + 1, *b"-HEAD\n");
    for (bytes, reason) in [
        (&bytes[..=end], "unterminated dependency bundle header"),
        (&malformed[..], "invalid dependency bundle prerequisite"),
    ] {
        let error = runner
            .core
            .trees
            .validate_dependency_bundles(&stage(&f, &d, bytes), std::slice::from_ref(&d))
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn bundled_entries_require_one_commit_and_no_duplicate_bundle() {
    let f = Fixture::new();
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    let (d, _) = dep_bundle(&f, &f.main, &oid, 0, &[]);
    assert!(workspace::validate_dependencies(&[d.clone(), d.clone()]).is_err());
    let mut multiple = d.clone();
    multiple.commits.push("a".repeat(40));
    assert!(workspace::validate_dependencies(&[multiple]).is_err());
    let declared = declaration(URL, &[&oid, &"b".repeat(40)]);
    assert!(workspace::validate_dependencies(&[d, declared]).is_ok());
}
#[test]
fn routing_requires_every_commit_across_repeated_url_entries() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    let (d, bytes) = dep_bundle(&f, &f.main, &oid, 0, &[]);
    let directory = stage(&f, &d, &bytes);
    import(&runner, &directory, std::slice::from_ref(&d));
    let missing = "a".repeat(40);
    let dependencies = [d.clone(), declaration(URL, &[&missing])];
    let (routes, diagnostic) = runner.core.trees.dependency_routes(&dependencies).unwrap();
    assert!(routes.is_empty());
    assert_eq!(
        diagnostic,
        [format!("git dependency {URL} missing commit {missing}")]
    );
    let (second, _) = commit(&f.main, "second\n");
    let (d2, bytes) = dep_bundle(&f, &f.main, &second, 1, &[]);
    let directory = stage(&f, &d2, &bytes);
    import(&runner, &directory, std::slice::from_ref(&d2));
    let (routes, missing) = runner.core.trees.dependency_routes(&[d, d2]).unwrap();
    assert!(routes.contains_key(URL));
    assert!(missing.is_empty());
    let held = runner.have_dependencies(vec![URL.into()]).unwrap();
    assert_eq!(
        held[0].commits.iter().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from([oid, second])
    );
    let mirror = runner.core.trees.dependency_mirror(URL);
    assert_eq!(git(&mirror, &["config", "gc.auto"]), "0");
    fs::remove_dir_all(mirror).unwrap();
    assert!(runner.have_dependencies(vec![URL.into()]).unwrap()[0]
        .commits
        .is_empty());
}
/// Git rewrites an address by its longest matching prefix, so two copies whose
/// addresses start the same are both used, without asking the network.
#[test]
fn copies_whose_addresses_start_the_same_are_both_used() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let longer = format!("{URL}-utils");
    let first = git(&f.main, &["rev-parse", "HEAD"]);
    let (short, bytes) = dep_bundle(&f, &f.main, &first, 0, &[]);
    import(
        &runner,
        &stage(&f, &short, &bytes),
        std::slice::from_ref(&short),
    );
    let (second, _) = commit(&f.main, "the other repository\n");
    let (mut long, bytes) = dep_bundle(&f, &f.main, &second, 1, &[]);
    long.url = longer.clone();
    long.bundle.as_mut().unwrap().repository = longer.clone();
    import(
        &runner,
        &stage(&f, &long, &bytes),
        std::slice::from_ref(&long),
    );
    let (routes, missing) = runner.core.trees.dependency_routes(&[short, long]).unwrap();
    assert!(missing.is_empty(), "{missing:?}");
    for (url, held, other) in [(URL, &first, &second), (&longer, &second, &first)] {
        let mut command = Command::new("git");
        command.args(["ls-remote", url]);
        configure_fetch_git(&mut command, &f.scratch.join("home"), &routes).unwrap();
        let listed = command.output().unwrap();
        assert!(listed.status.success(), "{listed:?}");
        let listed = String::from_utf8(listed.stdout).unwrap();
        assert!(listed.contains(held.as_str()), "{url}: {listed}");
        assert!(!listed.contains(other.as_str()), "{url}: {listed}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn a_copy_hidden_by_a_longer_address_without_one_is_named_to_the_caller() {
    use crate::workspace::dependencies::unused_copies;
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    let (d, bytes) = dep_bundle(&f, &f.main, &oid, 0, &[]);
    import(&runner, &stage(&f, &d, &bytes), std::slice::from_ref(&d));
    // The lockfile names a second repository that nobody uploaded.
    let locks = [lock_sources(&[
        format!("git+{URL}?rev={oid}#{oid}"),
        format!("git+{URL}-utils?rev={oid}#{oid}"),
    ])];
    let dependencies = [d];
    let (routes, _) = runner
        .core
        .trees
        .dependency_fetch_routes_for_lockfiles(&dependencies, &locks)
        .unwrap();
    assert!(routes.is_empty());
    let warnings = unused_copies(&dependencies, &locks, &routes);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains(&format!("{URL} is not used")));
    assert!(warnings[0].contains(&format!("{URL}-utils starts the same")));

    let (routes, _) = runner
        .core
        .trees
        .dependency_fetch_routes_for_lockfiles(&dependencies, &locks[..0])
        .unwrap();
    assert!(routes.contains_key(URL));
    assert!(unused_copies(&dependencies, &locks[..0], &routes).is_empty());
}

#[test]
fn a_url_is_not_routed_if_a_longer_one_without_a_copy_starts_with_it() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    let (d, bytes) = dep_bundle(&f, &f.main, &oid, 0, &[]);
    let directory = stage(&f, &d, &bytes);
    import(&runner, &directory, std::slice::from_ref(&d));
    let longer = format!("{URL}/extra");
    let (routes, _) = runner
        .core
        .trees
        .dependency_routes(&[d, declaration(&longer, &[&oid])])
        .unwrap();
    assert!(!routes.contains_key(URL));
}

#[test]
fn credential_helper_and_inherited_git_config_cannot_run_during_fetch() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let f = Fixture::new();
    let account = f.scratch.join("account");
    let empty = f.scratch.join("empty-home");
    fs::create_dir(&account).unwrap();
    fs::create_dir(&empty).unwrap();
    let account_marker = f.scratch.join("account-helper-ran");
    let inherited_marker = f.scratch.join("inherited-helper-ran");
    fs::write(
        account.join(".gitconfig"),
        format!(
            "[credential]\nhelper = \"!echo leaked > '{}'\"\n",
            account_marker.display()
        ),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let remote = format!("http://{}/private.git", listener.local_addr().unwrap());
    let serving = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request);
        stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let before: BTreeMap<_, _> = std::env::vars_os().collect();
    let mut cmd = Command::new("git");
    cmd.args(["ls-remote", &remote])
        .env("HOME", &account)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "credential.helper")
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("!echo leaked > '{}'", inherited_marker.display()),
        )
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY");
    configure_fetch_git(&mut cmd, &empty, &BTreeMap::new()).unwrap();
    let result = cmd.output().unwrap();
    serving.join().unwrap();
    assert!(!result.status.success());
    assert!(!account_marker.exists(), "account credential helper ran");
    assert!(
        !inherited_marker.exists(),
        "inherited credential helper ran"
    );
    assert_eq!(before, std::env::vars_os().collect());
    let mut ssh = Command::new("git");
    ssh.args(["ls-remote", "ssh://git@unroutable.invalid/private.git"]);
    configure_fetch_git(&mut ssh, &empty, &BTreeMap::new()).unwrap();
    let result = ssh.output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("transport 'ssh' not allowed"));
}

#[test]
fn git_dependency_fetch_matrix_builds_offline_and_control_without_rewrite_fails() {
    let f = Fixture::new();
    let source = f.scratch.join("tiny-dep");
    fs::create_dir_all(source.join("src")).unwrap();
    git(&source, &["init"]);
    fs::write(
        source.join("Cargo.toml"),
        "[package]\nname = \"tiny_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(source.join("src/lib.rs"), "pub fn value() -> u32 { 7 }\n").unwrap();
    let (old, _) = commit(&source, "old");
    let (tip, _) = commit(&source, "tip");
    git(&source, &["branch", "feature", &tip]);
    git(&source, &["tag", "v1", &old]);
    let rustup = PathBuf::from(std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".rustup")
            .into_os_string()
    }));
    for (i, (selector, manifest_selector, oid)) in [
        ("".to_string(), "".to_string(), tip.clone()),
        (
            "?branch=feature".to_string(),
            ", branch = \"feature\"".to_string(),
            tip.clone(),
        ),
        (
            "?tag=v1".to_string(),
            ", tag = \"v1\"".to_string(),
            old.clone(),
        ),
        (
            format!("?rev={tip}"),
            format!(", rev = \"{tip}\""),
            tip.clone(),
        ),
        (
            format!("?rev={old}"),
            format!(", rev = \"{old}\""),
            old.clone(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut config = f.config();
        config.state_root = f.scratch.join(format!("matrix-state-{i}"));
        let runner = Runner::open(config).unwrap();
        let (d, bytes) = dep_bundle(&f, &source, &oid, i as u32, &[]);
        let directory = stage(&f, &d, &bytes);
        import(&runner, &directory, std::slice::from_ref(&d));
        let mirror = runner.core.trees.dependency_mirror(URL);
        assert_eq!(
            git(&mirror, &["for-each-ref", "--format=%(refname)"]),
            format!("refs/ck-motor/dep/{oid}")
        );
        let workspace = f.scratch.join(format!("matrix-workspace-{i}"));
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("Cargo.toml"), format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ntiny_dep = {{ git = \"{URL}\"{manifest_selector} }}\n")).unwrap();
        fs::write(
            workspace.join("src/main.rs"),
            "fn main() { assert_eq!(tiny_dep::value(), 7); }\n",
        )
        .unwrap();
        fs::write(workspace.join("Cargo.lock"), format!("version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"tiny_dep\"]\n[[package]]\nname = \"tiny_dep\"\nversion = \"0.1.0\"\nsource = \"git+{URL}{selector}#{oid}\"\n")).unwrap();
        let cargo = f.scratch.join(format!("matrix-cargo-{i}"));
        fs::create_dir_all(&cargo).unwrap();
        let (routes, missing) = runner
            .core
            .trees
            .dependency_fetch_routes(
                &[d],
                &fs::read_to_string(workspace.join("Cargo.lock")).unwrap(),
            )
            .unwrap();
        assert!(missing.is_empty());
        runner
            .core
            .trees
            .refresh_dependency_aliases(
                &fs::read_to_string(workspace.join("Cargo.lock")).unwrap(),
                &routes,
            )
            .unwrap();
        let mut fetch = fetch_command(
            &runner.core.trees.state,
            &workspace,
            &routes,
            &cargo,
            &rustup,
        )
        .unwrap();
        fetch.env("CARGO_NET_OFFLINE", "false");
        let result = fetch.output().unwrap();
        assert!(
            result.status.success(),
            "selector {selector}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let result = Command::new("cargo")
            .args(["build", "--locked", "--offline"])
            .current_dir(&workspace)
            .env("CARGO_HOME", &cargo)
            .env("RUSTUP_HOME", &rustup)
            .env("CARGO_TARGET_DIR", workspace.join("target"))
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "offline {selector}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let empty_cargo = f.scratch.join(format!("control-cargo-{i}"));
        fs::create_dir_all(&empty_cargo).unwrap();
        let mut control = fetch_command(
            &runner.core.trees.state,
            &workspace,
            &BTreeMap::new(),
            &empty_cargo,
            &rustup,
        )
        .unwrap();
        control
            .env("CARGO_NET_OFFLINE", "false")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY");
        let result = control.output().unwrap();
        assert!(
            !result.status.success(),
            "unroutable control unexpectedly fetched {selector}"
        );
    }
}

fn lock_sources(sources: &[String]) -> String {
    sources
        .iter()
        .enumerate()
        .map(|(i, source)| {
            format!("[[package]]\nname = \"p{i}\"\nversion = \"0.1.0\"\nsource = {source:?}\n")
        })
        .collect()
}

#[cfg(target_os = "linux")]
struct GitHttpServer {
    url: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl GitHttpServer {
    fn new(repository: &Path) -> Self {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc,
            },
        };
        git(repository, &["update-server-info"]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let root = repository.join(".git");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("HTTP fixture: {e}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0; 8192];
                let n = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..n]);
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap();
                assert!(!path.contains(".."));
                let bytes = fs::read(root.join(path.trim_start_matches('/')));
                let (status, body) = match bytes {
                    Ok(bytes) => ("200 OK", bytes),
                    Err(_) => ("404 Not Found", Vec::new()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        Self {
            url,
            stop,
            thread: Some(thread),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for GitHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

#[test]
#[cfg(target_os = "linux")]
fn undeclared_locked_git_prefetch_failure_warns_only_for_network_jobs() {
    use crate::isolation::{cargo_prefetch_admission_with_warning, prefetch_cargo_dependencies};
    use crate::workspace::dependencies::undeclared_locked_git_commits;

    let f = Fixture::new();
    let source = f.scratch.join("upstream");
    fs::create_dir_all(source.join("src")).unwrap();
    git(&source, &["init"]);
    fs::write(
        source.join("Cargo.toml"),
        "[package]\nname='tiny_dep'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(source.join("src/lib.rs"), "pub fn value() {}\n").unwrap();
    let (commit, _) = commit(&source, "dependency");
    let server = GitHttpServer::new(&source);
    let url = &server.url;
    // Remove the upstream's advertised refs to make the prefetch fail
    // without relying on an unreachable public server or a retry timeout.
    fs::remove_file(source.join(".git/info/refs")).unwrap();

    let app = f.scratch.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    git(&app, &["init"]);
    fs::write(app.join("src/lib.rs"), "").unwrap();
    fs::write(app.join("Cargo.toml"), format!("[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ntiny_dep={{git='{url}',rev='{commit}'}}\n")).unwrap();
    let lock = format!("version=4\n[[package]]\nname='app'\nversion='0.1.0'\ndependencies=['tiny_dep']\n[[package]]\nname='tiny_dep'\nversion='0.1.0'\nsource='git+{url}?rev={commit}#{commit}'\n");
    fs::write(app.join("Cargo.lock"), &lock).unwrap();
    git(&app, &["add", "."]);
    let tree = git(&app, &["write-tree"]);

    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let lockfiles = [lock.clone()];
    let (routes, missing) = runner
        .core
        .trees
        .dependency_fetch_routes_for_lockfiles(&[], &lockfiles)
        .unwrap();
    assert!(routes.is_empty() && missing.is_empty());
    let undeclared = undeclared_locked_git_commits(&lockfiles, &[]);
    let cargo = f.scratch.join("cargo");
    fs::create_dir(&cargo).unwrap();
    fs::write(
        cargo.join("config.toml"),
        "[net]\nretry=0\ngit-fetch-with-cli=true\n",
    )
    .unwrap();
    let rustup = PathBuf::from(std::env::var_os("RUSTUP_HOME").unwrap());
    let prefetch = |tenant_vm| {
        prefetch_cargo_dependencies(
            tenant_vm,
            &runner.core.trees.state,
            &app,
            &tree,
            &[],
            &routes,
            &cargo,
            &rustup,
            None,
        )
        .map(|_| ())
    };
    let expected = format!("warning: dependency prefetch could not fetch Git dependency {url} at {commit}; the job's Cargo will fetch it.\n");
    let id = Uuid::now_v7();
    for tenant_vm in [false, true] {
        let offline =
            cargo_prefetch_admission_with_warning(id, false, prefetch(tenant_vm), &undeclared)
                .unwrap_err();
        assert!(offline.to_string().contains(url), "{offline}");
        let network =
            cargo_prefetch_admission_with_warning(id, true, prefetch(tenant_vm), &undeclared)
                .unwrap();
        assert_eq!(
            network.as_deref(),
            Some(expected.as_str()),
            "Cargo failure: {offline}"
        );
    }

    let declared = [GitDependency {
        url: url.clone(),
        commits: vec![commit],
        bundle: None,
    }];
    let none = undeclared_locked_git_commits(&lockfiles, &declared);
    assert_eq!(
        cargo_prefetch_admission_with_warning(id, true, prefetch(false), &none).unwrap(),
        None
    );

    git(&source, &["update-server-info"]);
    let result = prefetch(false);
    assert!(
        result.is_ok(),
        "undeclared Git source must fetch upstream when available: {result:?}"
    );
    assert_eq!(
        cargo_prefetch_admission_with_warning(id, true, result, &undeclared).unwrap(),
        None
    );
    assert_eq!(fs::read_to_string(app.join("Cargo.lock")).unwrap(), lock);
}

#[test]
#[cfg(target_os = "linux")]
fn stale_locked_mirror_does_not_refuse_network_cargo_update() {
    stale_locked_mirror(false);
}

#[test]
#[cfg(target_os = "linux")]
fn stale_locked_mirror_offline_refusal_names_manifest_commit_and_mirror() {
    stale_locked_mirror(true);
}

#[cfg(target_os = "linux")]
fn stale_locked_mirror(offline: bool) {
    let f = Fixture::new();
    let source = f.scratch.join("upstream");
    fs::create_dir_all(source.join("src")).unwrap();
    git(&source, &["init"]);
    fs::write(
        source.join("Cargo.toml"),
        "[package]\nname='tiny_dep'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(source.join("src/lib.rs"), "pub fn value() {}\n").unwrap();
    let (a, _) = commit(&source, "A");
    let mut config = f.config();
    config.manual_tick = true;
    let runner = Runner::open(config).unwrap();
    let (mut dependency, bytes) = dep_bundle(&f, &source, &a, 0, &[]);
    let server = GitHttpServer::new(&source);
    dependency.url = server.url.clone();
    dependency.bundle.as_mut().unwrap().repository = server.url.clone();
    import(
        &runner,
        &stage(&f, &dependency, &bytes),
        std::slice::from_ref(&dependency),
    );
    let (b, _) = commit(&source, "B");
    git(&source, &["update-server-info"]);
    let workspace = f.scratch.join("app");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(workspace.join("src/lib.rs"), "").unwrap();
    fs::write(workspace.join("Cargo.toml"), format!("[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ntiny_dep={{git='{}',rev='{b}'}}\n", server.url)).unwrap();
    let lock = format!("version=4\n[[package]]\nname='app'\nversion='0.1.0'\ndependencies=['tiny_dep']\n[[package]]\nname='tiny_dep'\nversion='0.1.0'\nsource='git+{}?rev={a}#{a}'\n", server.url);
    fs::write(workspace.join("Cargo.lock"), &lock).unwrap();
    let (routes, missing) = runner
        .core
        .trees
        .dependency_fetch_routes(&[dependency], &lock)
        .unwrap();
    assert!(missing.is_empty());
    assert!(routes.contains_key(&server.url));
    runner
        .core
        .trees
        .refresh_dependency_aliases(&lock, &routes)
        .unwrap();
    let cargo = f.scratch.join("cargo");
    fs::create_dir(&cargo).unwrap();
    let rustup = PathBuf::from(std::env::var_os("RUSTUP_HOME").unwrap());
    // Cargo's GitHub fast path requests the SHA directly. Exercise that exact
    // transport too: loopback HTTP sources use Cargo's generic ref discovery.
    let direct_home = f.scratch.join("direct-fetch");
    fs::create_dir(&direct_home).unwrap();
    git(&direct_home, &["init", "--bare"]);
    let mut direct = Command::new("git");
    direct.arg("-C").arg(&direct_home).args([
        "fetch",
        "--no-tags",
        &server.url,
        &format!("+{b}:refs/commit/{b}"),
    ]);
    configure_fetch_git(
        &mut direct,
        &runner.core.trees.state.join("fetch-home"),
        &routes,
    )
    .unwrap();
    let raw = direct.output().unwrap();
    assert!(!raw.status.success());
    assert!(
        String::from_utf8_lossy(&raw.stderr).contains("not our ref"),
        "{}",
        String::from_utf8_lossy(&raw.stderr)
    );
    let output = fetch_command(
        &runner.core.trees.state,
        &workspace,
        &routes,
        &cargo,
        &rustup,
    )
    .unwrap()
    .env("CARGO_NET_OFFLINE", "false")
    .env("CARGO_NET_RETRY", "0")
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("not found") || stderr.contains("not our ref"),
        "{stderr}"
    );
    assert!(stderr.contains(&b), "{stderr}");
    let result = crate::isolation::prefetch_cargo_dependencies(
        true,
        &runner.core.trees.state,
        &workspace,
        "HEAD",
        &[],
        &routes,
        &cargo,
        &rustup,
        None,
    );
    let result =
        crate::isolation::cargo_prefetch_admission(Uuid::now_v7(), !offline, result.map(|_| ()));
    assert_eq!(
        fs::read_to_string(workspace.join("Cargo.lock")).unwrap(),
        lock,
        "prefetch must never change the caller's lock"
    );
    if offline {
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(&server.url)
                && error.contains(&format!("rev {b} (routed to local mirror")),
            "{error}"
        );
    } else {
        result.expect("network prefetch must not refuse the job");
        let mut job = Command::new("cargo");
        job.args(["update", "-p", "tiny_dep"])
            .current_dir(&workspace)
            .env("CARGO_HOME", &cargo)
            .env("RUSTUP_HOME", &rustup)
            .env("CARGO_NET_OFFLINE", "false")
            .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true");
        configure_fetch_git(&mut job, &f.scratch.join("empty-home"), &BTreeMap::new()).unwrap();
        let output = job.output().unwrap();
        assert!(
            output.status.success(),
            "job: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(fs::read_to_string(workspace.join("Cargo.lock"))
            .unwrap()
            .contains(&format!("#{b}")));
    }
}
#[test]
fn dependency_aliases_refresh_stale_tips_and_refuse_conflicts_and_bad_refs() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let old = git(&f.main, &["rev-parse", "HEAD"]);
    let (d, bytes) = dep_bundle(&f, &f.main, &old, 0, &[]);
    import(&runner, &stage(&f, &d, &bytes), std::slice::from_ref(&d));
    let (new, _) = commit(&f.main, "new");
    let (d2, bytes) = dep_bundle(&f, &f.main, &new, 1, &[]);
    import(&runner, &stage(&f, &d2, &bytes), std::slice::from_ref(&d2));
    let (routes, _) = runner.core.trees.dependency_routes(&[d, d2]).unwrap();
    let branch = |oid: &str| lock_sources(&[format!("git+{URL}?branch=feature%2Fone#{oid}")]);
    runner
        .core
        .trees
        .refresh_dependency_aliases(&branch(&old), &routes)
        .unwrap();
    let mirror = &routes[URL];
    assert_eq!(git(mirror, &["rev-parse", "refs/heads/feature/one"]), old);
    runner
        .core
        .trees
        .refresh_dependency_aliases(&branch(&new), &routes)
        .unwrap();
    assert_eq!(git(mirror, &["rev-parse", "refs/heads/feature/one"]), new);
    let conflicting = lock_sources(&[
        format!("git+{URL}?branch=feature#{old}"),
        format!("git+{URL}?branch=feature#{new}"),
    ]);
    let error = runner
        .core
        .trees
        .refresh_dependency_aliases(&conflicting, &routes)
        .unwrap_err()
        .to_string();
    assert!(error.contains(URL) && error.contains("refs/heads/feature"));
    assert!(runner
        .core
        .trees
        .refresh_dependency_aliases(
            &lock_sources(&[format!("git+{URL}?branch=../invalid#{new}")]),
            &routes
        )
        .is_err());
    runner
        .core
        .trees
        .refresh_dependency_aliases(
            &lock_sources(&[format!("git+{URL}?rev={old}#{old}")]),
            &routes,
        )
        .unwrap();
    assert_eq!(
        git(
            mirror,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/",
                "refs/tags/"
            ]
        ),
        format!("refs/heads/ck-motor-rev/{old}")
    );
    assert_eq!(
        git(mirror, &["symbolic-ref", "HEAD"]),
        format!("refs/heads/ck-motor-rev/{old}")
    );
}

#[test]
fn disk_guard_evicts_idle_dependency_mirrors_not_job_or_prepare_mirrors() {
    let f = Fixture::new();
    let pressure = Arc::new(AtomicBool::new(false));
    let mut config = f.config();
    config.free_space_floor_bytes = 100;
    let idle = config.state_dir().join("git-deps").join(format!(
        "{}.git",
        workspace::name("https://idle.invalid/repo")
    ));
    let flag = pressure.clone();
    let idle_probe = idle.clone();
    config.free_space_probe = Arc::new(move |_| {
        Ok(if flag.load(Ordering::SeqCst) && idle_probe.exists() {
            50
        } else {
            300
        })
    });
    let runner = Runner::open(config).unwrap();
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    let (d, bytes) = dep_bundle(&f, &f.main, &oid, 0, &[]);
    import(&runner, &stage(&f, &d, &bytes), &[d]);
    fs::create_dir_all(&idle).unwrap();
    fs::write(idle.join("owned"), "idle").unwrap();
    let preparing_url = "https://prepare.invalid/repo";
    let preparing_mirror = runner.core.trees.dependency_mirror(preparing_url);
    fs::create_dir_all(&preparing_mirror).unwrap();
    let (mut run, _) = f.run("true");
    run.git_dependencies = vec![declaration(URL, &[&oid])];
    assert!(matches!(
        runner.accept(run.clone()).unwrap(),
        Admission::Accepted(_)
    ));
    let mut prepare = prepare_for(&run);
    prepare.workspace_key = f
        .scratch
        .join("remote/worktrees/preparing")
        .to_string_lossy()
        .into();
    prepare.git_dependencies = vec![declaration(preparing_url, &[&oid])];
    let _guard = runner.admit_prepare(&prepare).unwrap().unwrap();
    pressure.store(true, Ordering::SeqCst);
    assert!(runner.ensure_disk_space().unwrap().is_none());
    assert!(!idle.exists());
    assert!(runner.core.trees.dependency_mirror(URL).exists());
    assert!(preparing_mirror.exists());
}

#[tokio::test]
async fn run_and_prepare_transfer_dependency_chunks_after_workspace_and_sibling() {
    for preparing in [false, true] {
        let f = Fixture::new();
        let runner = Runner::open(f.config()).unwrap();
        let (socket, server) = listener(&f, &runner);
        let mut stream = connect(&socket).await;
        write_frame_async(
            &mut stream,
            &Frame::Have {
                repositories: vec![],
                git_dependencies: vec![URL.into()],
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(read_next(&mut stream).await, Frame::HaveReply { git_dependencies: Some(held), .. } if held[0].commits.is_empty())
        );
        let (mut run, mut bytes) = f.run("true");
        let oid = git(&f.main, &["rev-parse", "HEAD"]);
        let (dependency, bundle) = dep_bundle(&f, &f.main, &oid, 2, &[]);
        run.git_dependencies = vec![dependency];
        bytes.push(bundle);
        if preparing {
            let mut prepare = prepare_for(&run);
            prepare.bundles = run.bundles.clone();
            prepare.git_dependencies = run.git_dependencies.clone();
            write_frame_async(&mut stream, &Frame::Prepare(prepare))
                .await
                .unwrap();
            assert!(matches!(
                read_next(&mut stream).await,
                Frame::PrepareAccepted { .. }
            ));
            chunks(&mut stream, &bytes).await;
            assert!(matches!(
                read_next(&mut stream).await,
                Frame::Prepared { .. }
            ));
        } else {
            write_frame_async(&mut stream, &Frame::Run(run))
                .await
                .unwrap();
            assert!(matches!(read_next(&mut stream).await, Frame::Accepted(_)));
            chunks(&mut stream, &bytes).await;
            loop {
                if let Frame::Terminal(terminal) = read_next(&mut stream).await {
                    assert_eq!(terminal.outcome, Outcome::Exit { code: 0 });
                    break;
                }
            }
        }
        assert_eq!(
            runner.have_dependencies(vec![URL.into()]).unwrap()[0].commits,
            vec![oid]
        );
        server.abort();
    }
}

#[test]
fn dependency_chunks_share_index_length_and_digest_validation() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let (run, bytes) = f.run("true");
    let oid = git(&f.main, &["rev-parse", "HEAD"]);
    let (d, bundle) = dep_bundle(&f, &f.main, &oid, 2, &[]);
    let mut manifests = run.bundles;
    manifests.push(d.bundle.unwrap());
    let mut duplicate = manifests.clone();
    duplicate[2].index = 1;
    assert!(Upload::new(runner.spool_dir(Uuid::now_v7()), &duplicate).is_err());
    for corrupt in [false, true] {
        let mut upload = Upload::new(runner.spool_dir(Uuid::now_v7()), &manifests).unwrap();
        for (index, bytes) in bytes.iter().enumerate() {
            upload
                .chunk(Frame::BundleChunk {
                    index: index as u32,
                    offset: 0,
                    data: BytePayload(bytes.clone()),
                })
                .unwrap();
        }
        let mut data = bundle.clone();
        if corrupt {
            data[0] ^= 1;
        } else {
            data.push(0);
        }
        assert!(upload
            .chunk(Frame::BundleChunk {
                index: 2,
                offset: 0,
                data: BytePayload(data)
            })
            .is_err());
    }
}
