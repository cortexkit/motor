use super::*;
use cortexkit_test_support::ScratchDir;
use std::sync::{mpsc, Barrier, Condvar};
use std::time::Duration;

fn trees(root: &Path) -> Trees {
    Trees {
        mirrors: root.join("mirrors"),
        state: root.join("state"),
        compacting: Arc::default(),
        mirror_locks: Mutex::new(BTreeMap::new()),
    }
}

#[test]
fn workspace_changes_list_edits_and_report_a_failed_scan_as_an_error() {
    let scratch = ScratchDir::new("motor-workspace-changes");
    let trees = trees(&scratch);
    let repo = committed_repo(&scratch, "changes");
    assert_eq!(
        trees.changes(&repo, &[], None).unwrap(),
        Vec::<String>::new()
    );
    fs::write(repo.join("source"), "edited").unwrap();
    fs::write(repo.join("new"), "untracked").unwrap();
    fs::write(repo.join(".gitignore"), "ignored/\n").unwrap();
    fs::create_dir_all(repo.join("ignored")).unwrap();
    fs::write(repo.join("ignored/out"), "build output").unwrap();
    let mut changes = trees.changes(&repo, &[], None).unwrap();
    changes.sort();
    // Writes under ignored paths are not listed.
    assert_eq!(changes, [".gitignore", "new", "source"]);
    // A path git cannot scan is a failed scan, not "no changes".
    assert!(trees.changes(&scratch.join("missing"), &[], None).is_err());
}

/// After an isolated job the workspace belongs to the job account. Git's own
/// test switch makes it see a different owner without needing root.
#[test]
fn workspace_changes_scan_a_tree_owned_by_another_account() {
    let scratch = ScratchDir::new("motor-workspace-changes-owner");
    let trees = trees(&scratch);
    let repo = committed_repo(&scratch, "owned");
    fs::create_dir_all(&trees.state).unwrap();
    fs::write(repo.join("source"), "caller edit").unwrap();
    let commit = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    let tree = trees.tree_hash(&repo).unwrap();
    fs::write(repo.join("source"), "edited by the job").unwrap();
    std::env::set_var("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
    let changes = trees.changes(&repo, &[], Some(baseline(&repo, &commit, &tree)));
    std::env::remove_var("GIT_TEST_ASSUME_DIFFERENT_OWNER");
    assert_eq!(changes.unwrap(), ["source"]);
}

fn baseline<'a>(objects: &'a Path, commit: &'a str, tree: &'a str) -> ChangeBaseline<'a> {
    ChangeBaseline {
        objects,
        caller_commit: commit,
        tree_hash: tree,
    }
}

/// An isolated job's workspace is dissociated from the repository mirror and
/// may not hold the snapshot tree. The scan must read the snapshot from the
/// mirror, so a no-op job on a dirty snapshot still reports nothing.
#[test]
fn workspace_changes_read_the_snapshot_from_the_mirror_when_the_workspace_lacks_it() {
    let scratch = ScratchDir::new("motor-workspace-changes-mirror");
    let (trees, mirror, commit, tree) = dirty_snapshot(&scratch);
    let workspace = scratch.join("workspace");
    git(
        &scratch,
        &[
            "clone",
            "-q",
            "--no-local",
            mirror.to_str().unwrap(),
            workspace.to_str().unwrap(),
        ],
    )
    .unwrap();
    fs::create_dir_all(workspace.join("ignored")).unwrap();
    for name in ["source", "untracked", "ignored/input"] {
        fs::copy(mirror.join(name), workspace.join(name)).unwrap();
    }
    fs::remove_file(workspace.join("deleted")).unwrap();
    assert!(git(&workspace, &["cat-file", "-e", &tree]).is_err());

    assert!(trees
        .changes(&workspace, &[], Some(baseline(&workspace, &commit, &tree)))
        .is_err());
    assert_eq!(
        trees
            .changes(&workspace, &[], Some(baseline(&mirror, &commit, &tree)))
            .unwrap(),
        Vec::<String>::new()
    );
}

