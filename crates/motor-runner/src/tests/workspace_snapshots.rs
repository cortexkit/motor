use super::*;

const INPUTS: [&str; 3] = ["inputs/a space.tgz", "inputs/b*.tgz", "inputs/c\nline.tgz"];

fn ignored_inputs(path: &Path) {
    force_add_inputs(path, &INPUTS);
}

fn force_add_inputs(path: &Path, names: &[&str]) {
    for &name in names {
        let file = path.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, name).unwrap();
        git(path, &["--literal-pathspecs", "add", "-f", "--", name]);
    }
}

#[test]
fn tree_hash_includes_force_added_ignored_inputs_from_the_real_index() {
    let f = Fixture::new();
    fs::write(f.main.join(".gitignore"), "inputs/\n").unwrap();
    let (_, head_tree) = commit(&f.main, "first\n");
    ignored_inputs(&f.main);
    let expected = git(&f.main, &["write-tree"]);
    assert_ne!(expected, head_tree);
    // This untracked file must not be selected by the staged wildcard name.
    fs::write(f.main.join("inputs/b-other.tgz"), "not staged").unwrap();
    fs::write(f.main.join("inputs/deleted.tgz"), "deleted").unwrap();
    git(&f.main, &["add", "-f", "inputs/deleted.tgz"]);
    fs::remove_file(f.main.join("inputs/deleted.tgz")).unwrap();
    let runner = Runner::open(f.config()).unwrap();
    assert_eq!(runner.core.trees.tree_hash(&f.main).unwrap(), expected);
}

/// Git warns about each of these files. Both the warnings and the names must be
/// larger than a pipe holds (64 KiB), or nobody has to wait for anybody.
#[test]
fn tree_hash_reads_more_git_warnings_than_a_pipe_holds() {
    let f = Fixture::new();
    fs::write(f.main.join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
    commit(&f.main, "first\n");
    let packages = f.main.join("packages").join("p".repeat(100));
    fs::create_dir_all(&packages).unwrap();
    for n in 0..2000 {
        fs::write(packages.join(format!("{n}.d.ts")), "export {};\r\n").unwrap();
    }
    let runner = Runner::open(f.config()).unwrap();
    let hash = runner.core.trees.tree_hash(&f.main).unwrap();
    git(&f.main, &["add", "-A"]);
    assert_eq!(hash, git(&f.main, &["write-tree"]));
}

#[test]
fn staged_target_paths_never_enter_the_tree_hash() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    for ignore in ["", "target/\n"] {
        fs::write(f.main.join(".gitignore"), ignore).unwrap();
        let (_, head_tree) = commit(&f.main, "first\n");
        fs::create_dir_all(f.main.join("target")).unwrap();
        fs::write(f.main.join("target/staged-artifact"), "runner owned").unwrap();
        git(&f.main, &["add", "-f", "target/staged-artifact"]);
        assert_ne!(git(&f.main, &["write-tree"]), head_tree);
        assert_eq!(runner.core.trees.tree_hash(&f.main).unwrap(), head_tree);
        git(&f.main, &["reset", "HEAD", "--", "target/staged-artifact"]);
        fs::remove_dir_all(f.main.join("target")).unwrap();
    }
}

#[test]
fn committed_top_level_target_is_excluded_but_nested_target_is_captured() {
    let f = Fixture::new();
    fs::create_dir_all(f.main.join("target")).unwrap();
    fs::create_dir_all(f.main.join("src/target")).unwrap();
    fs::write(f.main.join("target/committed"), "build output").unwrap();
    let (_, head_tree) = commit(&f.main, "first\n");
    git(&f.main, &["rm", "--cached", "target/committed"]);
    let expected = git(&f.main, &["write-tree"]);
    fs::write(f.main.join("target/committed"), "changed output").unwrap();
    fs::write(f.main.join("target/untracked"), "untracked output").unwrap();
    let runner = Runner::open(f.config()).unwrap();
    assert_ne!(expected, head_tree);
    assert_eq!(runner.core.trees.tree_hash(&f.main).unwrap(), expected);
    fs::write(f.main.join("src/target/input"), "source input").unwrap();
    git(&f.main, &["add", "src/target/input"]);
    let nested = git(&f.main, &["write-tree"]);
    assert_ne!(nested, expected);
    assert_eq!(runner.core.trees.tree_hash(&f.main).unwrap(), nested);
}

