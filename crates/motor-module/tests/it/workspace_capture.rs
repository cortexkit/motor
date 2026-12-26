use super::recovery::{Cut, Fixture};
use crate::snapshot;
use motor_protocol::Uuid;
use std::{fs, path::Path};

fn validate(key: &Path, root: &Path, cwd: &Path) -> Result<(), String> {
    snapshot::validate(
        key.to_str().unwrap(),
        root.to_str().unwrap(),
        cwd.to_str().unwrap(),
    )
    .map_err(|e| e.to_string())
}

#[tokio::test]
async fn main_and_linked_workspaces_are_admitted_by_repository_identity() {
    let f = Fixture::new(Cut::None, 28).await;
    assert_eq!(validate(&f.main, &f.main, &f.main), Ok(()));
    assert_eq!(validate(&f.key, &f.main, &f.key), Ok(()));
    let outside = f.main.parent().unwrap().join("release-train");
    snapshot::git(
        &f.main,
        &["worktree", "add", "--detach", outside.to_str().unwrap()],
    )
    .unwrap();
    assert_eq!(validate(&outside, &f.main, &outside), Ok(()));
    assert_eq!(
        validate(&f.main, &f.sibling, &f.main).unwrap_err(),
        "not a linked worktree of the stated repository"
    );
    assert_eq!(
        validate(&outside, &f.sibling, &outside).unwrap_err(),
        "not a linked worktree of the stated repository"
    );
    assert_eq!(
        validate(&f.main, &f.main, &f.sibling).unwrap_err(),
        "cwd is outside workspace key"
    );
}

#[tokio::test]
async fn head_run_sends_head_kind_without_remapping_paths() {
    use super::recovery::{collect, terminal};
    use motor_protocol::*;
    let f = Fixture::new(Cut::None, 28).await;
    assert_eq!(
        snapshot::workspace_kind(&f.config, f.key.to_str().unwrap()).unwrap(),
        WorkspaceKind::Task
    );
    let motor = f.motor();
    let mut request = f.request("cat source");
    request.workspace_key = f.main.to_str().unwrap().into();
    request.cwd = request.workspace_key.clone();
    let records = collect(motor.run(request.clone()).unwrap()).await;
    assert_eq!(terminal(&records).outcome, Outcome::Exit { code: 0 });
    let frames = f.proxy.frames.lock().unwrap();
    assert!(frames.iter().any(|frame| matches!(frame, Frame::Run(r) if r.workspace_kind == Some(WorkspaceKind::Head) && r.workspace_key == request.workspace_key && r.cwd == request.cwd)));
}

async fn wait_for_snapshot_before_transfer(f: &Fixture) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        f.proxy.cut_seen.notified(),
    )
    .await
    .expect("the job must capture its tree before connecting to the runner");
    assert!(f.proxy.frames.lock().unwrap().is_empty());
}

#[tokio::test]
async fn removed_linked_worktrees_still_deliver_captured_main_and_sibling() {
    use super::recovery::{collect, terminal};
    use motor_protocol::{Outcome, StreamRecord, WorkspaceKind};

    let f = Fixture::new(Cut::HoldConnect, 28).await;
    let sibling = f.sibling.with_file_name("linked-commons");
    snapshot::git(
        &f.sibling,
        &["worktree", "add", "--detach", sibling.to_str().unwrap()],
    )
    .unwrap();
    fs::write(f.key.join("source"), "captured main edit\n").unwrap();
    fs::write(sibling.join("source"), "captured sibling edit\n").unwrap();
    let mut request = f.request("cat source ../../source/linked-commons/source");
    request.siblings = vec![sibling.to_str().unwrap().into()];
    let motor = f.motor();
    let stream = motor.run(request).unwrap();
    wait_for_snapshot_before_transfer(&f).await;

    fs::write(f.key.join("source"), "edit after capture\n").unwrap();
    for (repo, checkout) in [(&f.main, &f.key), (&f.sibling, &sibling)] {
        snapshot::git(
            repo,
            &["worktree", "remove", "--force", checkout.to_str().unwrap()],
        )
        .unwrap();
        assert!(!checkout.exists());
    }
    f.proxy.connect_release.notify_one();

    let records = collect(stream).await;
    let terminal = terminal(&records);
    assert_eq!(terminal.outcome, Outcome::Exit { code: 0 }, "{terminal:?}");
    let output: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            StreamRecord::Output(output) => Some(output.bytes.0.as_slice()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect();
    assert_eq!(output, b"captured main edit\ncaptured sibling edit\n");
    assert_eq!(f.recorded_run().workspace_kind, Some(WorkspaceKind::Task));
}

#[tokio::test]
async fn the_checkout_is_free_as_soon_as_progress_says_the_files_are_copied() {
    use super::recovery::{collect, terminal};
    use motor_protocol::{Outcome, StreamRecord};
    use std::time::Duration;

    // Holds ck-motor's connection, so the job waits for its server throughout.
    let f = Fixture::new(Cut::HoldConnect, 28).await;
    let sibling = f.sibling.with_file_name("linked-commons");
    snapshot::git(
        &f.sibling,
        &["worktree", "add", "--detach", sibling.to_str().unwrap()],
    )
    .unwrap();
    fs::write(f.key.join("source"), "submitted main\n").unwrap();
    fs::write(sibling.join("source"), "submitted sibling\n").unwrap();
    let mut request = f
        .request("cat source ../../source/linked-commons/source")
        .with_progress(true);
    request.siblings = vec![sibling.to_str().unwrap().into()];
    let motor = f.motor();
    let mut stream = motor.run(request).unwrap();
    // The record is the only signal used here. Any time spent waiting for
    // something else would hide a record that comes too early.
    tokio::time::timeout(Duration::from_secs(20), async {
        while !matches!(stream.records.recv().await.unwrap().unwrap(),
            StreamRecord::Progress(p) if p.inputs_captured_at_ms().is_some())
        {}
    })
    .await
    .expect("no progress record said that the files are copied");
    fs::write(sibling.join("source"), "edited sibling\n").unwrap();
    fs::write(f.key.join("source"), "edited main\n").unwrap();
    snapshot::git(
        &f.main,
        &["worktree", "remove", "--force", f.key.to_str().unwrap()],
    )
    .unwrap();
    assert!(!f.key.exists());
    assert!(
        f.proxy.frames.lock().unwrap().is_empty(),
        "the job must still be waiting for its server"
    );
    f.proxy.connect_release.notify_one();

    let records = collect(stream).await;
    let terminal = terminal(&records);
    assert_eq!(terminal.outcome, Outcome::Exit { code: 0 }, "{terminal:?}");
    let output: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            StreamRecord::Output(output) => Some(output.bytes.0.as_slice()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect();
    assert_eq!(output, b"submitted main\nsubmitted sibling\n");
}

#[tokio::test]
async fn deleted_repository_reports_why_the_snapshot_cannot_be_sent() {
    use crate::hosted::{
        boat_tests::{committed_repo, records},
        tests::harness::{Behavior, Harness, NoSsh},
    };
    use crate::hosted_salt::tests::motor as test_motor;
    use motor_protocol::{Outcome, RefusalReason};
    use std::{
        sync::{atomic::AtomicUsize, Arc},
        time::Duration,
    };

    let h = Harness::new(Behavior::Normal).await;
    h.lease_reply_gate.send_replace(false);
    let (scratch, repo) = committed_repo();
    let motor = test_motor(
        h.config(),
        &scratch.0.join("state"),
        Arc::new(NoSsh(AtomicUsize::new(0))),
    )
    .unwrap();
    let stream = motor.run(Harness::request(&repo)).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !h.timeline.snapshot().contains("lease reply ready") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the job must request a lease after capturing the checkout");
    fs::remove_dir_all(&repo).unwrap();
    h.lease_reply_gate.send_replace(true);

    let (_, terminal) = records(stream).await;
    assert_eq!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::SnapshotFailed
        }
    );
    let detail = terminal.refusal_detail.unwrap();
    assert!(
        detail.starts_with("hosted_request_rejected: the repository for checkout "),
        "{detail}"
    );
    assert!(detail.contains("/repo no longer exists at "), "{detail}");
    assert!(!detail.contains("fatal:"), "{detail}");
    motor.close().await;
}