fn dirty_snapshot(root: &Path) -> (Trees, PathBuf, String, String) {
    let trees = trees(root);
    fs::create_dir_all(&trees.state).unwrap();
    let repo = committed_repo(root, "dirty-snapshot");
    fs::write(repo.join("deleted"), "caller will delete this").unwrap();
    fs::write(repo.join("clean"), "unchanged by caller").unwrap();
    fs::write(repo.join(".gitignore"), "ignored/\n").unwrap();
    git(&repo, &["add", "."]).unwrap();
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "baseline",
        ],
    )
    .unwrap();
    let commit = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    fs::write(repo.join("source"), "caller edit").unwrap();
    fs::write(repo.join("untracked"), "caller new file").unwrap();
    fs::remove_file(repo.join("deleted")).unwrap();
    fs::create_dir_all(repo.join("ignored")).unwrap();
    fs::write(repo.join("ignored/input"), "force-added caller input").unwrap();
    git(&repo, &["add", "-f", "ignored/input"]).unwrap();
    let tree = trees.tree_hash(&repo).unwrap();
    git(&repo, &["read-tree", "HEAD"]).unwrap();
    stage_snapshot_ignored(&repo, &tree).unwrap();
    (trees, repo, commit, tree)
}

#[test]
fn workspace_changes_noop_dirty_snapshot_reports_nothing() {
    let scratch = ScratchDir::new("motor-workspace-changes-noop");
    let (trees, repo, commit, tree) = dirty_snapshot(&scratch);
    assert!(!git(&repo, &["status", "--porcelain"]).unwrap().is_empty());
    assert_eq!(
        trees
            .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
            .unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn workspace_changes_dirty_snapshot_reports_only_job_edits() {
    let scratch = ScratchDir::new("motor-workspace-changes-dirty");
    let (trees, repo, commit, tree) = dirty_snapshot(&scratch);
    fs::write(repo.join("source"), "job edit after caller edit").unwrap();
    fs::remove_file(repo.join("untracked")).unwrap();
    fs::write(repo.join("clean"), "job edit to a clean file").unwrap();
    fs::write(repo.join("new"), "job new file").unwrap();
    let mut changes = trees
        .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
        .unwrap();
    changes.sort();
    assert_eq!(changes, ["clean", "new", "source", "untracked"]);
}

#[test]
fn workspace_changes_caller_deleted_folder_is_not_a_job_change() {
    let scratch = ScratchDir::new("motor-workspace-changes-deleted-folder");
    let trees = trees(&scratch);
    fs::create_dir_all(&trees.state).unwrap();
    let repo = committed_repo(&scratch, "deleted-folder");
    fs::create_dir_all(repo.join("crate/src")).unwrap();
    fs::write(repo.join("crate/Cargo.toml"), "[package]").unwrap();
    fs::write(repo.join("crate/src/lib.rs"), "// lib").unwrap();
    git(&repo, &["add", "."]).unwrap();
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "with crate",
        ],
    )
    .unwrap();
    let commit = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    // The caller deletes the whole folder without committing, so the snapshot
    // lists each of its files as deleted and the job sees no parent directory.
    fs::remove_dir_all(repo.join("crate")).unwrap();
    let tree = trees.tree_hash(&repo).unwrap();
    git(&repo, &["read-tree", "HEAD"]).unwrap();
    stage_snapshot_ignored(&repo, &tree).unwrap();
    assert_eq!(
        trees
            .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
            .unwrap(),
        Vec::<String>::new()
    );
    // A job that brings one of those files back has changed it.
    fs::create_dir_all(repo.join("crate/src")).unwrap();
    fs::write(repo.join("crate/src/lib.rs"), "// lib").unwrap();
    assert_eq!(
        trees
            .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
            .unwrap(),
        ["crate/src/lib.rs"]
    );
}