#[tokio::test]
async fn mismatch_refusal_names_computed_tree_and_bounded_differing_paths() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    for n in 0..7 {
        let name = format!("different-{n}-secret-mismatch-value");
        fs::write(f.main.join(&name), "different").unwrap();
    }
    let (_, expected) = commit(&f.main, "first\n");
    for n in 0..7 {
        git(
            &f.main,
            &["rm", &format!("different-{n}-secret-mismatch-value")],
        );
    }
    commit(&f.main, "second\n");
    let (mut request, bytes) = f.run("touch marker");
    let computed = request.tree_hash.clone();
    request.tree_hash = expected;
    request
        .env
        .insert("LANG".into(), "secret-mismatch-value".into());
    f.submit(&runner, &request, &bytes);
    let record = terminal(&runner, request.job_id).await;
    assert_eq!(
        record.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::TreeHashMismatch
        }
    );
    let detail = record.refusal_detail().expect("missing mismatch detail");
    assert!(detail.contains(&computed), "{detail}");
    assert!(detail.contains("different-0"), "{detail}");
    assert!(detail.contains("different-4"), "{detail}");
    assert!(!detail.contains("different-5"), "{detail}");
    assert!(detail.contains("3 more"), "{detail}");
    assert!(detail.contains("runner environment"), "{detail}");
    assert!(!detail.contains("secret-mismatch-value"), "{detail}");
    assert!(detail.len() <= REFUSAL_DETAIL_MAX_BYTES);
    assert!(!Path::new(&f.key).join("marker").exists());
}

#[test]
fn mismatch_detail_redacts_whole_paths_before_truncation() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let computed = git(&f.main, &["rev-parse", "HEAD^{tree}"]);
    let secret = format!("{}\nprivate", "secret-".repeat(20));
    let prefix = "p".repeat(80);
    for n in 0..7 {
        let name = format!("{n}-{prefix}-{secret}");
        fs::write(f.main.join(&name), "different").unwrap();
        git(&f.main, &["add", &name]);
    }
    let expected = git(&f.main, &["write-tree"]);
    let error = Trees::tree_hash_mismatch(&f.main, &expected, &computed);
    let bounded = runner.safe_refusal_detail(&error, []);
    assert_eq!(bounded.len(), REFUSAL_DETAIL_MAX_BYTES);
    assert!(bounded.contains("2 more"), "{bounded}");
    let detail = runner.safe_refusal_detail(&error, [secret]);
    assert!(detail.contains(&computed), "{detail}");
    assert!(detail.contains("2 more"), "{detail}");
    assert!(detail.contains("runner environment"), "{detail}");
    assert!(!detail.contains("secret-"), "{detail}");
    assert!(!detail.contains("private"), "{detail}");
    assert!(!detail.contains(&format!("5-{prefix}")), "{detail}");
    assert!(detail.len() <= REFUSAL_DETAIL_MAX_BYTES);
}