#[tokio::test]
async fn cwd_in_nested_checkouts_is_refused_before_snapshot() {
    use super::recovery::{collect, terminal};
    use motor_protocol::*;
    let f = Fixture::new(Cut::None, 28).await;
    let motor = f.motor();
    for key in [&f.main, &f.key] {
        let plain = key.join("plain");
        fs::create_dir(&plain).unwrap();
        assert_eq!(validate(key, &f.main, &plain), Ok(()));
        let linked = key.join("nested-linked");
        snapshot::git(
            &f.main,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        )
        .unwrap();
        let unrelated = key.join("nested-repository");
        fs::create_dir(&unrelated).unwrap();
        snapshot::git(&unrelated, &["init", "-q"]).unwrap();
        for cwd in [&linked, &unrelated] {
            let check = "cwd belongs to a different checkout than the workspace key";
            assert_eq!(validate(key, &f.main, cwd).unwrap_err(), check);
            let mut request = f.request("true");
            request.workspace_key = key.to_str().unwrap().into();
            request.cwd = cwd.to_str().unwrap().into();
            let records = collect(motor.run(request).unwrap()).await;
            let t = terminal(&records);
            assert_eq!(
                t.outcome,
                Outcome::RefusedBeforeStart {
                    reason: RefusalReason::WorkspaceKeyRejected
                }
            );
            assert_eq!(t.refusal_detail(), Some(check));
            assert_eq!(t.ran, Some(Ran::None));
            assert_eq!(t.tree_hash, None);
            assert!(f.proxy.frames.lock().unwrap().is_empty());
        }
    }
}

async fn assert_network_refused_before_capture_or_upload(network: motor_protocol::Network) {
    use super::recovery::{collect, terminal};
    use motor_protocol::*;

    let f = Fixture::new(Cut::None, 28).await;
    let motor = f.motor();
    let spools = f.scratch.join("module-state/spools");
    assert!(!spools.exists());
    let request = f.request("true").with_network(network);
    let stream = motor.run(request).unwrap();
    let id = stream.job_id;
    let records = collect(stream).await;
    assert_eq!(
        records.len(),
        1,
        "network requests must never be accepted or started"
    );
    let t = terminal(&records);
    assert_eq!(
        t.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::NetworkUnsupported,
        }
    );
    assert_eq!(
        t.refusal_detail(),
        Some(
            "outbound network for remote jobs is not available yet; run without net, \
             or turn on internet access for Linux jobs, which is off: \
             set `network_routing` to `true` in the settings of the module `motor`, \
             on the Settings page or in `motor.jsonc` in the CortexKit config folder"
        )
    );
    assert_eq!(t.retry_after_ms(), None);
    assert_eq!(t.ran, Some(Ran::None));
    assert_eq!(t.tree_hash, None);
    assert_eq!(t.workspace_changes, None);
    assert_eq!((t.wall_ms, t.queue_wait_ms, t.bundle_bytes), (0, 0, 0));
    // If snapshot construction had begun, its spool parent would remain after cleanup.
    assert!(
        !spools.exists(),
        "network request started snapshot construction"
    );
    assert!(
        f.proxy.frames.lock().unwrap().is_empty(),
        "network request reached the runner"
    );
    assert!(f.jobs().is_empty());
    let replay = collect(motor.attach(AttachRequest::new(id, 0)).unwrap()).await;
    assert_eq!(replay, records);
    assert!(f.proxy.frames.lock().unwrap().is_empty());
}