#[test]
fn workspace_changes_clean_snapshot_keeps_status_behavior() {
    let scratch = ScratchDir::new("motor-workspace-changes-clean");
    let trees = trees(&scratch);
    let repo = committed_repo(&scratch, "clean");
    let commit = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]).unwrap();
    fs::write(repo.join("source"), "job edit").unwrap();
    fs::write(repo.join("staged"), "job staged file").unwrap();
    git(&repo, &["add", "staged"]).unwrap();
    fs::write(repo.join("new"), "job new file").unwrap();
    fs::write(repo.join(".gitignore"), "ignored/\n").unwrap();
    fs::create_dir_all(repo.join("ignored")).unwrap();
    fs::write(repo.join("ignored/output"), "job ignored output").unwrap();
    let mut changes = trees
        .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
        .unwrap();
    changes.sort();
    assert_eq!(changes, [".gitignore", "new", "source", "staged"]);
    assert_eq!(
        trees
            .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
            .unwrap(),
        trees.changes(&repo, &[], None).unwrap()
    );
}

#[test]
fn workspace_changes_detect_reverts_and_force_added_ignored_edits() {
    let scratch = ScratchDir::new("motor-workspace-changes-reverted");
    let (trees, repo, commit, tree) = dirty_snapshot(&scratch);
    git(&repo, &["checkout", "HEAD", "--", "source", "deleted"]).unwrap();
    fs::write(repo.join("ignored/input"), "job changed staged input").unwrap();
    let mut changes = trees
        .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
        .unwrap();
    changes.sort();
    assert_eq!(changes, ["deleted", "ignored/input", "source"]);
}