fn sync_stages_ignored_snapshot_inputs(reuse: bool, ignore: &str, inputs: &[&str]) {
    let f = Fixture::new();
    fs::write(f.main.join(".gitignore"), ignore).unwrap();
    let (head, head_tree) = commit(&f.main, "first\n");
    force_add_inputs(&f.main, inputs);
    let tree = git(&f.main, &["write-tree"]);
    let snapshot = git(
        &f.main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-m",
            "snapshot",
        ],
    );
    let runner = Runner::open(f.config()).unwrap();
    let trees = &runner.core.trees;
    let mirror = trees.ensure_mirror(&f.root).unwrap();
    git(&mirror, &["fetch", text(&f.main), &snapshot]);
    let path = Path::new(&f.key);
    if reuse {
        trees
            .sync_workspace(
                &f.root,
                crate::caller_path::host(path),
                &head,
                &head_tree,
                &head,
            )
            .unwrap();
    }
    trees
        .sync_workspace(
            &f.root,
            crate::caller_path::host(path),
            &snapshot,
            &tree,
            &head,
        )
        .unwrap();
    assert_eq!(git(path, &["rev-parse", "HEAD"]), head);
    let staged = git(path, &["diff", "--cached", "--name-only", "-z"]);
    let names: Vec<_> = staged.split('\0').filter(|name| !name.is_empty()).collect();
    assert_eq!(names, inputs);
    for &name in inputs {
        assert_eq!(fs::read_to_string(path.join(name)).unwrap(), name);
    }
    assert_eq!(trees.tree_hash(path).unwrap(), tree);
    // A later run must retain staged inputs even when no checkout is needed.
    trees
        .sync_workspace(
            &f.root,
            crate::caller_path::host(path),
            &snapshot,
            &tree,
            &head,
        )
        .unwrap();
    assert_eq!(
        git(path, &["diff", "--cached", "--name-only", "-z"]),
        staged
    );
}

#[test]
fn sync_workspace_stages_ignored_snapshot_inputs_on_fresh_clone() {
    sync_stages_ignored_snapshot_inputs(false, "inputs/\n", &INPUTS);
}

#[test]
fn sync_workspace_stages_ignored_snapshot_inputs_on_reuse() {
    sync_stages_ignored_snapshot_inputs(true, "inputs/\n", &INPUTS);
}

#[test]
fn sync_workspace_stages_ignored_snapshot_names_with_leading_colon() {
    sync_stages_ignored_snapshot_inputs(false, ":ignored*\n", &[":ignored [data]"]);
}

#[tokio::test]
async fn staged_renames_preserve_destination_paths_and_finish_ownership() {
    let f = Fixture::new();
    for source in ["ascii-file.rs", "abé-file.rs", "é", "a"] {
        fs::write(f.main.join(source), "rename content\n").unwrap();
    }
    git(&f.main, &["add", "."]);
    git(
        &f.main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "rename sources",
        ],
    );
    let config = f.config();
    let runner = Runner::open(config).unwrap();
    let (request, bytes) = f.run("git mv ascii-file.rs ascii-dest.rs; git mv abé-file.rs unicode-dest.rs; git mv é short-unicode.rs; git mv a short-ascii.rs");
    f.submit(&runner, &request, &bytes);
    let result = terminal(&runner, request.job_id).await;
    assert_eq!(result.outcome, Outcome::Exit { code: 0 });
    let mut changes = result.workspace_changes.unwrap();
    changes.sort();
    assert_eq!(
        changes,
        [
            "ascii-dest.rs",
            "short-ascii.rs",
            "short-unicode.rs",
            "unicode-dest.rs"
        ]
    );
    let inner = runner.core.inner.lock().unwrap();
    assert!(!inner.finalizing.contains(&request.job_id));
    assert!(!Runner::occupied(&inner, &request.workspace_key));
}

async fn job_created_git_metadata_is_reset(directory: &str, create_git: &str) {
    let f = Fixture::new();
    fs::write(
        f.main.join(".gitignore"),
        "target/\n.cache/\nred-scratch/cache/\n",
    )
    .unwrap();
    commit(&f.main, "first\n");
    fs::create_dir_all(f.main.join(directory)).unwrap();
    fs::write(f.main.join(directory).join("source"), "snapshot input\n").unwrap();
    let config = f.config();
    let runner = Runner::open(config).unwrap();
    let (first, bytes) = f.run_worktree(&format!(
        "mkdir -p target .cache red-scratch/cache && \
         printf warm > target/reuse && printf warm > .cache/reuse && \
         printf warm > red-scratch/cache/reuse && {create_git}"
    ));
    f.submit(&runner, &first, &bytes);
    let result = terminal(&runner, first.job_id).await;
    assert_eq!(result.outcome, Outcome::Exit { code: 0 }, "{result:?}");
    let workspace = Path::new(&f.key);
    assert!(fs::symlink_metadata(workspace.join(directory).join(".git")).is_ok());
    assert!(!f.main.join(directory).join(".git").exists());

    // Reuse the exact snapshot: only the previous job's workspace has changed.
    let mut next = first.clone();
    next.job_id = Uuid::now_v7();
    next.command = format!("cat {directory}/source > ran-second");
    f.submit(&runner, &next, &bytes);
    let result = terminal(&runner, next.job_id).await;
    assert_eq!(result.outcome, Outcome::Exit { code: 0 }, "{result:?}");
    assert_eq!(
        fs::read_to_string(workspace.join("ran-second")).unwrap(),
        "snapshot input\n"
    );
    assert!(fs::symlink_metadata(workspace.join(directory).join(".git")).is_err());
    // Of what the first job left, only the build folder stays.
    assert_eq!(
        fs::read_to_string(workspace.join("target/reuse")).unwrap(),
        "warm"
    );
    for cache in [".cache", "red-scratch/cache"] {
        assert!(!workspace.join(cache).exists(), "{cache}");
    }
}

