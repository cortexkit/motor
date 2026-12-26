use super::*;

async fn prepare_workspace(f: &Fixture, runner: &Runner, workspace: &Path) {
    let (mut request, bytes) = f.run("true");
    request.workspace_key = text(workspace).to_owned();
    request.cwd = request.workspace_key.clone();
    f.submit(runner, &request, &bytes);

    let result = terminal(runner, request.job_id).await;
    assert!(matches!(result.outcome, Outcome::Exit { code: 0 }));
    assert!(workspace.is_dir());
    assert!(runner
        .core
        .inner
        .lock()
        .unwrap()
        .catalog
        .workspaces
        .contains_key(&request.workspace_key));
}

async fn refusal_detail(runner: &Runner, request: &Run) -> String {
    assert!(matches!(
        runner.accept(request.clone()).unwrap(),
        Admission::Refused(RefusalReason::WorkspaceSetupFailed)
    ));
    let terminal = terminal(runner, request.job_id).await;
    assert!(matches!(
        terminal.outcome,
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::WorkspaceSetupFailed
        }
    ));
    serde_json::to_string(&terminal).unwrap()
}

fn nested_repository_request(f: &Fixture, outer: &Path) -> (Run, Vec<Vec<u8>>) {
    let (mut request, mut bytes) = f.run("true");
    let repository = outer.join("nested-repository");
    request.workspace_key = text(&f.scratch.join("remote/worktrees/second")).to_owned();
    request.cwd = request.workspace_key.clone();
    request.repository_root = text(&repository).to_owned();
    request.bundles[0].repository = request.repository_root.clone();
    request.siblings.clear();
    request.bundles.truncate(1);
    bytes.truncate(1);
    (request, bytes)
}

#[tokio::test]
async fn nested_workspace_is_refused_before_any_workspace_is_created() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let outer = f.scratch.join("remote/worktrees/outer");
    prepare_workspace(&f, &runner, &outer).await;

    let nested = outer.join("nested");
    let (mut request, _) = f.run("true");
    request.workspace_key = text(&nested).to_owned();
    request.cwd = request.workspace_key.clone();

    let detail = refusal_detail(&runner, &request).await;
    // Refusal details pass through the runner's sanitizer, which renames runner
    // state paths; scratch folders can live there, so compare after sanitizing.
    assert!(detail.contains(&runner.safe_refusal_detail(format!(
        "workspace {} is inside runner workspace {}; nested workspaces aren't supported, so move it outside any remote workspace",
        nested.display(),
        outer.display()
    ), std::iter::empty::<String>())), "{detail}");
    assert!(!nested.exists());
}

#[cfg(unix)]
async fn refuse_nested_checkout(f: &Fixture, runner: &Runner, outer: &Path) -> Run {
    assert_eq!(
        runner.core.inner.lock().unwrap().sibling_fences,
        crate::sibling_snapshots::SiblingFences::Legacy
    );
    prepare_workspace(f, runner, outer).await;
    let (mut nested, _) = f.run("true");
    nested.workspace_key = text(&outer.join(".git/remote-gate")).to_owned();
    nested.cwd = nested.workspace_key.clone();
    git(
        &f.main,
        &[
            "clone",
            "--no-hardlinks",
            text(&f.main),
            &nested.workspace_key,
        ],
    );
    let detail = refusal_detail(runner, &nested).await;
    let expected = runner.safe_refusal_detail(
        format!(
            "path {} overlaps runner workspace or sibling {}; nested workspaces aren't supported",
            nested.workspace_key,
            outer.display()
        ),
        std::iter::empty::<String>(),
    );
    assert!(detail.contains(&expected), "{detail}");

    // Deleting the caller's checkout does not delete the refused job's record.
    fs::remove_dir_all(&nested.workspace_key).unwrap();
    assert_retained_nested_refusal(runner, &nested);
    nested
}