#[cfg(unix)]
#[test]
fn workspace_changes_compare_snapshot_modes_symlinks_and_clean_filters() {
    use std::os::unix::{fs::symlink, fs::PermissionsExt};

    let scratch = ScratchDir::new("motor-workspace-changes-modes");
    let trees = trees(&scratch);
    fs::create_dir_all(&trees.state).unwrap();
    let repo = committed_repo(&scratch, "modes");
    let commit = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    fs::write(repo.join(".gitattributes"), "filtered text eol=crlf\n").unwrap();
    fs::write(repo.join("filtered"), "caller text\r\n").unwrap();
    fs::write(repo.join("executable"), "caller executable").unwrap();
    fs::set_permissions(repo.join("executable"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("missing-target", repo.join("link")).unwrap();
    let tree = trees.tree_hash(&repo).unwrap();
    assert!(trees
        .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
        .unwrap()
        .is_empty());
    fs::set_permissions(repo.join("executable"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(repo.join("link")).unwrap();
    fs::write(repo.join("link"), "missing-target").unwrap();
    let mut changes = trees
        .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
        .unwrap();
    changes.sort();
    assert_eq!(changes, ["executable", "link"]);
}

/// Files that Git stores as they are get compared together. A file that a
/// filter, an attribute or a line ending setting converts, a link and a removed
/// path must still give the answer Git itself would give.
#[cfg(unix)]
#[test]
fn workspace_changes_compare_many_files_like_git_does() {
    use std::os::unix::fs::symlink;

    let scratch = ScratchDir::new("motor-workspace-changes-many");
    let trees = trees(&scratch);
    fs::create_dir_all(&trees.state).unwrap();
    let repo = committed_repo(&scratch, "many");
    git(&repo, &["config", "filter.upper.clean", "tr a-z A-Z"]).unwrap();
    git(&repo, &["config", "core.autocrlf", "input"]).unwrap();
    let commit = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    let write = |name: &str, content: &str| fs::write(repo.join(name), content).unwrap();
    write(
        ".gitattributes",
        "filtered filter=upper\nstamped ident\nencoded text working-tree-encoding=UTF-16LE\n",
    );
    write("filtered", "caller text\n");
    write("stamped", "$Id: expanded by a checkout $\n");
    write("encoded", "u\0t\0f\0\n\0");
    write("endings", "caller text\r\n");
    write("empty", "");
    write("without newline", "caller text");
    write("name\nwith newline", "caller text\n\n");
    fs::create_dir(repo.join("folder")).unwrap();
    write("folder/inner", "caller text\n");
    symlink("missing-target", repo.join("link")).unwrap();
    fs::remove_file(repo.join("source")).unwrap();
    let tree = trees.tree_hash(&repo).unwrap();
    let changes = || {
        let mut changes = trees
            .changes(&repo, &[], Some(baseline(&repo, &commit, &tree)))
            .unwrap();
        changes.sort();
        changes
    };
    assert_eq!(changes(), Vec::<String>::new());

    let entries: Vec<_> = snapshot_entries(&repo, &commit, &tree)
        .unwrap()
        .into_iter()
        .map(|(name, entry)| (change_path(&name), entry))
        .collect();
    let together: Vec<_> =
        scan_path::unconverted_files(&ChangeScan::trusted(&repo), &repo, &entries)
            .unwrap()
            .into_iter()
            .map(|(index, _)| entries[index].0.to_str().unwrap())
            .collect();
    assert_eq!(
        together,
        [
            ".gitattributes",
            "empty",
            "endings",
            "folder/inner",
            "name\nwith newline",
            "without newline"
        ]
    );

    // The converted form is what the snapshot holds, so this is no change.
    write("filtered", "CALLER TEXT\n");
    write("endings", "caller text\n");
    assert_eq!(changes(), Vec::<String>::new());

    write("filtered", "job text\n");
    write("stamped", "$Id: again $ and more\n");
    write("endings", "job text\r\n");
    write("empty", "\n");
    write("without newline", "caller texT");
    // The same bytes behind a link are not the snapshot's file.
    fs::rename(repo.join("folder"), scratch.join("sentinel")).unwrap();
    symlink("../sentinel", repo.join("folder")).unwrap();
    assert_eq!(
        changes(),
        [
            "empty",
            "endings",
            "filtered",
            "folder",
            "folder/inner",
            "stamped",
            "without newline"
        ]
    );
}

#[cfg(unix)]
#[test]
fn workspace_changes_omit_unchanged_large_snapshot_file() {
    use std::{
        io::Write,
        os::unix::fs::{symlink, PermissionsExt},
    };

    let scratch = ScratchDir::new("motor-workspace-changes-large");
    let trees = trees(&scratch);
    fs::create_dir_all(&trees.state).unwrap();
    let repo = committed_repo(&scratch, "large");
    git(&repo, &["config", "core.bigFileThreshold", "1"]).unwrap();
    let path = repo.join("large-input");
    let size = 64 * 1024 * 1024 + 1;
    fs::File::create(&path).unwrap().set_len(size).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let commit = git(&repo, &["rev-parse", "HEAD"]).unwrap();
    let tree = trees.tree_hash(&repo).unwrap();
    let scan = || trees.changes(&repo, &[], Some(baseline(&repo, &commit, &tree)));

    assert!(
        scan().unwrap().is_empty(),
        "unchanged large input was reported"
    );

    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(scan().unwrap(), ["large-input"]);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    let saved = scratch.join("large-input");
    fs::rename(&path, &saved).unwrap();
    symlink(&saved, &path).unwrap();
    assert_eq!(scan().unwrap(), ["large-input"]);
    fs::remove_file(&path).unwrap();
    fs::rename(saved, &path).unwrap();

    let file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.set_len(size - 1).unwrap();
    (&file).write_all(b"x").unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), size);
    assert_eq!(scan().unwrap(), ["large-input"]);
}

#[cfg(unix)]
#[test]
fn workspace_changes_confine_snapshot_symlink_leaf_parents() {
    use std::os::unix::fs::symlink;

    let scratch = ScratchDir::new("motor-workspace-changes-link-parent");
    let repo = committed_repo(&scratch, "link-parent");
    fs::create_dir(repo.join("src")).unwrap();
    symlink("missing-target", repo.join("src/link")).unwrap();
    let mut hash = git_command(&repo);
    hash.args(["hash-object", "--stdin"]);
    let output = git_input(hash, b"missing-target").unwrap();
    assert!(output.status.success());
    let entries = [(
        PathBuf::from("src/link"),
        SnapshotEntry {
            mode: "120000".into(),
            blob: String::from_utf8(output.stdout).unwrap().trim().into(),
        },
    )];
    let scan =
        || scan_path::matches_snapshots(&ChangeScan::trusted(&repo), &repo, &entries).unwrap()[0];
    assert!(scan());
    fs::rename(repo.join("src"), scratch.join("sentinel")).unwrap();
    symlink("../sentinel", repo.join("src")).unwrap();
    assert!(!scan());
    fs::remove_dir_all(scratch.join("sentinel")).unwrap();
    assert!(!scan());
}

/// A repository with one committed file, `source`.
fn committed_repo(root: &Path, name: &str) -> PathBuf {
    let repo = root.join(name);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet"]).unwrap();
    fs::write(repo.join("source"), name).unwrap();
    git(&repo, &["add", "source"]).unwrap();
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "initial",
        ],
    )
    .unwrap();
    repo
}