#[tokio::test]
async fn job_created_nested_repository_does_not_poison_next_snapshot() {
    job_created_git_metadata_is_reset("red-scratch", "git init -q red-scratch").await;
}

#[tokio::test]
async fn job_created_git_file_does_not_poison_next_snapshot() {
    job_created_git_metadata_is_reset(
        "red-scratch",
        "git init -q --separate-git-dir=\"$PWD/target/nested-git\" red-scratch",
    )
    .await;
}

#[tokio::test]
async fn job_created_git_symlink_does_not_poison_next_snapshot() {
    job_created_git_metadata_is_reset(
        "red-scratch",
        "git init -q target/nested-git && ln -s ../target/nested-git/.git red-scratch/.git",
    )
    .await;
}

#[tokio::test]
async fn job_created_deep_repository_does_not_poison_next_snapshot() {
    job_created_git_metadata_is_reset("red-scratch/two/deep", "git init -q red-scratch/two/deep")
        .await;
}

/// A job's Git history is packed once per commit it is based on, not once per
/// job: `git repack` goes through the whole history of the checkout.
#[test]
fn a_checkout_that_owns_its_history_is_repacked_only_for_a_new_commit() {
    let f = Fixture::new();
    let (head, head_tree) = commit(&f.main, "base\n");
    fs::write(f.main.join("edited"), "edited\n").unwrap();
    git(&f.main, &["add", "edited"]);
    let edited_tree = git(&f.main, &["write-tree"]);
    let edited = git(
        &f.main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            &edited_tree,
            "-p",
            &head,
            "-m",
            "edited",
        ],
    );
    git(&f.main, &["reset", "--hard"]);
    let (next, next_tree) = commit(&f.main, "second\n");
    let runner = Runner::open(f.config()).unwrap();
    let trees = &runner.core.trees;
    let mirror = trees.ensure_mirror(&f.root).unwrap();
    git(&mirror, &["fetch", text(&f.main), &edited, &next]);
    let path = Path::new(&f.key);
    let work = crate::test_cleanup::CheckoutWorkCapture::begin(path);
    let prepare = |commit: &str, tree: &str, caller: &str| {
        trees
            .sync_workspace(
                &f.root,
                crate::caller_path::host(path),
                commit,
                tree,
                caller,
            )
            .unwrap();
        assert_eq!(trees.tree_hash(path).unwrap(), tree);
        workspace::dissociate_checkout(path).unwrap();
        // The job must find all of it without the mirror.
        assert!(!path.join(".git/objects/info/alternates").exists());
        assert_eq!(git(path, &["rev-parse", "HEAD"]), caller);
        git(path, &["ls-tree", "-r", tree]);
        git(path, &["fsck", "--no-progress", "--no-dangling"]);
        work.events()
            .iter()
            .filter(|event| **event == "repack")
            .count()
    };
    assert_eq!(prepare(&head, &head_tree, &head), 1);
    // The same snapshot, then an uncommitted edit, then back again.
    assert_eq!(prepare(&head, &head_tree, &head), 1);
    assert_eq!(prepare(&edited, &edited_tree, &head), 1);
    assert_eq!(fs::read_to_string(path.join("edited")).unwrap(), "edited\n");
    assert_eq!(prepare(&head, &head_tree, &head), 1);
    assert_eq!(prepare(&next, &next_tree, &next), 2);
}