#[cfg(unix)]
fn assert_retained_nested_refusal(runner: &Runner, nested: &Run) {
    let disk: Job = read_json(&runner.record_path(nested.job_id)).unwrap();
    let catalog: Catalog = read_json(&runner.config().state_dir().join("catalog.json")).unwrap();
    assert!(!catalog.workspaces.contains_key(&nested.workspace_key));
    let inner = runner.core.inner.lock().unwrap();
    for job in [&disk, &inner.jobs[&nested.job_id]] {
        assert_eq!(job.request.as_ref(), Some(nested));
        assert_eq!(job.state, JobState::Tombstone);
        assert!(job.started_ms.is_none());
        assert_eq!(
            job.terminal.as_ref().unwrap().outcome,
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::WorkspaceSetupFailed
            }
        );
    }
    assert!(!inner.catalog.workspaces.contains_key(&nested.workspace_key));
    assert!(!Path::new(&nested.workspace_key).exists());
}

#[cfg(unix)]
async fn run_outer_checkout(f: &Fixture, runner: &Runner, outer: &Path) {
    let (mut again, bytes) = f.run("true");
    again.workspace_key = text(outer).to_owned();
    again.cwd = again.workspace_key.clone();
    f.submit(runner, &again, &bytes);
    let result = terminal(runner, again.job_id).await;
    assert!(
        matches!(result.outcome, Outcome::Exit { code: 0 }),
        "{}",
        serde_json::to_string(&result).unwrap()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn refused_nested_request_does_not_block_its_outer_workspace() {
    let f = Fixture::new();
    let (mut config, _) = super::sibling_snapshots::snapshot_config(&f);
    let runner = Runner::open(config).unwrap();
    let outer = f.scratch.join("remote/worktrees/outer");
    refuse_nested_checkout(&f, &runner, &outer).await;
    run_outer_checkout(&f, &runner, &outer).await;
}

#[cfg(unix)]
#[tokio::test]
async fn reloaded_refused_nested_request_does_not_block_its_outer_workspace() {
    let f = Fixture::new();
    let (mut config, _) = super::sibling_snapshots::snapshot_config(&f);
    let runner = Runner::open(config.clone()).unwrap();
    let outer = f.scratch.join("remote/worktrees/outer");
    let nested = refuse_nested_checkout(&f, &runner, &outer).await;
    drop(runner);

    let runner = reopen(config);
    assert_retained_nested_refusal(&runner, &nested);
    run_outer_checkout(&f, &runner, &outer).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_setup_still_fences_overlapping_run_and_prepare() {
    let f = Fixture::new();
    let (mut config, _) = super::sibling_snapshots::snapshot_config(&f);
    let hold = Hold::new("materialize");
    config.long_work = Some(hold.hook());
    let runner = Runner::open(config).unwrap();
    let (mut nested, bytes) = f.run("true");
    let outer = f.scratch.join("remote/worktrees/outer");
    nested.workspace_key = text(&outer.join("nested")).to_owned();
    nested.cwd = nested.workspace_key.clone();
    hold.arm();
    let _release = Release(hold.clone());
    f.submit(&runner, &nested, &bytes);
    reached(&hold).await;
    runner.cancel(nested.job_id).unwrap();
    assert_eq!(
        terminal(&runner, nested.job_id).await.outcome,
        Outcome::Cancelled
    );
    {
        let inner = runner.core.inner.lock().unwrap();
        assert!(inner.starting.contains(&nested.job_id));
        assert!(inner.reserved.contains_key(&nested.workspace_key));
        assert!(!inner.catalog.workspaces.contains_key(&nested.workspace_key));
    }
    let (mut enclosing, _) = f.run("true");
    enclosing.workspace_key = text(&outer).to_owned();
    enclosing.cwd = enclosing.workspace_key.clone();
    let prepare = prepare_for(&enclosing);
    let refusal = match runner.admit_prepare(&prepare).unwrap() {
        Err(refusal) => refusal,
        Ok(_) => panic!("a cancelled job's unfinished setup still owns its checkout"),
    };
    assert_eq!(refusal.reason, RefusalReason::WorkspaceSetupFailed);
    let detail = refusal_detail(&runner, &enclosing).await;
    assert!(
        detail.contains("overlaps runner workspace or sibling"),
        "{detail}"
    );

    hold.release();
    until(|| {
        !runner
            .core
            .inner
            .lock()
            .unwrap()
            .starting
            .contains(&nested.job_id)
    })
    .await;
    // The cancelled preparation ended before it created its checkout, so
    // nothing of it fences the enclosing workspace any more.
    {
        let inner = runner.core.inner.lock().unwrap();
        assert!(!inner.reserved.contains_key(&nested.workspace_key));
        assert!(!inner.catalog.workspaces.contains_key(&nested.workspace_key));
    }
    assert!(!Path::new(&nested.workspace_key).exists());
    drop(runner.admit_prepare(&prepare).unwrap().unwrap());
}

#[tokio::test]
async fn workspace_with_only_a_string_prefix_of_a_known_workspace_is_admitted() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let outer = f.scratch.join("remote/worktrees/a/b");
    prepare_workspace(&f, &runner, &outer).await;

    let prefix = f.scratch.join("remote/worktrees/a/bc");
    let (mut request, _) = f.run("true");
    request.workspace_key = text(&prefix).to_owned();
    request.cwd = request.workspace_key.clone();

    assert!(matches!(
        runner.accept(request).unwrap(),
        Admission::Accepted(_)
    ));
}

#[tokio::test]
async fn sibling_inside_a_known_workspace_is_refused_before_setup() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let outer = f.scratch.join("remote/worktrees/outer");
    prepare_workspace(&f, &runner, &outer).await;

    let mut sibling = f.run("true").0;
    let sibling_path = outer.join("sibling");
    sibling.workspace_key = text(&f.scratch.join("remote/worktrees/second")).to_owned();
    sibling.cwd = sibling.workspace_key.clone();
    sibling.repository_root = text(&outer.join("repository")).to_owned();
    sibling.siblings[0].canonical_path = text(&sibling_path).to_owned();

    let detail = refusal_detail(&runner, &sibling).await;
    assert!(detail.contains(&runner.safe_refusal_detail(format!(
        "sibling {} is inside runner workspace {}; nested workspaces aren't supported, so move it outside any remote workspace",
        sibling_path.display(),
        outer.display()
    ), std::iter::empty::<String>())), "{detail}");
    assert!(!Path::new(&sibling.workspace_key).exists());
    assert!(!sibling_path.exists());
}

#[tokio::test]
async fn nested_repository_is_refused_before_setup() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let outer = f.scratch.join("remote/worktrees/outer");
    prepare_workspace(&f, &runner, &outer).await;
    let (request, bytes) = nested_repository_request(&f, &outer);

    let admission = runner.accept(request.clone()).unwrap();
    if matches!(&admission, Admission::Accepted(_)) {
        let upload = f.spool(&runner, &request, &bytes);
        runner.fetch_run(&request, &upload.directory).unwrap();
    }
    assert!(matches!(
        admission,
        Admission::Refused(RefusalReason::WorkspaceSetupFailed)
    ));
    assert!(!Path::new(&request.workspace_key).exists());
}

#[tokio::test]
async fn nested_prepare_is_refused_before_workspace_registration() {
    let f = Fixture::new();
    let runner = Runner::open(f.config()).unwrap();
    let outer = f.scratch.join("remote/worktrees/outer");
    prepare_workspace(&f, &runner, &outer).await;
    let (request, _) = nested_repository_request(&f, &outer);
    let prepare = prepare_for(&request);

    let refusal = match runner.admit_prepare(&prepare).unwrap() {
        Err(refusal) => refusal,
        Ok(_guard) => panic!("a repository inside a prepared workspace must be refused"),
    };
    assert!(matches!(
        &refusal.reason,
        RefusalReason::WorkspaceSetupFailed
    ));
    let detail = refusal.detail.unwrap();
    assert!(
        detail.contains(
            &runner.safe_refusal_detail(&request.repository_root, std::iter::empty::<String>())
        ),
        "{detail}"
    );
    assert!(!Path::new(&request.workspace_key).exists());
}