#[tokio::test]
async fn outbound_network_is_refused_before_capture_or_upload() {
    assert_network_refused_before_capture_or_upload(motor_protocol::Network::Outbound).await;
}

#[tokio::test]
async fn unknown_network_is_refused_before_capture_or_upload() {
    assert_network_refused_before_capture_or_upload(motor_protocol::Network::Unknown("x".into()))
        .await;
}

#[tokio::test]
async fn named_ignored_files_disabled_refuses_before_capture_or_upload() {
    let f = Fixture::new(Cut::None, 28).await;
    fs::write(f.key.join("ignored"), b"not sent").unwrap();
    assert_named_ignored_refusal(
        &f,
        ["ignored"],
        motor_protocol::RefusalReason::NamedIgnoredFilesDisabled,
        None,
    )
    .await;
}

#[tokio::test]
async fn cwd_in_untracked_snapshot_directory_runs_from_that_directory() {
    use super::recovery::{collect, terminal};
    use motor_protocol::Outcome;

    let f = Fixture::new(Cut::None, 28).await;
    let cwd = f.key.join("nested/working folder");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("untracked-marker"), "present").unwrap();

    let motor = f.motor();
    let mut request = f.request("test -f untracked-marker");
    request.cwd = cwd.to_str().unwrap().into();
    let records = collect(motor.run(request).unwrap()).await;
    assert_eq!(terminal(&records).outcome, Outcome::Exit { code: 0 });
}

#[tokio::test]
async fn named_ignored_file_enters_snapshot_with_bytes_and_mode() {
    use super::recovery::{collect, terminal};
    use motor_protocol::{Frame, Outcome};
    use std::os::unix::fs::PermissionsExt;

    let mut f = Fixture::new(Cut::None, 28).await;
    f.config.allow_named_ignored_files = true;
    let file = "data, [literal]*?.bin";
    let path = format!("ignored/{file}");
    for checkout in [&f.main, &f.key] {
        fs::write(checkout.join(".gitignore"), "ignored*\n").unwrap();
        fs::create_dir(checkout.join("ignored")).unwrap();
        fs::write(checkout.join(&path), b"main-checkout content").unwrap();
    }
    fs::write(f.key.join("ignored non-selected"), b"not sent").unwrap();
    let bytes = [0, 255, b'b', b'\n'];
    fs::write(f.key.join(&path), bytes).unwrap();
    fs::set_permissions(f.key.join(&path), fs::Permissions::from_mode(0o755)).unwrap();
    snapshot::git(&f.key, &["config", "core.filemode", "true"]).unwrap();

    let motor = f.motor();
    let mut request = f.request(&format!("test -x '{file}'"));
    request.cwd = f.key.join("ignored").to_str().unwrap().into();
    request.ignored_files = vec![path.clone()];
    let records = collect(motor.run(request).unwrap()).await;
    assert_eq!(terminal(&records).outcome, Outcome::Exit { code: 0 });
    let tree = f
        .proxy
        .frames
        .lock()
        .unwrap()
        .iter()
        .find_map(|frame| match frame {
            Frame::Run(run) => Some(run.tree_hash.clone()),
            _ => None,
        })
        .expect("runner did not receive a snapshot tree");
    let entry = snapshot::git(
        &f.key,
        &["--literal-pathspecs", "ls-tree", &tree, "--", &path],
    )
    .unwrap();
    assert!(entry.starts_with("100755 blob "), "{entry}");
    let selected = snapshot::output_bytes(snapshot::command(&f.key).args([
        "cat-file",
        "blob",
        &format!("{tree}:{path}"),
    ]))
    .unwrap();
    assert_eq!(selected, bytes);
    assert_eq!(
        snapshot::git(
            &f.key,
            &[
                "--literal-pathspecs",
                "ls-tree",
                &tree,
                "--",
                "ignored non-selected"
            ]
        )
        .unwrap(),
        ""
    );
}

async fn assert_named_ignored_refusal<I, S>(
    f: &Fixture,
    paths: I,
    reason: motor_protocol::RefusalReason,
    detail: Option<(&str, &str)>,
) where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    use super::recovery::{collect, terminal};
    use motor_protocol::{Outcome, Ran};

    let motor = f.motor();
    let mut request = f.request("true");
    request.ignored_files = paths.into_iter().map(Into::into).collect();
    let records = collect(motor.run(request).unwrap()).await;
    assert_eq!(records.len(), 1, "{records:?}");
    let t = terminal(&records);
    assert_eq!(t.outcome, Outcome::RefusedBeforeStart { reason });
    if let Some((path, rule)) = detail {
        let actual = t
            .refusal_detail()
            .expect("refusal must name the path and rule");
        assert!(actual.starts_with(&format!("{path:?}: ")), "{actual}");
        assert!(actual.contains(rule), "{actual}");
    }
    assert_eq!(t.ran, Some(Ran::None));
    assert_eq!(t.tree_hash, None);
    assert_eq!(t.bundle_bytes, 0);
    assert!(!f.scratch.join("module-state/spools").exists());
    assert!(f.proxy.frames.lock().unwrap().is_empty());
    assert!(f.jobs().is_empty());
    motor.close().await;
}

async fn named_ignored_fixture() -> Fixture {
    let mut f = Fixture::new(Cut::None, 28).await;
    f.config.allow_named_ignored_files = true;
    f
}