fn bundle(root: &Path, name: &str) -> (PathBuf, BundleManifest, String) {
    let repo = root.join(name);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet"]).unwrap();
    fs::write(repo.join("source"), name).unwrap();
    git(&repo, &["add", "source"]).unwrap();
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "initial",
        ],
    )
    .unwrap();
    let commit = git(&repo, &["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_owned();
    git(
        &repo,
        &["update-ref", "refs/ck-motor/test-snapshot", &commit],
    )
    .unwrap();
    let directory = root.join(format!("{name}-upload"));
    fs::create_dir_all(&directory).unwrap();
    let spool = directory.join("0");
    git(
        &repo,
        &[
            "bundle",
            "create",
            spool.to_str().unwrap(),
            "refs/ck-motor/test-snapshot",
        ],
    )
    .unwrap();
    let bytes = fs::read(spool).unwrap();
    let manifest = BundleManifest {
        index: 0,
        repository: repo.to_str().unwrap().to_owned(),
        length: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(&bytes)),
    };
    (directory, manifest, commit)
}

#[test]
fn concurrent_fetches_into_one_mirror_all_succeed_under_its_lock() {
    const N: usize = 8;
    let scratch = ScratchDir::new("mirror-fetches");
    let trees = Arc::new(trees(&scratch));
    let (directory, manifest, commit) = bundle(&scratch, "repository");
    let mirror = trees.mirror(&manifest.repository);
    let mirror_lock = trees.mirror_lock(&mirror);
    let start = Arc::new(Barrier::new(N));
    let results = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..N)
            .map(|_| {
                let trees = trees.clone();
                let start = start.clone();
                let lock = mirror_lock.clone();
                let directory = directory.clone();
                let manifest = manifest.clone();
                let commit = commit.clone();
                scope.spawn(move || {
                    start.wait();
                    trees.fetch_with(
                        &directory,
                        std::slice::from_ref(&manifest),
                        (&manifest.repository, &commit, "", &[]),
                        |_| {
                            // Check exclusion at the real Git-fetch boundary. This
                            // makes dropping the guard fail without depending on
                            // Git losing a scheduling race during the test.
                            if lock.try_lock().is_ok() {
                                Err(io::Error::other("fetch entered without its mirror lock"))
                            } else {
                                Ok(())
                            }
                        },
                    )
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(results.len(), N);
    for result in results {
        result.unwrap();
    }
    git(
        &mirror,
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
    )
    .unwrap();
}

#[test]
fn different_repository_fetches_make_progress_in_parallel() {
    let scratch = ScratchDir::new("parallel-mirrors");
    let trees = Arc::new(trees(&scratch));
    let first = bundle(&scratch, "first");
    let second = bundle(&scratch, "second");
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let (entered, ready) = mpsc::channel();
    let (both_entered, results) = std::thread::scope(|scope| {
        let workers: Vec<_> = [first, second]
            .into_iter()
            .map(|(directory, manifest, commit)| {
                let trees = trees.clone();
                let release = release.clone();
                let entered = entered.clone();
                scope.spawn(move || {
                    trees.fetch_with(
                        &directory,
                        std::slice::from_ref(&manifest),
                        (&manifest.repository, &commit, "", &[]),
                        |mirror| {
                            entered.send(mirror.to_path_buf()).unwrap();
                            let (lock, wake) = &*release;
                            let (released, _) = wake
                                .wait_timeout_while(
                                    lock.lock().unwrap(),
                                    Duration::from_secs(10),
                                    |released| !*released,
                                )
                                .unwrap();
                            if *released {
                                Ok(())
                            } else {
                                Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "parallel mirror fetch gate was not released",
                                ))
                            }
                        },
                    )
                })
            })
            .collect();
        // Both critical sections must be entered before either is released.
        // A global fetch lock would leave the second repository waiting here.
        let first_ready = ready.recv_timeout(Duration::from_secs(5));
        let second_ready = ready.recv_timeout(Duration::from_secs(5));
        let both = match (first_ready, second_ready) {
            (Ok(first), Ok(second)) => first != second,
            _ => false,
        };
        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let results = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        (both, results)
    });
    assert!(both_entered, "unrelated repositories blocked one another");
    for result in results {
        result.unwrap();
    }
}
#[test]
fn client_bundle_headers_cannot_supply_colon_or_glob_refspecs() {
    for glob in [false, true] {
        let scratch = ScratchDir::new("bundle-refspecs");
        let trees = trees(&scratch);
        let (directory, manifest, commit) = bundle(&scratch, "repository");
        let path = directory.join("0");
        let bytes = fs::read(&path).unwrap();
        let header_end = bytes.windows(2).position(|bytes| bytes == b"\n\n").unwrap() + 2;
        let version_end = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        let injected = if glob {
            "refs/ck-motor/*".into()
        } else {
            format!("refs/ck-motor/payload:refs/replace/{commit}")
        };
        let mut edited = bytes[..version_end].to_vec();
        edited.extend_from_slice(
            format!("{commit} refs/ck-motor/payload\n{commit} {injected}\n\n").as_bytes(),
        );
        edited.extend_from_slice(&bytes[header_end..]);
        fs::write(&path, edited).unwrap();
        let heads = git(&scratch, &["bundle", "list-heads", path.to_str().unwrap()]).unwrap();
        assert!(heads.contains(&injected));
        let error = trees
            .fetch(
                &directory,
                std::slice::from_ref(&manifest),
                &manifest.repository,
                &commit,
                &commit,
                &[],
            )
            .unwrap_err();
        assert!(error.to_string().contains("invalid bundle refs"), "{error}");
        assert!(git(
            &trees.mirror(&manifest.repository),
            &["for-each-ref", "--format=%(refname)"]
        )
        .unwrap()
        .is_empty());
    }
}

#[test]
fn git_reads_and_transfer_commands_ignore_replacement_objects() {
    let scratch = ScratchDir::new("git-replacements");
    let (_, manifest, original) = bundle(&scratch, "repository");
    let repo = Path::new(&manifest.repository);
    let original_tree = git(repo, &["rev-parse", &format!("{original}^{{tree}}")]).unwrap();
    fs::write(repo.join("source"), "replacement").unwrap();
    git(repo, &["add", "source"]).unwrap();
    git(
        repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "replacement",
        ],
    )
    .unwrap();
    let replacement = git(repo, &["rev-parse", "HEAD"]).unwrap();
    let replacement_tree = git(repo, &["rev-parse", "HEAD^{tree}"]).unwrap();
    assert_ne!(original_tree, replacement_tree);
    git(
        repo,
        &[
            "update-ref",
            &format!("refs/replace/{original}"),
            &replacement,
        ],
    )
    .unwrap();
    let control = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", &format!("{original}^{{tree}}")])
        .env_remove("GIT_NO_REPLACE_OBJECTS")
        .output()
        .unwrap();
    assert!(control.status.success());
    assert_eq!(
        String::from_utf8(control.stdout).unwrap().trim(),
        replacement_tree
    );
    assert_eq!(
        git(repo, &["rev-parse", &format!("{original}^{{tree}}")]).unwrap(),
        original_tree
    );
    // Exercise the transfer's actual command wrapper. Without replacement
    // suppression Git would see these two trees as identical and exit zero.
    assert!(
        super::transfer::fetch(repo, &["diff", "--exit-code", &original, &replacement]).is_err()
    );
}