/// A second build of a commit has to see what the first one saw: the snapshot
/// and the build folder, but nothing else that a job left there.
#[test]
fn a_reused_checkout_holds_only_the_snapshot_and_the_build_folder() {
    let f = Fixture::new();
    let identity = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
    let commit = |args: &[&str]| git(&f.main, &[&identity[..], args].concat());
    fs::create_dir_all(f.main.join("src/deep")).unwrap();
    fs::create_dir(f.main.join("sub")).unwrap();
    fs::write(f.main.join("src/deep/input"), "input\n").unwrap();
    fs::write(f.main.join(".gitignore"), "*.log\n").unwrap();
    git(&f.main, &["add", "."]);
    let old = git(&f.main, &["rev-parse", "HEAD"]);
    let submodule = format!("160000,{old},sub");
    git(
        &f.main,
        &["update-index", "--add", "--cacheinfo", &submodule],
    );
    commit(&["commit", "-qm", "base"]);
    let head = git(&f.main, &["rev-parse", "HEAD"]);
    // Two files the caller hasn't committed. One is ignored but was staged.
    fs::write(f.main.join("new"), "new\n").unwrap();
    fs::write(f.main.join("staged.log"), "staged\n").unwrap();
    git(&f.main, &["add", "-f", "new", "staged.log"]);
    let tree = git(&f.main, &["write-tree"]);
    let snapshot = commit(&["commit-tree", &tree, "-p", &head, "-m", "snapshot"]);
    let moved = commit(&[
        "commit-tree",
        &format!("{head}^{{tree}}"),
        "-p",
        &head,
        "-m",
        "moved",
    ]);

    let runner = Runner::open(f.config()).unwrap();
    let trees = &runner.core.trees;
    let mirror = trees.ensure_mirror(&f.root).unwrap();
    git(&mirror, &["fetch", text(&f.main), &snapshot, &moved]);
    let prepare = |path: &Path, caller: &str| {
        let path = crate::caller_path::host(path);
        trees
            .sync_workspace(&f.root, path, &snapshot, &tree, caller)
            .unwrap();
        assert_eq!(trees.tree_hash(path.as_path()).unwrap(), tree);
    };
    let leftovers = [
        "generated.log",
        "hidden/.gitignore",
        "hidden/main.rs",
        "src/deep/.git/HEAD",
        "sub/file",
    ];
    let first = Path::new(&f.key).to_path_buf();
    let copy = f.scratch.join("copy");
    prepare(&first, &head);
    for (case, path, caller) in [
        ("the checkout borrows the mirror's history", &first, &head),
        ("the checkout owns its history", &first, &head),
        ("only the caller's commit changed", &first, &moved),
        ("the checkout came from another path", &copy, &moved),
    ] {
        if case.contains("owns") {
            workspace::dissociate_checkout(path).unwrap();
        }
        if path == &copy {
            fs::rename(&first, &copy).unwrap();
        }
        git(path, &["init", "-q", "src/deep"]);
        fs::create_dir_all(path.join("hidden")).unwrap();
        fs::create_dir_all(path.join("target/debug")).unwrap();
        for name in leftovers.iter().chain(&["target/debug/built"]) {
            fs::write(path.join(name), "*\n").unwrap();
        }
        // What makes this hard to notice: the checkout looks unchanged.
        assert_eq!(trees.tree_hash(path).unwrap(), tree, "{case}");
        prepare(path, caller);
        for name in leftovers {
            assert!(!path.join(name).exists(), "{case}: {name}");
        }
        for name in ["new", "staged.log", "src/deep/input", "target/debug/built"] {
            assert!(path.join(name).is_file(), "{case}: {name}");
        }
        assert!(path.join("sub").is_dir(), "{case}");
        assert_eq!(git(path, &["rev-parse", "HEAD"]), *caller, "{case}");
        let left = fs::read_dir(&trees.state)
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with("index-")
            })
            .count();
        assert_eq!(left, 0, "{case}");
    }
}