async fn assert_named_ignored_rejected<I, S>(f: &Fixture, paths: I, first: &str, rule: &str)
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    assert_named_ignored_refusal(
        f,
        paths,
        motor_protocol::RefusalReason::NamedIgnoredFileRejected,
        Some((first, rule)),
    )
    .await;
}

#[tokio::test]
async fn named_ignored_file_rejects_parent_traversal() {
    let f = named_ignored_fixture().await;
    let path = "ignored/../source";
    assert_named_ignored_rejected(&f, [path], path, "'..' components").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_absolute_paths() {
    let f = named_ignored_fixture().await;
    let path = f.key.join("ignored");
    fs::write(&path, b"ignored bytes").unwrap();
    let path = path.to_str().unwrap();
    assert_named_ignored_rejected(&f, [path], path, "relative forward-slash path").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_noncanonical_relative_paths() {
    let f = named_ignored_fixture().await;
    for path in [
        "ignored/./data",
        "ignored//data",
        "C:data",
        "ignored\\data",
        "",
    ] {
        assert_named_ignored_rejected(&f, [path], path, "relative forward-slash path").await;
    }
}

#[tokio::test]
async fn named_ignored_file_rejects_leading_git_pathspec_colon() {
    let f = named_ignored_fixture().await;
    let path = ":ignored [data]";
    fs::write(f.key.join(".gitignore"), ":ignored*\n").unwrap();
    fs::write(f.key.join(path), b"not sent").unwrap();
    assert_named_ignored_rejected(&f, [path], path, "leading ':' is Git pathspec syntax").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_symlinked_components() {
    use std::os::unix::fs::symlink;

    let f = named_ignored_fixture().await;
    fs::write(f.main.join("data"), b"elsewhere").unwrap();
    symlink(&f.main, f.key.join("ignored")).unwrap();
    let path = "ignored/data";
    assert_named_ignored_rejected(&f, [path], path, "symlink").await;
    assert_named_ignored_rejected(&f, ["ignored"], "ignored", "symlink").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_directories() {
    let f = named_ignored_fixture().await;
    fs::create_dir(f.key.join("ignored")).unwrap();
    assert_named_ignored_rejected(&f, ["ignored"], "ignored", "regular file").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_tracked_paths() {
    let f = named_ignored_fixture().await;
    fs::write(f.key.join("ignored"), b"matches ignore pattern but tracked").unwrap();
    snapshot::git(&f.key, &["add", "--force", "ignored"]).unwrap();
    assert_named_ignored_rejected(&f, ["ignored"], "ignored", "tracked by Git").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_nonignored_untracked_paths() {
    let f = named_ignored_fixture().await;
    let path = "ordinary-untracked";
    fs::write(f.key.join(path), b"not ignored").unwrap();
    assert_named_ignored_rejected(&f, [path, "../outside"], path, "Git does not ignore").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_credential_names() {
    let f = named_ignored_fixture().await;
    fs::create_dir(f.key.join("ignored")).unwrap();
    let path = "ignored/.env";
    fs::write(f.key.join(path), b"not sent").unwrap();
    assert_named_ignored_rejected(&f, [path], path, "credential-looking").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_the_runner_owned_target() {
    let f = named_ignored_fixture().await;
    fs::create_dir(f.key.join("target")).unwrap();
    let path = "target/data";
    fs::write(f.key.join(path), b"not sent").unwrap();
    assert_named_ignored_rejected(&f, [path], path, "belongs to the runner").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_nested_checkouts() {
    let f = named_ignored_fixture().await;
    let nested = f.key.join("ignored");
    fs::create_dir(&nested).unwrap();
    snapshot::git(&nested, &["init", "-q"]).unwrap();
    let path = "ignored/data";
    fs::write(f.key.join(path), b"not sent").unwrap();
    assert_named_ignored_rejected(&f, [path], path, "nested checkout").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_paths_beneath_gitlinks() {
    let f = named_ignored_fixture().await;
    let head = snapshot::git(&f.key, &["rev-parse", "HEAD"]).unwrap();
    snapshot::git(
        &f.key,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},ignored"),
        ],
    )
    .unwrap();
    fs::create_dir(f.key.join("ignored")).unwrap();
    let path = "ignored/data";
    fs::write(f.key.join(path), b"not sent").unwrap();
    assert_named_ignored_rejected(&f, [path], path, "inside a submodule").await;
}

#[tokio::test]
async fn named_ignored_file_rejects_git_metadata() {
    let f = named_ignored_fixture().await;
    let path = ".git/config";
    assert_named_ignored_rejected(&f, [path], path, "Git metadata").await;
}

#[tokio::test]
async fn named_ignored_files_reject_more_than_sixty_four_files() {
    let f = named_ignored_fixture().await;
    fs::create_dir(f.key.join("ignored")).unwrap();
    let paths = (1..=65)
        .map(|i| format!("ignored/data-{i:02}"))
        .collect::<Vec<_>>();
    for path in &paths {
        fs::write(f.key.join(path), b"small").unwrap();
    }
    assert_named_ignored_rejected(&f, paths, "ignored/data-65", "exceeds 64 named files").await;
}

#[tokio::test]
async fn named_ignored_files_reject_more_than_sixteen_mib_total() {
    let f = named_ignored_fixture().await;
    fs::create_dir(f.key.join("ignored")).unwrap();
    let paths = ["ignored/data1", "ignored/data2"];
    for (path, bytes) in paths.into_iter().zip([8 << 20, (8 << 20) + 1]) {
        fs::File::create(f.key.join(path))
            .unwrap()
            .set_len(bytes)
            .unwrap();
    }
    assert_named_ignored_rejected(&f, paths, paths[1], "exceeds 16 MiB").await;
}

#[tokio::test]
async fn oversized_untracked_content_is_refused_before_capture_or_upload() {
    use super::recovery::{collect, terminal};
    use motor_protocol::*;
    let f = Fixture::new(Cut::None, 28).await;
    let spool = f.scratch.join("size-preflight");
    fs::create_dir(&spool).unwrap();
    let db = f.key.join("store.db");
    let file = fs::File::create(&db).unwrap();
    // Keep the specimen size fixed even if the production budget changes.
    file.set_len(2_147_483_649).unwrap();
    // Check the metadata-only guard first so a regression cannot hash a huge fixture.
    let failure = snapshot::check_untracked_content(std::iter::once(f.key.as_path()), &spool)
        .expect_err("oversized sparse content must be rejected before reading it");
    assert!(failure
        .check
        .contains("untracked store.db is 2147483649 bytes"));
    assert!(failure.check.contains("the limit is 2147483648 bytes"));
    assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
    let motor = f.motor();
    let mut request = f.request("true");
    request.siblings.clear();
    let records = collect(motor.run(request).unwrap()).await;
    let t = terminal(&records);
    assert_eq!(
        t.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::SnapshotFailed
        }
    );
    assert_eq!(t.refusal_detail(), Some(failure.check.as_str()));
    assert_eq!(t.retry_after_ms(), None);
    assert_eq!(t.ran, Some(Ran::None));
    assert_eq!(t.tree_hash, None);
    assert!(f.proxy.frames.lock().unwrap().is_empty());

    file.set_len(1_073_741_825).unwrap();
    fs::File::create(f.sibling.join("second.db"))
        .unwrap()
        .set_len(1_073_741_825)
        .unwrap();
    let records = collect(motor.run(f.request("true")).unwrap()).await;
    let t = terminal(&records);
    assert_eq!(
        t.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::SnapshotFailed
        }
    );
    let detail = t.refusal_detail().unwrap();
    assert!(detail.contains("store.db is 1073741825 bytes"));
    assert!(detail.contains("second.db is 1073741825 bytes"));
    assert!(f.proxy.frames.lock().unwrap().is_empty());
}

#[tokio::test]
async fn untracked_size_preflight_excludes_ignored_files_and_symlink_targets() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new(Cut::None, 28).await;
    let spool = f.scratch.join("size-preflight");
    fs::create_dir(&spool).unwrap();
    let ignored = f.key.join("ignored");
    fs::File::create(&ignored)
        .unwrap()
        .set_len(18_000_000_000)
        .unwrap();
    symlink(&ignored, f.key.join("small-link")).unwrap();
    fs::write(f.key.join("small-source"), "normal untracked content").unwrap();
    snapshot::check_untracked_content(std::iter::once(f.key.as_path()), &spool).unwrap();
    assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
}

#[tokio::test]
async fn subdirectories_cannot_pose_as_main_or_linked_roots() {
    let f = Fixture::new(Cut::None, 28).await;
    for key in [&f.main, &f.key] {
        let subdir = key.join("subdir");
        fs::create_dir(&subdir).unwrap();
        assert_eq!(
            validate(&subdir, &f.main, &subdir).unwrap_err(),
            "key is not the worktree root"
        );
    }
}

#[tokio::test]
async fn changing_checkout_is_refused_after_three_capture_attempts() {
    let f = Fixture::new(Cut::None, 28).await;
    let spool = f.scratch.join("capture");
    fs::create_dir(&spool).unwrap();
    for key in [&f.main, &f.key] {
        let mut calls = 0;
        let result = snapshot::snapshot_with_hook(
            key,
            f.main.to_str().unwrap().into(),
            &spool,
            0,
            false,
            |attempt| {
                calls += 1;
                fs::write(key.join("source"), format!("state-{attempt}\n")).unwrap();
            },
        );
        let failure = result
            .err()
            .expect("a moving checkout must not ship a tree");
        assert_eq!(
            failure.check,
            "checkout changed during capture: file metadata changed source"
        );
        assert_eq!(failure.tree_hash, None);
        assert_eq!(calls, 3);
        assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn moving_head_is_refused_with_the_change_detail() {
    let f = Fixture::new(Cut::None, 28).await;
    let spool = f.scratch.join("capture");
    fs::create_dir(&spool).unwrap();
    let mut calls = 0;
    let failure = snapshot::snapshot_with_hook(
        &f.main,
        f.main.to_str().unwrap().into(),
        &spool,
        0,
        false,
        |_| {
            calls += 1;
            snapshot::git(
                &f.main,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "advance",
                ],
            )
            .unwrap();
        },
    )
    .err()
    .expect("a moving HEAD must not ship a tree");

    assert_eq!(
        failure.check,
        "checkout changed during capture: HEAD moved ."
    );
    assert_eq!(failure.tree_hash, None);
    assert_eq!(calls, 3);
    assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
}

#[tokio::test]
async fn one_checkout_change_retries_then_captures_the_quiet_state() {
    let f = Fixture::new(Cut::None, 28).await;
    let spool = f.scratch.join("capture");
    fs::create_dir(&spool).unwrap();
    for key in [&f.main, &f.key] {
        let mut calls = 0;
        let captured = snapshot::snapshot_with_hook(
            key,
            f.main.to_str().unwrap().into(),
            &spool,
            0,
            false,
            |attempt| {
                calls += 1;
                if attempt == 0 {
                    fs::write(key.join("source"), "quiet state\n").unwrap();
                    fs::write(key.join("new-file"), "new untracked state\n").unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(
            snapshot::git(key, &["show", &format!("{}:source", captured.commit)]).unwrap(),
            "quiet state"
        );
        assert_eq!(
            snapshot::git(key, &["show", &format!("{}:new-file", captured.commit)]).unwrap(),
            "new untracked state"
        );
    }
}

#[tokio::test]
async fn ignored_directory_churn_with_a_stable_tree_is_accepted() {
    let f = Fixture::new(Cut::None, 28).await;
    let spool = f.scratch.join("capture");
    fs::create_dir(&spool).unwrap();
    let source = f.main.join("src");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("source"), "stable source\n").unwrap();
    let mut ignores = fs::read_to_string(f.main.join(".gitignore")).unwrap();
    ignores.push_str("\nsrc/cache-*/\n");
    fs::write(f.main.join(".gitignore"), ignores).unwrap();

    let mut calls = 0;
    let captured = snapshot::snapshot_with_hook(
        &f.main,
        f.main.to_str().unwrap().into(),
        &spool,
        0,
        false,
        |attempt| {
            calls += 1;
            let cache = source.join(format!("cache-{attempt}"));
            fs::create_dir(&cache).unwrap();
            fs::write(cache.join("state"), format!("state-{attempt}")).unwrap();
        },
    )
    .unwrap();

    assert_eq!(calls, 2);
    let tree = snapshot::git(&f.main, &["ls-tree", "-r", "--name-only", &captured.commit]).unwrap();
    assert!(tree.lines().any(|path| path == "src/source"));
    assert!(!tree.lines().any(|path| path.starts_with("src/cache-")));
    assert_eq!(fs::read_dir(&spool).unwrap().count(), 0);
}

#[tokio::test]
async fn transient_source_file_is_not_accepted_on_the_first_directory_entry_churn() {
    let f = Fixture::new(Cut::None, 28).await;
    let spool = f.scratch.join("capture");
    fs::create_dir(&spool).unwrap();
    fs::create_dir_all(f.main.join("empty/nested")).unwrap();
    let transient = f.main.join("empty/nested/transient");

    let mut calls = 0;
    let captured = snapshot::snapshot_with_hook(
        &f.main,
        f.main.to_str().unwrap().into(),
        &spool,
        0,
        false,
        |attempt| {
            calls += 1;
            if attempt == 0 {
                fs::write(&transient, "transient").unwrap();
                fs::remove_file(&transient).unwrap();
            }
        },
    )
    .unwrap();

    assert_eq!(calls, 2);
    assert!(snapshot::git(
        &f.main,
        &[
            "show",
            &format!("{}:empty/nested/transient", captured.commit)
        ],
    )
    .is_err());
}

#[tokio::test]
async fn capture_fingerprint_detects_transient_untracked_files_and_head_changes() {
    let f = Fixture::new(Cut::None, 28).await;
    let spool = f.scratch.join("capture");
    fs::create_dir(&spool).unwrap();
    fs::create_dir_all(f.main.join("empty/nested")).unwrap();
    let mut calls = 0;
    let captured = snapshot::snapshot_with_hook(
        &f.main,
        f.main.to_str().unwrap().into(),
        &spool,
        0,
        false,
        |attempt| {
            calls += 1;
            if attempt == 0 {
                let transient = f.main.join("empty/nested/transient");
                fs::write(&transient, "transient").unwrap();
                fs::remove_file(transient).unwrap();
            } else if attempt == 1 {
                snapshot::git(
                    &f.main,
                    &[
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.invalid",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "advance",
                    ],
                )
                .unwrap();
            }
        },
    )
    .unwrap();
    assert_eq!(calls, 3);
    assert_eq!(
        captured.head,
        snapshot::git(&f.main, &["rev-parse", "HEAD"]).unwrap()
    );
}

#[tokio::test]
async fn fingerprint_includes_ignored_ignore_and_attribute_files() {
    let f = Fixture::new(Cut::None, 28).await;
    snapshot::git(&f.main, &["rm", "--cached", ".gitignore"]).unwrap();
    snapshot::git(
        &f.main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "remove ignore file from tree",
        ],
    )
    .unwrap();
    fs::write(f.main.join(".gitignore"), ".gitignore\n.gitattributes\n").unwrap();
    fs::write(f.main.join(".gitattributes"), "# no attributes\n").unwrap();
    let spool = f.scratch.join("capture");
    fs::create_dir(&spool).unwrap();
    let mut calls = 0;
    let _ = snapshot::snapshot_with_hook(
        &f.main,
        f.main.to_str().unwrap().into(),
        &spool,
        0,
        false,
        |attempt| {
            calls += 1;
            if attempt == 0 {
                fs::write(
                    f.main.join(".gitignore"),
                    ".gitignore\n.gitattributes\n# edited\n",
                )
                .unwrap();
            } else if attempt == 1 {
                fs::write(f.main.join(".gitattributes"), "# still no attributes\n").unwrap();
            }
        },
    )
    .unwrap();
    assert_eq!(calls, 3);
}

#[tokio::test]
async fn head_snapshot_leaves_head_branch_real_index_and_working_files_untouched() {
    let f = Fixture::new(Cut::None, 28).await;
    fs::write(f.main.join("source"), "staged\n").unwrap();
    snapshot::git(&f.main, &["add", "source"]).unwrap();
    fs::write(f.main.join("source"), "unstaged\n").unwrap();
    fs::write(f.main.join("new-file"), [0, 255, 8]).unwrap();
    let state = || {
        let index = snapshot::git(
            &f.main,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )
        .unwrap();
        (
            snapshot::git(&f.main, &["rev-parse", "HEAD"]).unwrap(),
            snapshot::git(&f.main, &["symbolic-ref", "HEAD"]).unwrap(),
            fs::read(index).unwrap(),
            fs::read(f.main.join("source")).unwrap(),
            fs::read(f.main.join("new-file")).unwrap(),
        )
    };
    let before = state();
    let captured = snapshot::Snapshots::build(
        &f.config,
        f.main.to_str().unwrap(),
        f.main.to_str().unwrap(),
        &[],
        &f.scratch.join("capture"),
        Uuid::now_v7(),
        None,
    )
    .unwrap();
    assert_eq!(before, state());
    assert_eq!(
        snapshot::git(
            &f.main,
            &["show", &format!("{}:source", captured.main.commit)]
        )
        .unwrap(),
        "unstaged"
    );
}

#[tokio::test]
async fn workspace_refusals_log_each_failed_check_without_changing_reason() {
    use super::recovery::{collect, terminal};
    use crate::logging::{scoped, Captured};
    use motor_protocol::*;
    let f = Fixture::new(Cut::None, 28).await;
    let captured = Captured::default();
    let _guard = scoped(captured.clone());
    let motor = f.motor();
    let subdir = f.main.join("subdir");
    let absent = f.main.join("absent");
    let nongit = f.scratch.join("nongit");
    fs::create_dir(&subdir).unwrap();
    fs::create_dir(&nongit).unwrap();
    // Git's wording depends on its version and language. Both checks must
    // include its first error line, but keep their own distinct labels.
    let error = snapshot::git(
        &nongit,
        &["rev-parse", "--path-format=absolute", "--show-toplevel"],
    )
    .unwrap_err()
    .to_string();
    let reason = error.lines().next().unwrap().trim();
    assert!(!reason.is_empty());
    let key_error = format!("key has no repository toplevel (Git: {reason})");
    let root_error = format!("repository_root has no repository toplevel (Git: {reason})");
    let text = |p: &Path| p.to_str().unwrap().to_string();
    let cases = [
        (
            "relative".into(),
            text(&f.main),
            text(&f.main),
            "paths must be absolute",
        ),
        (
            text(&absent),
            text(&f.main),
            text(&f.main),
            "key cannot be canonicalized",
        ),
        (
            text(&f.main),
            text(&absent),
            text(&f.main),
            "repository_root cannot be canonicalized",
        ),
        (
            text(&f.main),
            text(&f.main),
            text(&absent),
            "cwd cannot be canonicalized",
        ),
        (
            text(&f.main),
            text(&f.main),
            text(&f.sibling),
            "cwd is outside workspace key",
        ),
        (
            text(&subdir),
            text(&f.main),
            text(&subdir),
            "key is not the worktree root",
        ),
        (
            text(&f.main),
            text(&subdir),
            text(&f.main),
            "repository_root is not a repository root",
        ),
        (
            text(&nongit),
            text(&f.main),
            text(&nongit),
            key_error.as_str(),
        ),
        (
            text(&f.main),
            text(&nongit),
            text(&f.main),
            root_error.as_str(),
        ),
        (
            text(&f.key),
            text(&f.sibling),
            text(&f.key),
            "not a linked worktree of the stated repository",
        ),
    ];
    for (key, root, cwd, check) in cases {
        let mut request = f.request("private-command-never-logged");
        request.workspace_key = key.clone();
        request.repository_root = root.clone();
        request.cwd = cwd.clone();
        let stream = motor.run(request).unwrap();
        let id = stream.job_id;
        let records = collect(stream).await;
        assert_eq!(terminal(&records).refusal_detail(), Some(check));
        assert_eq!(terminal(&records).retry_after_ms(), None);
        assert_eq!(
            terminal(&records).outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::WorkspaceKeyRejected
            }
        );
        let logs = captured.text();
        let line = logs.lines().last().unwrap();
        assert!(line.contains("WARN"));
        assert!(line.contains(&format!("job_id={id}")));
        assert!(line.contains(&format!("check={check}")), "{line}");
    }
    assert!(!captured.text().contains("private-command-never-logged"));
    assert!(f.proxy.frames.lock().unwrap().is_empty());
}

#[tokio::test]
async fn untracked_linked_worktree_and_nested_repo_are_excluded_from_snapshot_tree() {
    let f = Fixture::new(Cut::None, 28).await;
    let nested_wt = f.main.join("nested-worktree");
    snapshot::git(
        &f.main,
        &["worktree", "add", "--detach", nested_wt.to_str().unwrap()],
    )
    .unwrap();

    let nested_empty = f.main.join("nested-empty");
    fs::create_dir_all(&nested_empty).unwrap();
    snapshot::git(&nested_empty, &["init", "-q"]).unwrap();

    let nested_committed = f.main.join("nested-committed");
    fs::create_dir_all(&nested_committed).unwrap();
    snapshot::git(&nested_committed, &["init", "-q"]).unwrap();
    snapshot::git(&nested_committed, &["config", "user.name", "Test"]).unwrap();
    snapshot::git(
        &nested_committed,
        &["config", "user.email", "test@example.invalid"],
    )
    .unwrap();
    fs::write(nested_committed.join("file"), "content\n").unwrap();
    snapshot::git(&nested_committed, &["add", "file"]).unwrap();
    snapshot::git(&nested_committed, &["commit", "-m", "initial"]).unwrap();

    let spool = f.scratch.join("capture");
    fs::create_dir_all(&spool).unwrap();
    let captured = snapshot::snapshot_with_hook(
        &f.main,
        f.main.to_str().unwrap().into(),
        &spool,
        0,
        false,
        |_| {},
    )
    .unwrap();

    let tree_entries =
        snapshot::git(&f.main, &["ls-tree", "-r", "--name-only", &captured.commit]).unwrap();
    let names: Vec<&str> = tree_entries.lines().collect();
    assert!(
        !names.contains(&"nested-worktree"),
        "snapshot tree must not contain untracked worktree gitlink"
    );
    assert!(
        !names.contains(&"nested-empty"),
        "snapshot tree must not contain untracked empty nested repository"
    );
    assert!(
        !names.contains(&"nested-committed"),
        "snapshot tree must not contain untracked committed nested repository"
    );

    let runner_tree = f.runner.tree_hash(&f.main).unwrap();
    assert_eq!(captured.tree_hash, runner_tree);
}

#[tokio::test]
async fn head_workspace_job_with_untracked_worktree_and_nested_repo_runs() {
    use super::recovery::{collect, terminal};
    use motor_protocol::*;
    let f = Fixture::new(Cut::None, 28).await;

    let nested_wt = f.main.join("nested-worktree");
    snapshot::git(
        &f.main,
        &["worktree", "add", "--detach", nested_wt.to_str().unwrap()],
    )
    .unwrap();

    let nested_empty = f.main.join("nested-empty");
    fs::create_dir_all(&nested_empty).unwrap();
    snapshot::git(&nested_empty, &["init", "-q"]).unwrap();

    let nested_committed = f.main.join("nested-committed");
    fs::create_dir_all(&nested_committed).unwrap();
    snapshot::git(&nested_committed, &["init", "-q"]).unwrap();
    snapshot::git(&nested_committed, &["config", "user.name", "Test"]).unwrap();
    snapshot::git(
        &nested_committed,
        &["config", "user.email", "test@example.invalid"],
    )
    .unwrap();
    fs::write(nested_committed.join("file"), "content\n").unwrap();
    snapshot::git(&nested_committed, &["add", "file"]).unwrap();
    snapshot::git(&nested_committed, &["commit", "-m", "initial"]).unwrap();

    let motor = f.motor();
    let mut request = f.request("cat source");
    request.workspace_key = f.main.to_str().unwrap().into();
    request.cwd = request.workspace_key.clone();
    let records = collect(motor.run(request).unwrap()).await;
    let t = terminal(&records);
    assert_eq!(
        t.outcome,
        Outcome::Exit { code: 0 },
        "head workspace job from checkout containing nested worktree/repo must run, got: {t:?}"
    );
}

#[tokio::test]
async fn tracked_submodule_gitlink_is_preserved_in_snapshot() {
    let f = Fixture::new(Cut::None, 28).await;

    let sub_origin = f.scratch.join("sub-origin");
    fs::create_dir_all(&sub_origin).unwrap();
    snapshot::git(&sub_origin, &["init", "-q"]).unwrap();
    snapshot::git(&sub_origin, &["config", "user.name", "Test"]).unwrap();
    snapshot::git(
        &sub_origin,
        &["config", "user.email", "test@example.invalid"],
    )
    .unwrap();
    fs::write(sub_origin.join("sub-file"), "sub-file content\n").unwrap();
    snapshot::git(&sub_origin, &["add", "sub-file"]).unwrap();
    snapshot::git(&sub_origin, &["commit", "-m", "sub initial"]).unwrap();

    snapshot::git(
        &f.main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_origin.to_str().unwrap(),
            "tracked-sub",
        ],
    )
    .unwrap();
    snapshot::git(
        &f.main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "add tracked submodule",
        ],
    )
    .unwrap();

    let spool = f.scratch.join("capture");
    fs::create_dir_all(&spool).unwrap();
    let captured = snapshot::snapshot_with_hook(
        &f.main,
        f.main.to_str().unwrap().into(),
        &spool,
        0,
        false,
        |_| {},
    )
    .unwrap();

    let tree_entries = snapshot::git(&f.main, &["ls-tree", "-r", "-z", &captured.commit]).unwrap();
    assert!(
        tree_entries
            .split('\0')
            .any(|e| e.starts_with("160000 commit") && e.ends_with("\ttracked-sub")),
        "tracked submodule gitlink must be preserved in snapshot tree: {tree_entries}"
    );

    let runner_tree = f.runner.tree_hash(&f.main).unwrap();
    assert_eq!(captured.tree_hash, runner_tree);
}

#[tokio::test]
async fn nested_repo_internals_are_not_counted_as_capture_churn() {
    let f = Fixture::new(Cut::None, 28).await;

    let nested_wt = f.main.join("nested-worktree");
    snapshot::git(
        &f.main,
        &["worktree", "add", "--detach", nested_wt.to_str().unwrap()],
    )
    .unwrap();

    let nested_repo = f.main.join("nested-repo");
    fs::create_dir_all(&nested_repo).unwrap();
    snapshot::git(&nested_repo, &["init", "-q"]).unwrap();
    snapshot::git(&nested_repo, &["config", "user.name", "Test"]).unwrap();
    snapshot::git(
        &nested_repo,
        &["config", "user.email", "test@example.invalid"],
    )
    .unwrap();
    fs::write(nested_repo.join("nested-file"), "nested content\n").unwrap();
    snapshot::git(&nested_repo, &["add", "nested-file"]).unwrap();
    snapshot::git(&nested_repo, &["commit", "-m", "nested initial"]).unwrap();

    let spool = f.scratch.join("capture");
    fs::create_dir_all(&spool).unwrap();
    let mut calls = 0;
    let captured = snapshot::snapshot_with_hook(
        &f.main,
        f.main.to_str().unwrap().into(),
        &spool,
        0,
        false,
        |attempt| {
            calls += 1;
            fs::write(nested_wt.join("wt-churn"), format!("churn-{attempt}")).unwrap();
            fs::write(nested_repo.join("repo-churn"), format!("churn-{attempt}")).unwrap();
            let _ = snapshot::git(&nested_repo, &["add", "repo-churn"]);
            let _ = snapshot::git(
                &nested_repo,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-m",
                    "nested churn",
                ],
            );
        },
    )
    .unwrap();

    assert_eq!(calls, 1);
    assert_eq!(captured.tree_hash, f.runner.tree_hash(&f.main).unwrap());
}
