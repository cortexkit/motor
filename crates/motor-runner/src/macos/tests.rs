use super::*;
use crate::test_helpers::CanonicalScratchDir as ScratchDir;
use std::{
    fs as host,
    io::Write,
    os::unix::fs::{symlink, PermissionsExt},
};

mod go_proxy;

/// Creates a sparse build disk of the real size whose first bytes are `marker`,
/// so a test can tell disks apart without reading 128 GiB.
pub(super) fn write_build_disk(path: &Path, marker: &[u8]) {
    host::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = host::File::create(path).unwrap();
    file.write_all(marker).unwrap();
    file.set_len(motor_macvm::BUILD_DISK_SIZE).unwrap();
}
/// Overwrites the first bytes of an existing build disk, as a job's writes would.
pub(super) fn write_build_disk_marker(path: &Path, marker: &[u8]) {
    host::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .write_all(marker)
        .unwrap();
}
pub(super) fn build_disk_marker(path: &Path, length: usize) -> Vec<u8> {
    use std::io::Read;
    let mut marker = vec![0; length];
    host::File::open(path)
        .unwrap()
        .read_exact(&mut marker)
        .unwrap();
    marker
}
fn write(path: &Path, text: &str) {
    host::create_dir_all(path.parent().unwrap()).unwrap();
    host::write(path, text).unwrap();
}
fn git(path: &Path, args: &[&str]) -> String {
    crate::workspace::git(path, args).unwrap()
}
fn tool(path: PathBuf, text: &str) -> Tool {
    crate::test_helpers::write_test_executable(&path, text.as_bytes()).unwrap();
    Tool {
        sha256: format!("{:x}", Sha256::digest(host::read(&path).unwrap())),
        path,
    }
}
fn commit(path: &Path) -> (String, String) {
    git(path, &["add", "."]);
    git(
        path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "snapshot",
        ],
    );
    (
        git(path, &["rev-parse", "HEAD"]),
        git(path, &["rev-parse", "HEAD^{tree}"]),
    )
}
struct Fixture {
    scratch: ScratchDir,
    staging: Staging,
    source: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let scratch = ScratchDir::new("macos-prep");
        let tools = scratch.join("tools");
        host::create_dir_all(&tools).unwrap();
        let git_path = ["/usr/bin/git", "/bin/git"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
            .unwrap();
        let real_git = host::canonicalize(git_path).unwrap();
        // Execute the system Git, but hash-check the same direct binary used by prep.
        let git_tool = Tool {
            sha256: format!("{:x}", Sha256::digest(host::read(&real_git).unwrap())),
            path: real_git,
        };
        let cargo = tool(tools.join("cargo"), "#!/bin/sh\nexit 0\n");
        let rustc = tool(tools.join("rustc"), "#!/bin/sh\nexit 0\n");
        let bun = tool(tools.join("bun"), "#!/bin/sh\nexit 0\n");
        let mirrors = scratch.join("mirrors");
        host::create_dir_all(&mirrors).unwrap();
        // Production keeps staging's prep folders at the state root and the
        // engine's dependency mirrors one level down, in the instance folder.
        let staging = Staging::new(
            scratch.join("state"),
            scratch.join("state/macos"),
            mirrors,
            Tools {
                cargo,
                rustc,
                bun,
                git: git_tool,
            },
        )
        .unwrap();
        let source = scratch.join("source");
        host::create_dir_all(&source).unwrap();
        git(&source, &["init"]);
        Self {
            scratch,
            staging,
            source,
        }
    }
    fn request(&self) -> Run {
        let (commit, tree) = commit(&self.source);
        let repository = "/Users/motor/project";
        let mirror = self.staging.trees.mirror(repository);
        git(
            &self.source,
            &[
                "clone",
                "--mirror",
                self.source.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        Run {
            return_paths: vec![],
            return_max_bytes: motor_protocol::RETURN_MAX_BYTES,
            return_chunked: false,
            gate_job: false,
            network: None,
            platform: Some(motor_protocol::Platform::Macos),
            workspace_kind: None,
            job_id: uuid::Uuid::now_v7(),
            workspace_key: repository.into(),
            repository_root: repository.into(),
            cwd: repository.into(),
            command: "true".into(),
            env: BTreeMap::new(),
            weight_hint: None,
            timeout: None,
            queue_wait_limit_s: 300,
            snapshot_commit: commit.clone(),
            tree_hash: tree,
            integration_tip: commit.clone(),
            siblings: vec![],
            bundles: vec![],
            git_dependencies: vec![],
            base_commit: Some(commit),
        }
    }
}

pub(crate) fn capture_finished_workspace(
    config: &crate::engine::Config,
    trees: &Trees,
    request: &Run,
    workspace: PathBuf,
) {
    capture_finished_workspace_after_stop(config, trees, request, workspace, || {});
}

pub(crate) fn capture_finished_workspace_after_stop(
    config: &crate::engine::Config,
    trees: &Trees,
    request: &Run,
    workspace: PathBuf,
    after_stop: impl FnOnce(),
) {
    let runtime = &config.macos_runtime;
    let entry = runtime
        .begin(&config.state_root, request.job_id, &request.workspace_key)
        .unwrap();
    // No VM is started by these tests; model the stop proof produced by the
    // execution worker before it scans and releases the staged tree.
    {
        let mut owned = entry.owned.lock().unwrap();
        owned.record.stop_proven = true;
        lifecycle::Runtime::save(&config.state_root, &owned.record).unwrap();
    }
    after_stop();
    let tree = config
        .state_root
        .join("jobs")
        .join(request.job_id.to_string());
    let staged = Prepared {
        cargo_home: tree.join("cargo-home"),
        tree,
        workspace,
        siblings: vec![],
        prepared_javascript_directories: vec![],
        warnings: String::new(),
        source_files: vec![],
    };
    execution::capture_changes(runtime, trees, &entry, request, &staged);
    execution::capture_returns(runtime, trees, &entry, request, &staged, true);
    runtime.finish(&config.state_root, &entry);
    assert!(!staged.tree.exists());
}

#[test]
fn caller_paths_are_strict_and_never_touched() {
    let f = Fixture::new();
    let mut r = f.request();
    for path in [
        "Users/a/r",
        "/Users/a/../r",
        "/Users/./r",
        "/Users//r",
        "/Users/a/r/",
        "/tmp/r",
        "/Users/a/a b",
        "",
    ] {
        r.cwd = path.into();
        assert!(validate_paths(&r)
            .unwrap_err()
            .to_string()
            .contains("macos_path_invalid"));
    }
    r.cwd = r.workspace_key.clone();
    let caller = f.scratch.join("caller-must-not-exist");
    // A scratch directory under /Users is a valid logical root on macOS.
    // Keep the caller path invalid independently of the scratch location.
    r.workspace_key = format!("{}/./caller-must-not-exist", f.scratch.display());
    r.repository_root = r.workspace_key.clone();
    r.cwd = r.workspace_key.clone();
    assert!(f
        .staging
        .prepare(&r, Cancellation::default())
        .err()
        .expect("invalid caller path must be refused before staging")
        .to_string()
        .contains("macos_path_invalid"));
    assert!(!caller.exists());
    assert!(!f.staging.state.join("jobs").exists());
}

#[test]
fn sibling_alias_collisions_are_refused_before_preparation() {
    let mut f = Fixture::new();
    let mut request = f.request();
    request.workspace_key = "/Users/motor/worktrees/project".into();
    request.cwd = request.workspace_key.clone();
    // Invalid tools must never be reached when the destination plan is refused.
    f.staging.tools.cargo.path = f.scratch.join("missing-cargo");
    for (paths, left, right) in [
        (
            vec!["/Users/motor/project"],
            "/Users/motor/worktrees/project",
            "/Users/motor/worktrees/project",
        ),
        (
            vec!["/Users/motor/shared", "/Users/motor/worktrees/shared"],
            "/Users/motor/worktrees/shared",
            "/Users/motor/worktrees/shared",
        ),
        (
            vec!["/Users/motor/shared", "/Users/other/shared"],
            "/Users/motor/worktrees/shared",
            "/Users/motor/worktrees/shared",
        ),
        (
            vec![
                "/Users/motor/shared",
                "/Users/motor/worktrees/shared/nested",
            ],
            "/Users/motor/worktrees/shared/nested",
            "/Users/motor/worktrees/shared",
        ),
        (
            vec!["/Users/motor/shared", "/Users/other/SHARED"],
            "/Users/motor/worktrees/shared",
            "/Users/motor/worktrees/SHARED",
        ),
    ] {
        request.siblings = paths
            .into_iter()
            .map(|path| motor_protocol::SiblingSnapshot {
                canonical_path: path.into(),
                commit: request.snapshot_commit.clone(),
                tree_hash: request.tree_hash.clone(),
                base_commit: None,
            })
            .collect();
        let error = f
            .staging
            .prepare(&request, Cancellation::default())
            .err()
            .expect("colliding aliases must be refused")
            .to_string();
        assert!(error.contains("overlapping share destinations"), "{error}");
        assert!(error.contains(&format!("{left} and {right}")), "{error}");
        assert!(!f.staging.state.join("jobs").exists());
        assert!(!f.staging.state.join("prep").exists());
    }
}

#[test]
fn sibling_aliases_count_toward_the_boot_map_limit_before_preparation() {
    let mut f = Fixture::new();
    let mut request = f.request();
    request.workspace_key = "/Users/motor/worktrees/project".into();
    request.cwd = request.workspace_key.clone();
    let sibling = motor_protocol::SiblingSnapshot {
        canonical_path: String::new(),
        commit: request.snapshot_commit.clone(),
        tree_hash: request.tree_hash.clone(),
        base_commit: None,
    };
    f.staging.tools.cargo.path = f.scratch.join("missing-cargo");
    for (aliased, adjacent) in [(31, 0), (30, 2), (0, 62)] {
        request.siblings = (0..aliased)
            .map(|i| format!("/Users/motor/sibling-{i}"))
            .chain((0..adjacent).map(|i| format!("/Users/motor/worktrees/adjacent-{i}")))
            .map(|canonical_path| motor_protocol::SiblingSnapshot {
                canonical_path,
                ..sibling.clone()
            })
            .collect();
        validate_paths(&request).unwrap();
        request.siblings.push(motor_protocol::SiblingSnapshot {
            canonical_path: "/Users/motor/worktrees/one-too-many".into(),
            ..sibling.clone()
        });
        let error = f
            .staging
            .prepare(&request, Cancellation::default())
            .err()
            .expect("oversized share maps must be refused")
            .to_string();
        assert!(error.contains("62 sibling share destinations"), "{error}");
        assert!(error.contains("including aliases"), "{error}");
        assert!(!f.staging.state.join("jobs").exists());
        assert!(!f.staging.state.join("prep").exists());
    }
}

#[test]
fn workspace_changes_compare_macos_staging_with_the_callers_snapshot() {
    let f = Fixture::new();
    write(&f.source.join("source"), "committed\n");
    write(&f.source.join(".gitignore"), "target/\n");
    let mut request = f.request();
    write(&f.source.join("source"), "caller edit\n");
    write(&f.source.join("caller-new"), "caller addition\n");
    std::fs::File::create(f.source.join("large-caller-input"))
        .unwrap()
        .set_len(64 * 1024 * 1024 + 1)
        .unwrap();
    git(&f.source, &["-c", "core.bigFileThreshold=1", "add", "."]);
    git(
        &f.source,
        &[
            "-c",
            "user.name=ck-motor",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "ck-motor snapshot",
        ],
    );
    request.snapshot_commit = git(&f.source, &["rev-parse", "HEAD"]);
    request.tree_hash = git(&f.source, &["rev-parse", "HEAD^{tree}"]);
    let mirror = f.staging.trees.mirror(&request.repository_root);
    git(
        &mirror,
        &[
            "fetch",
            f.source.to_str().unwrap(),
            "HEAD:refs/snapshots/test",
        ],
    );
    let staged = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    assert_eq!(
        staged.workspace,
        f.staging
            .state
            .join("jobs")
            .join(request.job_id.to_string())
            .join("Users/motor/project")
    );
    // The guest checkout cannot resolve the blob through its own Git metadata.
    host::rename(staged.workspace.join(".git"), f.scratch.join("guest-git")).unwrap();
    write(&staged.workspace.join(".git"), "gitdir: missing\n");
    let changes = || {
        f.staging.trees.changes_for_guest(
            &staged.workspace,
            &staged.prepared_javascript_directories,
            &request,
        )
    };
    assert_eq!(changes().unwrap(), Vec::<String>::new());
    write(&staged.workspace.join("source"), "job edit\n");
    write(&staged.workspace.join("job-new"), "job addition\n");
    write(&staged.workspace.join("target/output"), "ignored\n");
    host::remove_file(staged.workspace.join("large-caller-input")).unwrap();
    let mut edited = changes().unwrap();
    edited.sort();
    assert_eq!(edited, ["job-new", "large-caller-input", "source"]);

    request.base_commit = None;
    let mut legacy = f
        .staging
        .trees
        .changes_for_guest(&staged.workspace, &[], &request)
        .unwrap();
    legacy.sort();
    assert_eq!(legacy, edited);
}

#[test]
fn workspace_changes_require_a_stopped_vm_and_survive_tree_cleanup() {
    let f = Fixture::new();
    write(&f.source.join("source"), "committed\n");
    let request = f.request();
    let config = crate::engine::Config::new(&f.staging.state, "macos");
    let runtime = &config.macos_runtime;
    let entry = runtime
        .begin(&config.state_root, request.job_id, &request.workspace_key)
        .unwrap();
    let staged = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    write(&staged.workspace.join("source"), "job edit\n");
    write(&staged.workspace.join("new"), "job addition\n");
    execution::capture_changes(runtime, &f.staging.trees, &entry, &request, &staged);
    assert!(runtime.take_changes(request.job_id).is_none());

    entry.owned.lock().unwrap().record.stop_proven = true;
    execution::capture_changes(runtime, &f.staging.trees, &entry, &request, &staged);
    runtime.finish(&config.state_root, &entry);
    assert!(!staged.tree.exists());
    assert!(runtime.entry(request.job_id).is_none());
    let mut changes = runtime.take_changes(request.job_id).unwrap();
    changes.sort();
    assert_eq!(changes, ["new", "source"]);
    assert!(runtime.take_changes(request.job_id).is_none());
}

#[test]
fn workspace_changes_failed_macos_scan_is_unavailable_not_empty() {
    let f = Fixture::new();
    let request = f.request();
    let config = crate::engine::Config::new(&f.staging.state, "macos");
    let runtime = &config.macos_runtime;
    let entry = runtime
        .begin(&config.state_root, request.job_id, &request.workspace_key)
        .unwrap();
    let staged = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    entry.owned.lock().unwrap().record.stop_proven = true;
    host::remove_dir_all(&staged.workspace).unwrap();
    execution::capture_changes(runtime, &f.staging.trees, &entry, &request, &staged);
    assert!(runtime.take_changes(request.job_id).is_none());
}

#[test]
fn workspace_changes_ignore_guest_git_config_filters_hooks_and_gitdir_links() {
    let f = Fixture::new();
    write(&f.source.join("source"), "committed\n");
    write(&f.source.join(".gitattributes"), "source filter=hostile\n");
    let request = f.request();
    let staged = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    let marker = f.scratch.join("host-code-executed");
    let hooks = f.scratch.join("hostile-hooks");
    host::create_dir_all(&hooks).unwrap();
    tool(
        hooks.join("post-index-change"),
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    );
    let include = f.scratch.join("guest-include");
    write(
        &include,
        &format!(
            "[filter \"hostile\"]\nclean = touch '{}'; cat\n",
            marker.display()
        ),
    );
    let config = staged.workspace.join(".git/config");
    let original = host::read_to_string(&config).unwrap();
    write(
        &config,
        &format!(
            "{original}\n[include]\npath = {}\n[core]\nfsmonitor = touch '{}'\nhooksPath = {}\n",
            include.display(),
            marker.display(),
            hooks.display()
        ),
    );
    // Equal-size edits make Git hash the file instead of reporting a size-only
    // change without consulting the clean filter.
    write(&staged.workspace.join("source"), "job edit!\n");
    let scan = || {
        f.staging
            .trees
            .changes_for_guest(&staged.workspace, &[], &request)
            .unwrap()
    };
    assert_eq!(scan(), ["source"]);
    assert!(
        !marker.exists(),
        "the host must not execute guest Git configuration"
    );

    let host_metadata = f.scratch.join("host-git-metadata");
    host::rename(staged.workspace.join(".git"), &host_metadata).unwrap();
    symlink(&host_metadata, staged.workspace.join(".git")).unwrap();
    assert_eq!(scan(), ["source"]);
    host::remove_file(staged.workspace.join(".git")).unwrap();
    write(
        &staged.workspace.join(".git"),
        &format!("gitdir: {}\n", host_metadata.display()),
    );
    assert_eq!(scan(), ["source"]);
    assert!(!marker.exists());
    let durable = f
        .staging
        .trees
        .state
        .join("jobs")
        .join(request.job_id.to_string());
    assert!(
        host::read_dir(durable).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_str()
            .unwrap()
            .starts_with("change-scan-")),
        "private scan metadata is removed after use"
    );
}

#[test]
fn workspace_changes_do_not_enter_guest_submodule_metadata() {
    let f = Fixture::new();
    let module = f.source.join("module");
    host::create_dir_all(&module).unwrap();
    git(&module, &["init"]);
    write(&module.join("source"), "submodule\n");
    commit(&module);
    let request = f.request();
    let marker = f.scratch.join("submodule-code-executed");
    write(
        &module.join(".git/config"),
        &format!(
            "[core]\nrepositoryformatversion = 0\nfsmonitor = touch '{}'\n",
            marker.display()
        ),
    );
    let error = f
        .staging
        .trees
        .changes_for_guest(&f.source, &[], &request)
        .unwrap_err();
    assert!(error.to_string().contains("guest submodule metadata"));
    assert!(!marker.exists());
}

fn linked_snapshot_ancestor(relative: bool, nested: bool) {
    let f = Fixture::new();
    let directory = if nested { "target/sub" } else { "src" };
    let name = format!("{directory}/file");
    write(&f.source.join(&name), "committed\n");
    let mut request = f.request();
    write(&f.source.join(&name), "caller edit\n");
    (request.snapshot_commit, request.tree_hash) = commit(&f.source);
    let mirror = f.staging.trees.mirror(&request.repository_root);
    git(&mirror, &["fetch", f.source.to_str().unwrap(), "HEAD"]);

    let sentinel = f.scratch.join("sentinel");
    write(&sentinel.join("file"), "caller edit\n");
    host::rename(f.source.join(directory), f.source.join("moved")).unwrap();
    let target = if relative {
        PathBuf::from(if nested {
            "../../sentinel"
        } else {
            "../sentinel"
        })
    } else {
        sentinel.clone()
    };
    symlink(target, f.source.join(directory)).unwrap();
    let scan = || {
        let mut changes = f
            .staging
            .trees
            .changes_for_guest(&f.source, &[], &request)
            .unwrap();
        changes.sort();
        changes
    };
    let expected = scan();
    assert!(expected.contains(&name), "{expected:?}");
    write(&sentinel.join("file"), "different\n");
    assert_eq!(scan(), expected);
    // A dangling ancestor link must not reveal whether its target exists.
    host::remove_dir_all(&sentinel).unwrap();
    assert_eq!(scan(), expected);
}

#[test]
fn workspace_changes_do_not_follow_absolute_snapshot_ancestors() {
    linked_snapshot_ancestor(false, false);
}

#[test]
fn workspace_changes_do_not_follow_relative_snapshot_ancestors() {
    linked_snapshot_ancestor(true, false);
}

#[test]
fn workspace_changes_do_not_follow_nested_snapshot_ancestors() {
    linked_snapshot_ancestor(true, true);
}

#[test]
fn workspace_changes_gitlink_probe_does_not_follow_ancestors() {
    let f = Fixture::new();
    let module = f.source.join("src/module");
    host::create_dir_all(&module).unwrap();
    git(&module, &["init"]);
    write(&module.join("file"), "module\n");
    commit(&module);
    let request = f.request();
    let sentinel = f.scratch.join("sentinel");
    host::create_dir_all(sentinel.join("module")).unwrap();
    host::rename(f.source.join("src"), f.source.join("moved")).unwrap();
    symlink(&sentinel, f.source.join("src")).unwrap();
    let scan = || {
        f.staging
            .trees
            .changes_for_guest(&f.source, &[], &request)
            .unwrap_err()
            .to_string()
    };
    let expected = scan();
    assert!(expected.contains("guest submodule metadata"), "{expected}");
    write(&sentinel.join("module/.git"), "host metadata\n");
    assert_eq!(scan(), expected);
    host::remove_dir_all(&sentinel).unwrap();
    assert_eq!(scan(), expected);
}

#[test]
fn workspace_changes_prune_only_results_without_a_live_job() {
    let runtime = lifecycle::Runtime::default();
    let live = uuid::Uuid::now_v7();
    let abandoned = uuid::Uuid::now_v7();
    runtime.record_changes(live, vec!["source".into()]);
    runtime.record_changes(abandoned, vec![]);
    let motor_protocol::Frame::Run(mut request) = serde_json::from_str(include_str!(
        "../../../../test-vectors/exec-remote-v1/frames/run.json"
    ))
    .unwrap() else {
        unreachable!()
    };
    request.return_paths = vec![format!("{}/out", request.workspace_key)];
    runtime.record_returns(
        live,
        crate::return_paths::unread(&request, Path::new("/unused")),
    );
    runtime.record_returns(
        abandoned,
        crate::return_paths::unread(&request, Path::new("/unused")),
    );
    runtime.prune_finished(&BTreeSet::from([live]));
    assert_eq!(runtime.take_changes(live), Some(vec!["source".into()]));
    assert!(runtime.take_changes(abandoned).is_none());
    assert!(runtime.take_returns(live).is_some());
    assert!(runtime.take_returns(abandoned).is_none());
}

#[test]
fn mirrored_path_mapping_and_symlinked_ancestor_are_nofollow() {
    let f = Fixture::new();
    write(&f.source.join("hello"), "snapshot");
    let r = f.request();
    let outside = f.scratch.join("sentinel");
    host::create_dir_all(&outside).unwrap();
    write(&outside.join("marker"), "unchanged");
    let canonical = f.staging.state.join("canonical");
    host::create_dir_all(&canonical).unwrap();
    symlink(&outside, canonical.join("Users")).unwrap();
    assert!(f.staging.prepare(&r, Cancellation::default()).is_err());
    assert_eq!(
        host::read_to_string(outside.join("marker")).unwrap(),
        "unchanged"
    );
    assert_eq!(host::read_dir(&outside).unwrap().count(), 1);
    host::remove_file(canonical.join("Users")).unwrap();
    let mut r = r;
    r.job_id = uuid::Uuid::now_v7();
    let prepared = f.staging.prepare(&r, Cancellation::default()).unwrap();
    assert_eq!(
        prepared.workspace,
        prepared.tree.join("Users/motor/project")
    );
    assert_eq!(
        host::read_to_string(prepared.workspace.join("hello")).unwrap(),
        "snapshot"
    );
    assert!(!prepared
        .workspace
        .join(".git/objects/info/alternates")
        .exists());
    assert_eq!(
        git(&prepared.workspace, &["log", "-1", "--format=%H"]),
        r.snapshot_commit
    );
}

#[test]
fn preflight_rejects_sources_before_fetch_and_never_publishes() {
    for (file, text, source) in [
        ("Cargo.lock", "[[package]]\nname='bad'\nversion='1.0.0'\nsource='git+file:///state/canonical/private#abc'\n", "git+file:///state/canonical/private"),
        ("Cargo.lock", "[[package]]\nname='bad'\nversion='1.0.0'\nsource='registry+https://evil.invalid/index'\n", "registry+https://evil.invalid/index"),
        ("package.json", r#"{"dependencies":{"bad":"git+file:///state/canonical"}}"#, "git+file:///state/canonical"),
        ("package.json", r#"{"dependencies":{"bad":"file:/Users/private"}}"#, "/Users/private"),
        ("package.json", r#"{"dependencies":{"bad":"file:../../../../outside"}}"#, "outside"),
        ("Cargo.toml", "[dependencies]\nbad={path='/Users/private'}\n", "/Users/private"),
        ("bun.lock", r#"{"packages":{"bad":["bad@1.0.0","file:///state/canonical",{},"sha512-x"]}}"#, "file:///state/canonical"),
        ("package.json", r#"{"workspaces":["/state/canonical/*"]}"#, "/state/canonical/*"),
        ("package.json", r#"{"workspaces":["../../../../outside/*"]}"#, "outside/*"),
        ("Cargo.toml", "[workspace]\nmembers=['../../../../outside/*']\n", "outside/*"),
    ] {
        let mut f = Fixture::new(); let marker = f.scratch.join("fetch-ran");
        f.staging.tools.cargo = tool(f.scratch.join("tools/cargo"), &format!("#!/bin/sh\ntouch '{}'\n", marker.display()));
        f.staging.tools.bun = tool(f.scratch.join("tools/bun"), &format!("#!/bin/sh\ntouch '{}'\n", marker.display()));
        if file == "bun.lock" { write(&f.source.join("package.json"), "{}"); }
        write(&f.source.join(file), text); let r = f.request();
        let error = f.staging.prepare(&r, Cancellation::default()).err().unwrap().to_string();
        assert!(error.contains(source), "{error}"); assert!(!marker.exists());
        let job = f.staging.state.join("jobs").join(r.job_id.to_string());
        assert!(!job.join("cargo-home").exists());
        assert!(!job.join("Users/motor/project/node_modules").exists());
    }
}

#[test]
fn preflight_accepts_catalogs_and_ignores_manifests_the_build_does_not_read() {
    let mut f = Fixture::new();
    f.staging.tools.cargo = tool(f.scratch.join("tools/cargo"), "#!/bin/sh\n");
    f.staging.tools.bun = tool(f.scratch.join("tools/bun"), "#!/bin/sh\n");
    for (path, text) in [
        (
            "package.json",
            r#"{"workspaces":{"packages":["packages/*"],"catalog":{"react":"^19.0.0"},"catalogs":{"old":{"react":"^18.0.0"}}}}"#,
        ),
        (
            "packages/app/package.json",
            r#"{"name":"app","dependencies":{"react":"catalog:"},"devDependencies":{"react-old":"catalog:old"}}"#,
        ),
        (
            "bun.lock",
            r#"{"workspaces":{"":{},"packages/app":{"name":"app","dependencies":{"react":"catalog:"}}},"packages":{"react":["react@19.0.0","",{},"sha512-x"]}}"#,
        ),
        (
            "Cargo.toml",
            "[workspace]\nmembers=['crates/*']\nexclude=['crates/template']\n",
        ),
        ("Cargo.lock", "version=4\n"),
        (
            "crates/lib/Cargo.toml",
            "[package]\nname='lib'\nversion='0.1.0'\n",
        ),
        ("crates/template/Cargo.toml", "name = {{crate_name}}"),
        ("templates/web/package.json", "{{name}}"),
        (
            "templates/other/package.json",
            r#"{"dependencies":{"x":"file:../../../../outside"}}"#,
        ),
        ("templates/other/bun.lockb", "binary"),
    ] {
        write(&f.source.join(path), text);
    }
    let prepared = f
        .staging
        .prepare(&f.request(), Cancellation::default())
        .unwrap();
    assert_eq!(prepared.warnings, "");
}

#[test]
fn bun_lockfiles_without_a_package_json_do_not_refuse_the_job() {
    for (lockfile, text) in [("bun.lockb", "binary"), ("bun.lock", "not a lockfile")] {
        let mut f = Fixture::new();
        let marker = f.scratch.join("bun-ran");
        f.staging.tools.bun = tool(
            f.scratch.join("tools/bun"),
            &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        );
        write(&f.source.join(lockfile), text);
        let prepared = f
            .staging
            .prepare(&f.request(), Cancellation::default())
            .unwrap();
        assert_eq!(prepared.warnings, "", "{lockfile}");
        assert!(!marker.exists(), "{lockfile}");
    }
}

#[test]
fn preflight_checks_every_manifest_the_build_reads() {
    let outside = r#"{"dependencies":{"x":"file:../../../../../outside"}}"#;
    let crate_outside =
        "[package]\nname='x'\nversion='0.1.0'\n[dependencies]\nx={path='../../../../../outside'}\n";
    for (files, expected) in [
        (
            &[
                ("package.json", r#"{"workspaces":["packages/*"]}"#),
                ("packages/app/package.json", outside),
            ][..],
            "outside",
        ),
        (
            &[
                ("package.json", r#"{"dependencies":{"a":"file:a"}}"#),
                ("a/package.json", r#"{"dependencies":{"b":"link:../b/c"}}"#),
                ("b/c/package.json", outside),
            ],
            "outside",
        ),
        (
            &[("package.json", r#"{"catalog":{"x":"git+file:///private"}}"#)],
            "git+file:///private",
        ),
        (
            &[
                ("package.json", "{}"),
                ("bun.lock", r#"{"packages":{"x":["x@catalog:","",{},""]}}"#),
            ],
            "catalog:",
        ),
        (
            &[
                ("package.json", r#"{"workspaces":["packages/*"]}"#),
                ("packages/app/package.json", "{{name}}"),
            ],
            "packages/app/package.json",
        ),
        (
            &[
                ("Cargo.toml", "[workspace]\nmembers=['crates/*']\n"),
                ("crates/lib/Cargo.toml", crate_outside),
            ],
            "outside",
        ),
        (
            &[
                (
                    "Cargo.toml",
                    "[package]\nname='r'\nversion='0.1.0'\n[dependencies]\na={path='own/a'}\n",
                ),
                (
                    "own/a/Cargo.toml",
                    "[package]\nname='a'\nversion='0.1.0'\n[dependencies]\nx={workspace=true}\n",
                ),
                (
                    "own/Cargo.toml",
                    "[workspace.dependencies]\nx={path='../../../../../outside'}\n",
                ),
            ],
            "outside",
        ),
    ] {
        let mut f = Fixture::new();
        let marker = f.scratch.join("fetch-ran");
        let script = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        f.staging.tools.cargo = tool(f.scratch.join("tools/cargo"), &script);
        f.staging.tools.bun = tool(f.scratch.join("tools/bun"), &script);
        for (path, text) in files {
            write(&f.source.join(path), text);
        }
        let error = f
            .staging
            .prepare(&f.request(), Cancellation::default())
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(expected), "{expected}: {error}");
        assert!(!marker.exists(), "{expected}");
    }
}

/// The disk opens the named folder, so without its own check the package manager
/// would read a manifest that nobody looked at.
#[cfg(target_os = "macos")]
#[test]
fn preflight_refuses_folders_spelled_differently_and_checks_members_in_any_spelling() {
    let outside = r#"{"dependencies":{"x":"file:../../../../../outside"}}"#;
    let crate_outside =
        "[package]\nname='x'\nversion='0.1.0'\n[dependencies]\nx={path='../../../../../outside'}\n";
    let spelled = "spelled differently on disk";
    for (files, expected) in [
        (
            [
                (
                    "Cargo.toml",
                    "[package]\nname='r'\nversion='0.1.0'\n[dependencies]\nx={path='DEP'}\n",
                ),
                ("dep/Cargo.toml", crate_outside),
            ],
            spelled,
        ),
        (
            [
                (
                    "Cargo.toml",
                    "[package]\nname='r'\nversion='0.1.0'\n[dependencies]\nx={path='DEP.rs'}\n",
                ),
                ("dep.rs/Cargo.toml", crate_outside),
            ],
            spelled,
        ),
        (
            [
                ("Cargo.toml", "[workspace]\nmembers=['CRATES/*']\n"),
                ("crates/a/Cargo.toml", crate_outside),
            ],
            spelled,
        ),
        (
            [
                (
                    "Cargo.toml",
                    "[workspace]\nmembers=['crates/*/SUB']\nexclude=['crates/a/sub']\n",
                ),
                ("crates/a/sub/Cargo.toml", crate_outside),
            ],
            "outside",
        ),
        (
            [
                ("package.json", r#"{"dependencies":{"a":"file:A"}}"#),
                ("a/package.json", outside),
            ],
            spelled,
        ),
        (
            [
                ("package.json", r#"{"workspaces":["PACKAGES/*"]}"#),
                ("packages/app/package.json", "{}"),
            ],
            spelled,
        ),
        // Bun's member manifests are checked before the root. A bad member
        // must still be found when the pattern spells its parent differently.
        (
            [
                ("package.json", r#"{"workspaces":["PACKAGES/*"]}"#),
                ("packages/app/package.json", outside),
            ],
            "out-of-tree local dependency",
        ),
        (
            [
                ("package.json", r#"{"workspaces":["packages/*/SUB"]}"#),
                ("packages/a/sub/package.json", outside),
            ],
            "outside",
        ),
    ] {
        let mut f = Fixture::new();
        let marker = f.scratch.join("installer-ran");
        let script = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        f.staging.tools.cargo = tool(f.scratch.join("tools/cargo"), &script);
        f.staging.tools.bun = tool(f.scratch.join("tools/bun"), &script);
        for (path, text) in files {
            write(&f.source.join(path), text);
        }
        assert!(
            f.source.join(files[1].0.to_uppercase()).exists(),
            "this test needs a disk that ignores case"
        );
        let error = f
            .staging
            .prepare(&f.request(), Cancellation::default())
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(expected), "{}: {error}", files[0].1);
        assert!(!marker.exists(), "{}: installer ran", files[0].1);
    }
}

#[test]
fn nested_cargo_project_with_an_unreadable_manifest_is_not_fetched() {
    let mut f = Fixture::new();
    let marker = f.scratch.join("fetch-ran");
    f.staging.tools.cargo = tool(
        f.scratch.join("tools/cargo"),
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    );
    write(
        &f.source.join("templates/tool/Cargo.toml"),
        "name = {{crate_name}}",
    );
    write(&f.source.join("templates/tool/Cargo.lock"), "version=4\n");
    let prepared = f
        .staging
        .prepare(&f.request(), Cancellation::default())
        .unwrap();
    assert_eq!(
        prepared.warnings,
        "warning: nested Cargo fetch skipped because of a Cargo.toml that can't be read in \"/Users/motor/project/templates/tool\"\n",
    );
    assert!(!marker.exists());
}

#[test]
fn prep_copies_only_allowlisted_inputs_and_disables_scripts() {
    let mut f = Fixture::new();
    let marker = f.scratch.join("marker");
    write(
        &f.source.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='0.1.0'\n",
    );
    write(&f.source.join("Cargo.lock"), "version=4\n");
    write(
        &f.source.join("src/lib.rs"),
        "compile_error!(\"must not compile\");",
    );
    for name in [
        ".cargo/config.toml",
        ".cargo/config",
        "rust-toolchain.toml",
        "rust-toolchain",
        ".npmrc",
        "bunfig.toml",
    ] {
        write(&f.source.join(name), &format!("touch {}", marker.display()));
    }
    write(
        &f.source.join("package.json"),
        &format!(
            r#"{{"scripts":{{"install":"touch {}"}}}}"#,
            marker.display()
        ),
    );
    write(
        &f.source.join("bun.lock"),
        "{\"lockfileVersion\":1,\"workspaces\":{},\"packages\":{},}",
    );
    let cargo_script = r#"#!/bin/sh
set -eu
[ "$1" = fetch ] && [ "$2" = --locked ]
[ -n "$RUSTC" ] && [ -z "${RUSTC_WRAPPER}" ] && [ -z "${CARGO_BUILD_RUSTC_WRAPPER}" ]
[ -z "${MACOS_POISON:-}" ]
manifest="$4"; root="${manifest%/Cargo.toml}"
[ ! -e "$root/.cargo/config.toml" ] && [ ! -e "$root/.cargo/config" ]
[ ! -e "$root/rust-toolchain.toml" ] && [ ! -e "$root/rust-toolchain" ]
[ ! -e "$root/.npmrc" ] && [ ! -e "$root/bunfig.toml" ]
[ ! -s "$root/src/lib.rs" ]
mkdir -p "$CARGO_HOME/registry/cache"
printf fetched > "$CARGO_HOME/registry/cache/demo"
"#;
    f.staging.tools.cargo = tool(f.scratch.join("tools/cargo"), cargo_script);
    f.staging.tools.bun = tool(f.scratch.join("tools/bun"), "#!/bin/sh\nset -eu\n[ \"$*\" = 'install --frozen-lockfile --ignore-scripts' ]\nmkdir -p node_modules packages/a/node_modules\nprintf installed > node_modules/demo\nprintf nested > packages/a/node_modules/demo\n");
    let r = f.request();
    let prepared = f.staging.prepare(&r, Cancellation::default()).unwrap();
    assert!(!marker.exists());
    assert_eq!(
        host::read_to_string(prepared.cargo_home.join("registry/cache/demo")).unwrap(),
        "fetched"
    );
    assert_eq!(
        host::read_to_string(prepared.workspace.join("node_modules/demo")).unwrap(),
        "installed"
    );
    assert_eq!(
        host::read_to_string(prepared.workspace.join("packages/a/node_modules/demo")).unwrap(),
        "nested"
    );
    let mut directories = prepared.prepared_javascript_directories.clone();
    directories.sort();
    assert_eq!(directories, [PathBuf::new(), PathBuf::from("packages/a")]);
    assert_eq!(
        f.staging
            .trees
            .changes_for_request(
                &prepared.workspace,
                &prepared.prepared_javascript_directories,
                Some(&r),
            )
            .unwrap(),
        Vec::<String>::new()
    );
    assert!(!f
        .staging
        .state
        .join("canonical/Users/motor/project/node_modules")
        .exists());
}

#[test]
fn escaping_install_link_refuses_all_publication() {
    for (target, installation) in [
        ("/outside", "node_modules"),
        ("../../../../../../outside", "node_modules"),
        ("/outside", "packages/a/node_modules"),
    ] {
        let mut f = Fixture::new();
        write(&f.source.join("package.json"), "{}");
        f.staging.tools.bun = tool(
            f.scratch.join("tools/bun"),
            &format!(
                "#!/bin/sh\nmkdir -p '{installation}'\nln -s '{target}' '{installation}/escape'\n"
            ),
        );
        let r = f.request();
        let error = f
            .staging
            .prepare(&r, Cancellation::default())
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("node_modules/escape"), "{error}");
        let job = f.staging.state.join("jobs").join(r.job_id.to_string());
        assert!(!job.join("cargo-home").exists());
        assert!(!job.join("Users/motor/project/node_modules").exists());
        assert!(!job.join("Users/motor/project").join(installation).exists());
    }
}

#[test]
fn pinned_tools_are_checked_on_every_prep_and_install_warnings_name_package() {
    let mut f = Fixture::new();
    write(&f.source.join("package.json"), "{}");
    f.staging.tools.bun = tool(
        f.scratch.join("tools/bun"),
        "#!/bin/sh\necho 'failed to fetch named-package' >&2\nexit 1\n",
    );
    let r = f.request();
    let warnings = f
        .staging
        .prepare(&r, Cancellation::default())
        .unwrap()
        .warnings;
    assert!(warnings.contains("named-package"), "{warnings}");
    host::set_permissions(
        &f.staging.tools.bun.path,
        host::Permissions::from_mode(0o700),
    )
    .unwrap();
    host::write(&f.staging.tools.bun.path, "#!/bin/sh\nexit 0\n").unwrap();
    let mut r = r;
    r.job_id = uuid::Uuid::now_v7();
    assert!(f
        .staging
        .prepare(&r, Cancellation::default())
        .err()
        .unwrap()
        .to_string()
        .contains("hash mismatch"));
    assert!(!f
        .staging
        .state
        .join("jobs")
        .join(r.job_id.to_string())
        .exists());
}

/// Declares the sibling `/Users/motor/sibling` for `request` from the files.
fn add_sibling(f: &Fixture, request: &mut Run, files: &[(&str, &str)]) {
    let source = f.scratch.join("sibling");
    for (path, text) in files {
        write(&source.join(path), text);
    }
    git(&source, &["init"]);
    let (commit, tree_hash) = commit(&source);
    let canonical_path = "/Users/motor/sibling";
    let mirror = f.staging.trees.mirror(canonical_path);
    git(
        &source,
        &[
            "clone",
            "--mirror",
            source.to_str().unwrap(),
            mirror.to_str().unwrap(),
        ],
    );
    request.siblings.push(motor_protocol::SiblingSnapshot {
        canonical_path: canonical_path.into(),
        commit,
        tree_hash,
        base_commit: None,
    });
}

#[test]
fn failed_bun_install_warns_and_publishes_nothing_of_that_root() {
    let mut f = Fixture::new();
    write(&f.source.join("package.json"), "{}");
    write(&f.source.join("bun.lock"), "{}");
    // The failed root leaves partial packages at its top and in a member, and
    // prints a byte that is not UTF-8.
    f.staging.tools.bun = tool(
        f.scratch.join("tools/bun"),
        r#"#!/bin/sh
set -eu
mkdir -p node_modules packages/a/node_modules
echo partial > node_modules/marker
echo partial > packages/a/node_modules/marker
case "$PWD" in
    */sibling) exit 0 ;;
esac
printf 'bun install\n\377\nerror: patch file not found\n' >&2
exit 1
"#,
    );
    let mut request = f.request();
    add_sibling(&f, &mut request, &[("package.json", "{}")]);
    let prepared = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    assert_eq!(
        prepared.warnings,
        "warning: JavaScript install failed for \"/Users/motor/project\" using \"bun.lock\"; \
         running without installed dependencies: dependency preparation failed (exit status: 1): \
         bun install | \u{fffd} | error: patch file not found\n",
    );
    assert!(prepared.workspace.join("package.json").is_file());
    assert!(!prepared.workspace.join("node_modules").exists());
    assert!(!prepared.workspace.join("packages").exists());
    assert!(prepared.prepared_javascript_directories.is_empty());
    let sibling = &prepared.siblings[0].1;
    assert!(sibling.join("node_modules/marker").is_file());
    assert!(sibling.join("packages/a/node_modules/marker").is_file());
}

#[test]
fn cancelled_bun_install_is_still_refused() {
    let mut f = Fixture::new();
    write(&f.source.join("package.json"), "{}");
    let started = f.scratch.join("bun-started");
    f.staging.tools.bun = tool(
        f.scratch.join("tools/bun"),
        &format!(
            "#!/bin/sh\nmkdir node_modules\ntouch '{}'\nexec sleep 1000\n",
            started.display()
        ),
    );
    let request = f.request();
    let cancel = Cancellation::default();
    let error = std::thread::scope(|scope| {
        let worker = scope.spawn(|| f.staging.prepare(&request, cancel.clone()));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !started.exists() && !worker.is_finished() && Instant::now() < deadline {
            std::thread::park_timeout(Duration::from_millis(10));
        }
        cancel.cancel();
        worker.join().unwrap().err().unwrap().to_string()
    });
    assert!(started.exists(), "{error}");
    assert!(error.contains("cancelled"), "{error}");
    let job = f
        .staging
        .state
        .join("jobs")
        .join(request.job_id.to_string());
    assert!(!job.join("Users/motor/project/node_modules").exists());
}

#[test]
fn prep_copies_named_patch_files_without_following_links_or_leaving_the_root() {
    let mut f = Fixture::new();
    let outside = f.scratch.join("outside.patch");
    write(&outside, "outside");
    for path in [
        "patches/@scope%2Fnamed@1.0.0.patch",
        "patches/unnamed.patch",
        "patches/folder.patch/file",
        "real/through-link.patch",
        "lock-only.diff",
        "yarn.lock",
        ".env",
        ".npmrc",
        "target/built.patch",
    ] {
        write(&f.source.join(path), path);
    }
    symlink(&outside, f.source.join("patches/link.patch")).unwrap();
    symlink("unnamed.patch", f.source.join("patches/inner-link.patch")).unwrap();
    symlink("real", f.source.join("linked")).unwrap();
    let named: BTreeMap<_, _> = [
        "./patches/@scope%2Fnamed@1.0.0.patch",
        "patches/missing.patch",
        "patches/folder.patch",
        "patches/link.patch",
        "patches/inner-link.patch",
        "linked/through-link.patch",
        "patches/../patches/unnamed.patch",
        "../sibling/sibling.patch",
        outside.to_str().unwrap(),
        "yarn.lock",
        ".env",
        ".npmrc",
        "target/built.patch",
        "",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, path)| (format!("dep-{i}@1.0.0"), path))
    .collect();
    write(
        &f.source.join("package.json"),
        &serde_json::json!({ "patchedDependencies": named }).to_string(),
    );
    write(
        &f.source.join("bun.lock"),
        "{\n  // Bun writes comments and trailing commas.\n  \"patchedDependencies\": {\n    \"dep@1.0.0\": \"lock-only.diff\",\n  },\n}\n",
    );
    f.staging.tools.bun = tool(
        f.scratch.join("tools/bun"),
        "#!/bin/sh\nset -eu\nfound=$(find . ! -type d | LC_ALL=C sort)\nmkdir node_modules\necho \"$found\" > node_modules/found\ncp patches/@scope*.patch node_modules/\n",
    );
    let mut request = f.request();
    add_sibling(&f, &mut request, &[("sibling.patch", "sibling")]);
    let prepared = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    assert_eq!(prepared.warnings, "");
    let modules = prepared.workspace.join("node_modules");
    assert_eq!(
        host::read_to_string(modules.join("found")).unwrap(),
        "./bun.lock\n./lock-only.diff\n./package.json\n./patches/@scope%2Fnamed@1.0.0.patch\n",
    );
    assert_eq!(
        host::read_to_string(modules.join("@scope%2Fnamed@1.0.0.patch")).unwrap(),
        "patches/@scope%2Fnamed@1.0.0.patch",
    );
}

#[test]
fn prep_timeout_and_cancel_kill_the_entire_process_group() {
    for cancelled in [false, true] {
        let scratch = ScratchDir::new("prep-group-ready");
        let pids = scratch.join("pids");
        let helper = tool(
            scratch.join("helper"),
            &format!(
                "#!/bin/sh\nsleep 1000 &\necho $$ $! > '{}.tmp'\nmv '{}.tmp' '{}'\nwait\n",
                pids.display(),
                pids.display(),
                pids.display()
            ),
        );
        let mut command = Command::new(&helper.path);
        let cancellation = Cancellation::default();
        let mut recorded = None;
        let error = process::wait_after_ready(&mut command, || {
            let until = Instant::now() + Duration::from_secs(10);
            loop {
                match host::read_to_string(&pids) {
                    Ok(text) => {
                        let ids = text
                            .split_whitespace()
                            .map(str::parse::<libc::pid_t>)
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(invalid)?;
                        if ids.len() != 2 {
                            return Err(invalid("prep child published an incomplete PID marker"));
                        }
                        if !ids
                            .iter()
                            .all(|pid| *pid > 1 && unsafe { libc::kill(*pid, 0) } == 0)
                        {
                            return Err(invalid(
                                "prep ready barrier did not identify live processes",
                            ));
                        }
                        recorded = Some(ids);
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                if Instant::now() >= until {
                    return Err(invalid("prep child never reached its ready barrier"));
                }
                std::thread::park_timeout(Duration::from_millis(10));
            }
            // This tests the shared production monitor/Group drop, not whether
            // git/materialization happened to finish inside a two-second budget.
            if cancelled {
                cancellation.cancel();
            }
            Ok(Control {
                cancel: cancellation,
                deadline: Instant::now()
                    + if cancelled {
                        Duration::from_secs(10)
                    } else {
                        Duration::from_millis(100)
                    },
            })
        })
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(if cancelled { "cancelled" } else { "timed out" }),
            "{error}"
        );
        for pid in recorded.expect("the process must be running before its monitor is tested") {
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                #[cfg(target_os = "linux")]
                let alive = alive
                    && !host::read_to_string(format!("/proc/{pid}/stat"))
                        .is_ok_and(|s| s.contains(") Z "));
                if !alive {
                    break;
                }
                assert!(Instant::now() < until, "prep process {pid} remains");
                std::thread::park_timeout(Duration::from_millis(10));
            }
        }
    }
}

#[test]
fn whole_prep_deadline_can_expire_before_fetch_process_starts() {
    let mut f = Fixture::new();
    write(&f.source.join("package.json"), "{}");
    let marker = f.scratch.join("fetch-started");
    f.staging.tools.bun = tool(
        f.scratch.join("tools/bun"),
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    );
    let request = f.request();
    let error = f
        .staging
        .prepare_with_timeout(
            &request,
            Cancellation::default(),
            Duration::ZERO,
            go_modules::prepare,
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("timed out"));
    assert!(!marker.exists());
}

#[test]
fn concurrent_sibling_versions_survive_canonical_and_cache_eviction() {
    let mut f = Fixture::new();
    write(&f.source.join("hello"), "workspace");
    let mut one = f.request();
    let mut two = one.clone();
    two.job_id = uuid::Uuid::now_v7();
    one.workspace_key = "/Users/motor/w1".into();
    one.cwd = one.workspace_key.clone();
    two.workspace_key = "/Users/motor/w2".into();
    two.cwd = two.workspace_key.clone();
    let source = f.scratch.join("sibling");
    host::create_dir_all(&source).unwrap();
    git(&source, &["init"]);
    let mut snapshots = Vec::new();
    for version in ["c1", "c2"] {
        write(&source.join("content"), version);
        write(
            &source.join("Cargo.toml"),
            "[package]\nname='sibling'\nversion='0.1.0'\n",
        );
        write(
            &source.join("Cargo.lock"),
            &format!("# {version}\nversion=4\n"),
        );
        write(&source.join("package.json"), "{}");
        write(
            &source.join("bun.lock"),
            &format!("{{\"lockfileVersion\":1,\"version\":\"{version}\"}}"),
        );
        snapshots.push(commit(&source));
    }
    let logical = "/Users/motor/sibling";
    let mirror = f.staging.trees.mirror(logical);
    git(
        &source,
        &[
            "clone",
            "--mirror",
            source.to_str().unwrap(),
            mirror.to_str().unwrap(),
        ],
    );
    for (r, (commit, tree)) in [&mut one, &mut two].into_iter().zip(snapshots) {
        r.siblings.push(motor_protocol::SiblingSnapshot {
            canonical_path: logical.into(),
            commit,
            tree_hash: tree,
            base_commit: None,
        });
    }
    f.staging.tools.cargo = tool(f.scratch.join("tools/cargo"), "#!/bin/sh\nset -eu\nroot=\"${4%/Cargo.toml}\"\nmkdir -p \"$CARGO_HOME/registry/cache\"\ncat \"$root/Cargo.lock\" > \"$CARGO_HOME/registry/cache/version\"\n");
    f.staging.tools.bun = tool(
        f.scratch.join("tools/bun"),
        "#!/bin/sh\nset -eu\nmkdir node_modules\ncat bun.lock > node_modules/version\n",
    );
    let stop = AtomicBool::new(false);
    let (a, b) = std::thread::scope(|scope| {
        let eviction = scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                f.staging
                    .evict_canonical(logical, Cancellation::default())
                    .unwrap();
                f.staging.evict_prep(Cancellation::default()).unwrap();
                std::thread::park_timeout(Duration::from_millis(2));
            }
        });
        let a = scope.spawn(|| f.staging.prepare(&one, Cancellation::default()).unwrap());
        let b = scope.spawn(|| f.staging.prepare(&two, Cancellation::default()).unwrap());
        let a = a.join().unwrap();
        let b = b.join().unwrap();
        stop.store(true, Ordering::Release);
        eviction.join().unwrap();
        (a, b)
    });
    for (job, expected) in [(&a, "c1"), (&b, "c2")] {
        let sibling = &job.siblings[0].1;
        assert_eq!(
            host::read_to_string(sibling.join("content")).unwrap(),
            expected
        );
        assert!(host::read_to_string(sibling.join("node_modules/version"))
            .unwrap()
            .contains(expected));
        assert!(
            host::read_to_string(job.cargo_home.join("registry/cache/version"))
                .unwrap()
                .contains(expected)
        );
        assert!(!sibling.join(".git/objects/info/alternates").exists());
    }
    // Guest writes, including Git execution hooks, never return to canonical or another job.
    let sentinel = f.scratch.join("outside-sentinel");
    write(&sentinel, "intact");
    write(
        &a.workspace.join(".git/config"),
        "[core]\nfsmonitor = /outside/marker\n",
    );
    symlink(&sentinel, a.workspace.join("target")).unwrap();
    f.staging.remove_job_trees(one.job_id).unwrap();
    assert_eq!(host::read_to_string(sentinel).unwrap(), "intact");
    assert_eq!(
        host::read_to_string(b.siblings[0].1.join("content")).unwrap(),
        "c2"
    );
}

fn installed_tool(
    name: &str,
    path: &std::ffi::OsStr,
    home: Option<&std::ffi::OsStr>,
    install: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let mut dirs: Vec<_> = std::env::split_paths(path).collect();
    dirs.extend(install.map(|p| Path::new(p).join("bin")));
    dirs.extend(home.map(|p| {
        Path::new(p).join(if name == "bun" {
            ".bun/bin"
        } else {
            ".cargo/bin"
        })
    }));
    dirs.into_iter().map(|p| p.join(name)).find(|p| {
        host::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

fn real_tool(name: &str) -> Result<Tool, String> {
    let rust = matches!(name, "cargo" | "rustc");
    let executable = if rust { "rustup" } else { name };
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME");
    let install = std::env::var_os(if rust { "CARGO_HOME" } else { "BUN_INSTALL" });
    let binary = installed_tool(executable, &path_env, home.as_deref(), install.as_deref())
        .ok_or_else(|| format!("{executable} not found in PATH or its user install directory"))?;
    // Pin standalone binaries because rustup proxies need the caller's home
    // and toolchain selection, which staging's cleared environment omits.
    let path = if rust {
        let output = Command::new(binary)
            .args(["which", name])
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "rustup which {name}: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        PathBuf::from(
            String::from_utf8(output.stdout)
                .map_err(|e| e.to_string())?
                .trim(),
        )
    } else {
        binary
    };
    let path = host::canonicalize(path).map_err(|e| e.to_string())?;
    Ok(Tool {
        sha256: format!("{:x}", Sha256::digest(host::read(&path).unwrap())),
        path,
    })
}

fn real_tools<const N: usize>(test: &str, names: [&str; N]) -> Option<[Tool; N]> {
    let tools = names
        .into_iter()
        .map(|name| {
            real_tool(name).map_err(|error| format!("required tool {name} is unavailable: {error}"))
        })
        .collect::<Result<Vec<_>, _>>();
    match tools {
        Ok(tools) => tools.try_into().ok(),
        Err(error) => {
            // Direct stderr also stays visible under libtest's output capture.
            writeln!(std::io::stderr().lock(), "SKIP {test}: {error}").unwrap();
            None
        }
    }
}

#[test]
fn real_tool_discovery_checks_user_install_when_path_omits_it() {
    let scratch = ScratchDir::new("macos-tool-discovery");
    for (name, relative) in [("bun", ".bun/bin"), ("rustup", ".cargo/bin")] {
        let directory = scratch.join(relative);
        host::create_dir_all(&directory).unwrap();
        let binary = directory.join(name);
        tool(binary.clone(), "#!/bin/sh\nexit 0\n");
        let path = std::env::join_paths([scratch.join("empty-path")]).unwrap();
        assert_eq!(
            installed_tool(name, &path, Some(scratch.as_os_str()), None),
            Some(binary)
        );
        assert!(installed_tool(name, &path, None, None).is_none());
        assert_eq!(
            installed_tool(name, &path, None, directory.parent().map(Path::as_os_str)),
            Some(directory.join(name))
        );
    }
}

#[test]
fn real_cargo_and_bun_ignore_hostile_config_and_lifecycle_scripts() {
    let Some([cargo, rustc, bun]) = real_tools(
        "real_cargo_and_bun_ignore_hostile_config_and_lifecycle_scripts",
        ["cargo", "rustc", "bun"],
    ) else {
        return;
    };
    let mut f = Fixture::new();
    f.staging.tools.cargo = cargo;
    f.staging.tools.rustc = rustc;
    f.staging.tools.bun = bun;
    let marker = f.scratch.join("hostile-marker");
    let provider = f.scratch.join("credential-provider");
    tool(
        provider.clone(),
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    );
    write(&f.source.join(".cargo/config.toml"), &format!("[registry]\nglobal-credential-providers = ['{}']\n[registries.crates-io]\ncredential-provider = '{}'\n", provider.display(), provider.display()));
    write(
        &f.source.join("Cargo.toml"),
        "[package]\nname='safe-prep'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &f.source.join("Cargo.lock"),
        "version=4\n[[package]]\nname='safe-prep'\nversion='0.1.0'\n",
    );
    write(
        &f.source.join("src/lib.rs"),
        "compile_error!(\"prep must not compile caller code\");",
    );
    write(
        &f.source.join("package.json"),
        &format!(
            r#"{{"name":"safe-prep","scripts":{{"preinstall":"touch {}","install":"touch {}","postinstall":"touch {}"}}}}"#,
            marker.display(),
            marker.display(),
            marker.display()
        ),
    );
    // Generate a real frozen lock using trusted inputs; no dependency or registry is needed.
    let output = Command::new(&f.staging.tools.bun.path)
        .args(["install", "--ignore-scripts"])
        .current_dir(&f.source)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let r = f.request();
    f.staging.prepare(&r, Cancellation::default()).unwrap();
    assert!(!marker.exists());
}

#[test]
fn real_bun_installs_a_patched_package_with_its_patch_applied() {
    let test = "real_bun_installs_a_patched_package_with_its_patch_applied";
    let Some([bun]) = real_tools(test, ["bun"]) else {
        return;
    };
    let mut f = Fixture::new();
    f.staging.tools.bun = bun;
    // Bun uses an unpacked package it finds in its cache under this name, so
    // the install needs no registry.
    let cached = f.staging.state.join("prep-bun/patched-dep@1.0.0@@@1");
    write(
        &cached.join("package.json"),
        r#"{"name":"patched-dep","version":"1.0.0"}"#,
    );
    write(&cached.join("index.js"), "module.exports = \"original\";\n");
    let patch = "patches/@scope%2Fpatched-dep@1.0.0.patch";
    write(
        &f.source.join(patch),
        "diff --git a/index.js b/index.js\nindex 0000000..1111111 100644\n--- a/index.js\n+++ b/index.js\n@@ -1 +1 @@\n-module.exports = \"original\";\n+module.exports = \"patched\";\n",
    );
    let dependencies = serde_json::json!({ "patched-dep": "1.0.0" });
    let patched = serde_json::json!({ "patched-dep@1.0.0": patch });
    write(
        &f.source.join("package.json"),
        &serde_json::json!({
            "name": "consumer",
            "dependencies": dependencies,
            "patchedDependencies": patched,
        })
        .to_string(),
    );
    write(
        &f.source.join("bun.lock"),
        &serde_json::json!({
            "lockfileVersion": 1,
            "workspaces": {"": {"name": "consumer", "dependencies": dependencies}},
            "patchedDependencies": patched,
            "packages": {
                "patched-dep": [
                    "patched-dep@1.0.0", "", {}, format!("sha512-{}==", "A".repeat(86)),
                ],
            },
        })
        .to_string(),
    );
    let prepared = f
        .staging
        .prepare(&f.request(), Cancellation::default())
        .unwrap();
    assert_eq!(prepared.warnings, "");
    assert_eq!(
        host::read_to_string(prepared.workspace.join("node_modules/patched-dep/index.js")).unwrap(),
        "module.exports = \"patched\";\n",
    );
}

#[test]
fn bundled_private_commit_with_unreachable_url_preps_offline_and_missing_commit_refuses() {
    check_bundled_private_commit(
        Path::new(""),
        "bundled_private_commit_with_unreachable_url_preps_offline_and_missing_commit_refuses",
    );
}

#[test]
fn nested_workspace_prefetches_bundled_git_dependency_for_offline_check() {
    check_bundled_private_commit(
        Path::new("spikes/trial"),
        "nested_workspace_prefetches_bundled_git_dependency_for_offline_check",
    );
}

#[test]
fn nested_cargo_fetch_failure_warns_and_keeps_staging() {
    let mut f = Fixture::new();
    for directory in ["", "fixtures/broken", "fixtures/working", "target/ignored"] {
        write(
            &f.source.join(directory).join("Cargo.toml"),
            "[workspace]\n",
        );
        write(&f.source.join(directory).join("Cargo.lock"), "version=4\n");
    }
    write(
        &f.source.join("fixtures/lock-only/Cargo.lock"),
        "version=4\n",
    );
    write(
        &f.source.join("fixtures/manifest-only/Cargo.toml"),
        "[workspace]\n",
    );
    f.staging.tools.cargo = tool(
        f.scratch.join("tools/cargo"),
        r#"#!/bin/sh
set -eu
[ "$1 $2 $3" = 'fetch --locked --manifest-path' ]
mkdir -p "$CARGO_HOME/registry/cache"
cache="$CARGO_HOME/registry/cache/fetch-order"
case "$4" in
    */project/Cargo.toml) echo root >> "$cache" ;;
    */fixtures/broken/Cargo.toml) echo broken >> "$cache"; exit 1 ;;
    */fixtures/working/Cargo.toml) echo working >> "$cache" ;;
    *) exit 1 ;;
esac
"#,
    );
    let prepared = f
        .staging
        .prepare(&f.request(), Cancellation::default())
        .unwrap();
    assert_eq!(
        prepared.warnings,
        "warning: nested Cargo fetch failed in \"/Users/motor/project/fixtures/broken\"\n",
    );
    assert_eq!(
        host::read_to_string(prepared.cargo_home.join("registry/cache/fetch-order")).unwrap(),
        "root\nbroken\nworking\n",
    );
}

/// Stages a root and two nested Cargo graphs with a fake Cargo whose fetches
/// fill the shared Cargo home with checkouts, some used and some not, and
/// whose metadata lists the used ones next to paths that must be ignored.
/// Returns the job's Cargo home.
fn stage_cargo_checkouts(f: &mut Fixture, root_metadata_fails: bool) -> PathBuf {
    for directory in ["", "fixtures/broken", "fixtures/working"] {
        write(
            &f.source.join(directory).join("Cargo.toml"),
            "[workspace]\n",
        );
        write(&f.source.join(directory).join("Cargo.lock"), "version=4\n");
    }
    let outside = f.scratch.join("outside");
    write(&outside.join("Cargo.toml"), "runner file");
    let root_metadata = if root_metadata_fails {
        "exit 1".to_owned()
    } else {
        format!(
            r#"printf '{{"packages":[%s,%s,%s,%s,%s,%s]}}' \
                "$(package used-1/rev1/Cargo.toml)" \
                "$(package used-1/rev1/inner/Cargo.toml)" \
                "$(package link-5/rev5/Cargo.toml)" \
                "$(package ../../../outside/Cargo.toml)" \
                "$(git_package "$CARGO_HOME/git/db/used-1/Cargo.toml")" \
                "$(git_package '{}')""#,
            outside.join("Cargo.toml").display()
        )
    };
    f.staging.tools.cargo = tool(
        f.scratch.join("tools/cargo"),
        &format!(
            r#"#!/bin/sh
set -eu
checkout() {{
    mkdir -p "$CARGO_HOME/git/checkouts/$1"
    echo "$1" > "$CARGO_HOME/git/checkouts/$1/Cargo.toml"
}}
git_package() {{
    printf '{{"source":"git+https://example.invalid/dep","manifest_path":"%s"}}' "$1"
}}
package() {{
    git_package "$CARGO_HOME/git/checkouts/$1"
}}
case "$1 $2 $3 $4" in
    'fetch --locked --manifest-path '*/project/Cargo.toml)
        checkout used-1/rev1
        checkout unused-2/rev2
        mkdir -p "$CARGO_HOME/git/db/used-1" "$CARGO_HOME/git/checkouts/link-5"
        ln -s '{outside}' "$CARGO_HOME/git/checkouts/link-5/rev5" ;;
    'fetch --locked --manifest-path '*/fixtures/working/Cargo.toml) checkout nested-3/rev3 ;;
    'fetch --locked --manifest-path '*/fixtures/broken/Cargo.toml) checkout broken-4/rev4; exit 1 ;;
    'metadata --locked --manifest-path '*)
        [ "$5 $6 $7" = '--offline --format-version 1' ]
        case "$4" in
            */project/Cargo.toml) {root_metadata} ;;
            */fixtures/working/Cargo.toml) printf '{{"packages":[%s,%s]}}' \
                "$(package nested-3/rev3/Cargo.toml)" \
                "$(printf '{{"source":null,"manifest_path":"%s"}}' "$CARGO_HOME/git/checkouts/unused-2/rev2/Cargo.toml")" ;;
            *) exit 1 ;;
        esac ;;
    *) exit 1 ;;
esac
"#,
            outside = outside.display()
        ),
    );
    let prepared = f
        .staging
        .prepare(&f.request(), Cancellation::default())
        .unwrap();
    assert_eq!(
        prepared.warnings,
        "warning: nested Cargo fetch failed in \"/Users/motor/project/fixtures/broken\"\n",
    );
    assert!(prepared.cargo_home.join("git/db/used-1").is_dir());
    prepared.cargo_home
}

#[test]
fn job_cargo_home_gets_only_the_git_checkouts_its_graphs_use() {
    let mut f = Fixture::new();
    let cargo_home = stage_cargo_checkouts(&mut f, false);
    let checkouts = cargo_home.join("git/checkouts");
    for used in ["used-1/rev1", "nested-3/rev3"] {
        assert_eq!(
            host::read_to_string(checkouts.join(used).join("Cargo.toml")).unwrap(),
            format!("{used}\n")
        );
    }
    // Unlisted, listed only by a failed nested graph, a symlink, or outside
    // the checkouts: none of these reach the job.
    let mut names: Vec<_> = host::read_dir(&checkouts)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["nested-3", "used-1"]);
}

#[test]
fn failed_checkout_listing_copies_every_checkout() {
    let mut f = Fixture::new();
    let cargo_home = stage_cargo_checkouts(&mut f, true);
    let checkouts = cargo_home.join("git/checkouts");
    for checkout in [
        "used-1/rev1",
        "unused-2/rev2",
        "nested-3/rev3",
        "broken-4/rev4",
    ] {
        assert!(
            checkouts.join(checkout).join("Cargo.toml").is_file(),
            "{checkout}"
        );
    }
    assert!(host::symlink_metadata(checkouts.join("link-5/rev5"))
        .unwrap()
        .is_symlink());
}

#[test]
fn nested_package_inside_enclosing_workspace_is_not_fetched() {
    let mut f = Fixture::new();
    let package = "[package]\nname = \"patched\"\nversion = \"0.1.0\"\n";
    // A vendored crate inside the root workspace keeps its upstream lockfile;
    // a nested folder declaring its own workspace is a separate root.
    for (directory, manifest) in [
        ("", "[workspace]\n"),
        ("vendor/patched", package),
        ("spikes/own", "[workspace]\n"),
        ("spikes/own/vendor/inner", package),
    ] {
        write(&f.source.join(directory).join("Cargo.toml"), manifest);
        write(&f.source.join(directory).join("Cargo.lock"), "version=4\n");
    }
    f.staging.tools.cargo = tool(
        f.scratch.join("tools/cargo"),
        r#"#!/bin/sh
set -eu
# Record fetches only; listing checkouts afterwards is not a fetch.
[ "$1" = fetch ] || exit 1
mkdir -p "$CARGO_HOME/registry/cache"
cache="$CARGO_HOME/registry/cache/fetch-order"
case "$4" in
    */project/Cargo.toml) echo root >> "$cache" ;;
    */spikes/own/Cargo.toml) echo own >> "$cache" ;;
    *) echo "unexpected $4" >> "$cache"; exit 1 ;;
esac
"#,
    );
    let prepared = f
        .staging
        .prepare(&f.request(), Cancellation::default())
        .unwrap();
    assert_eq!(prepared.warnings, "");
    assert_eq!(
        host::read_to_string(prepared.cargo_home.join("registry/cache/fetch-order")).unwrap(),
        "root\nown\n",
    );
}

#[test]
fn nested_package_without_enclosing_workspace_is_fetched() {
    let mut f = Fixture::new();
    let package = |name: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    for (directory, name) in [("", "root"), ("tools/standalone", "standalone")] {
        write(&f.source.join(directory).join("Cargo.toml"), &package(name));
        write(&f.source.join(directory).join("Cargo.lock"), "version=4\n");
    }
    f.staging.tools.cargo = tool(
        f.scratch.join("tools/cargo"),
        r#"#!/bin/sh
set -eu
# Record fetches only; listing checkouts afterwards is not a fetch.
[ "$1" = fetch ] || exit 1
mkdir -p "$CARGO_HOME/registry/cache"
cache="$CARGO_HOME/registry/cache/fetch-order"
case "$4" in
    */project/Cargo.toml) echo root >> "$cache" ;;
    */tools/standalone/Cargo.toml) echo standalone >> "$cache" ;;
    *) exit 1 ;;
esac
"#,
    );
    let prepared = f
        .staging
        .prepare(&f.request(), Cancellation::default())
        .unwrap();
    assert_eq!(
        host::read_to_string(prepared.cargo_home.join("registry/cache/fetch-order")).unwrap(),
        "root\nstandalone\n",
    );
}

#[test]
fn bun_sees_root_git_alias_after_nested_cargo_fetch() {
    let mut f = Fixture::new();
    let private = f.scratch.join("private");
    host::create_dir_all(&private).unwrap();
    git(&private, &["init"]);
    let url = "https://127.0.0.1:1/never-contact/private";
    let [root_oid, nested_oid] = ["", "nested"].map(|directory| {
        write(&private.join("README"), directory);
        let (oid, _) = commit(&private);
        import_private_commit(&f, &private, url, &oid);
        let workspace = f.source.join(directory);
        write(&workspace.join("Cargo.toml"), "[workspace]\n");
        write(
            &workspace.join("Cargo.lock"),
            &format!("version=4\n[[package]]\nname='private-pkg'\nversion='0.1.0'\nsource='git+{url}?branch=shared#{oid}'\n"),
        );
        oid
    });
    let mirror = f.staging.trees.dependency_mirror(url);
    let branch = format!(
        "git --git-dir='{}' rev-parse refs/heads/shared",
        mirror.display()
    );
    f.staging.tools.cargo = tool(
        f.scratch.join("tools/cargo"),
        &format!(
            r#"#!/bin/sh
set -eu
oid=$({branch})
case "$4" in
    */project/Cargo.toml) [ "$oid" = '{root_oid}' ] ;;
    */nested/Cargo.toml) [ "$oid" = '{nested_oid}' ]; touch "$HOME/nested-fetched" ;;
    *) exit 1 ;;
esac
"#
        ),
    );
    write(&f.source.join("package.json"), "{}");
    f.staging.tools.bun = tool(
        f.scratch.join("tools/bun"),
        &format!("#!/bin/sh\nset -eu\ntest -f \"$HOME/nested-fetched\"\ntest \"$({branch})\" = '{root_oid}'\n"),
    );
    let mut request = f.request();
    request
        .git_dependencies
        .push(motor_protocol::GitDependency {
            url: url.into(),
            commits: vec![root_oid, nested_oid],
            bundle: None,
        });
    let prepared = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    assert!(prepared.warnings.is_empty());
}

fn check_bundled_private_commit(workspace_subdir: &Path, test: &str) {
    let Some([cargo, rustc]) = real_tools(test, ["cargo", "rustc"]) else {
        return;
    };
    let mut f = Fixture::new();
    f.staging.tools.cargo = cargo;
    f.staging.tools.rustc = rustc;
    if !workspace_subdir.as_os_str().is_empty() {
        write(
            &f.source.join("Cargo.toml"),
            "[workspace]\nresolver='2'\n[package]\nname='root'\nversion='0.1.0'\nedition='2021'\n",
        );
        write(
            &f.source.join("Cargo.lock"),
            "version=4\n[[package]]\nname='root'\nversion='0.1.0'\n",
        );
        write(&f.source.join("src/lib.rs"), "");
    }
    let consumer = f.source.join(workspace_subdir);
    let private = f.scratch.join("private");
    host::create_dir_all(&private).unwrap();
    git(&private, &["init"]);
    write(
        &private.join("Cargo.toml"),
        "[package]\nname='private-pkg'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(&private.join("src/lib.rs"), "pub fn dependency() {}\n");
    let (oid, _) = commit(&private);
    let url = "https://127.0.0.1:1/never-contact/private";
    write(&consumer.join("Cargo.toml"), &format!("[workspace]\nresolver='2'\n[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nprivate-pkg={{git='{url}',rev='{oid}'}}\n"));
    write(
        &consumer.join("src/lib.rs"),
        "pub fn consumer() { private_pkg::dependency(); }\n",
    );
    write(&consumer.join("Cargo.lock"), &format!("version=4\n[[package]]\nname='consumer'\nversion='0.1.0'\ndependencies=['private-pkg']\n[[package]]\nname='private-pkg'\nversion='0.1.0'\nsource='git+{url}?rev={oid}#{oid}'\n"));
    let mut r = f.request();
    r.git_dependencies.push(motor_protocol::GitDependency {
        url: url.into(),
        commits: vec![oid.clone()],
        bundle: None,
    });
    let error = f
        .staging
        .prepare(&r, Cancellation::default())
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains(url) && error.contains(&oid), "{error}");
    assert!(!f.staging.state.join("prep-cargo").exists());
    import_private_commit(&f, &private, url, &oid);
    r.job_id = uuid::Uuid::now_v7();
    // A checkout left in the shared Cargo home by an earlier job must not be
    // copied into this job, which shows the real `cargo metadata` listing chose
    // the checkouts rather than staging falling back to copying them all.
    write(
        &f.staging
            .state
            .join("prep-cargo/git/checkouts/unrelated-0/0000000/Cargo.toml"),
        "",
    );
    let prepared = f.staging.prepare(&r, Cancellation::default()).unwrap();
    assert!(!prepared
        .cargo_home
        .join("git/checkouts/unrelated-0")
        .exists());
    // The resulting job cache is sufficient even after both host-only caches disappear.
    f.staging.evict_prep(Cancellation::default()).unwrap();
    let mut cmd = Command::new(&f.staging.tools.cargo.path);
    cmd.env("CARGO_HOME", &prepared.cargo_home)
        .env("RUSTC", &f.staging.tools.rustc.path)
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "")
        .args(["check", "--locked", "--offline"])
        .current_dir(prepared.workspace.join(workspace_subdir));
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(prepared.cargo_home.join("git/checkouts").is_dir());
}

fn import_private_commit(f: &Fixture, private: &Path, url: &str, oid: &str) {
    let reference = format!("refs/ck-motor/dep/{oid}");
    git(private, &["update-ref", &reference, oid]);
    let upload = f.scratch.join(format!("upload-{oid}"));
    host::create_dir_all(&upload).unwrap();
    let bundle = upload.join("0");
    git(
        private,
        &["bundle", "create", bundle.to_str().unwrap(), &reference],
    );
    let bytes = host::read(&bundle).unwrap();
    let dependency = motor_protocol::GitDependency {
        url: url.into(),
        commits: vec![oid.into()],
        bundle: Some(motor_protocol::BundleManifest {
            index: 0,
            repository: url.into(),
            length: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        }),
    };
    let dependencies = &[dependency];
    f.staging
        .trees
        .validate_dependency_bundles(&upload, dependencies)
        .unwrap();
    f.staging
        .trees
        .import_dependencies(&upload, dependencies)
        .unwrap();
}

#[test]
fn ssh_git_source_with_bundled_commit_passes_preflight_and_password_is_refused() {
    let Some([cargo, rustc]) = real_tools(
        "ssh_git_source_with_bundled_commit_passes_preflight_and_password_is_refused",
        ["cargo", "rustc"],
    ) else {
        return;
    };
    // An ssh source with a username is only an identifier that Cargo rewrites
    // to the uploaded bundle's local mirror; a password must never reach the job.
    let mut f = Fixture::new();
    f.staging.tools.cargo = cargo;
    f.staging.tools.rustc = rustc;
    let private = f.scratch.join("private-ssh");
    host::create_dir_all(&private).unwrap();
    git(&private, &["init"]);
    write(
        &private.join("Cargo.toml"),
        "[package]\nname='private-pkg'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(&private.join("src/lib.rs"), "pub fn dependency() {}\n");
    let (oid, _) = commit(&private);
    let url = "ssh://git@127.0.0.1:1/never-contact/private";
    write(&f.source.join("Cargo.toml"), &format!("[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nprivate-pkg={{git='{url}',rev='{oid}'}}\n"));
    write(
        &f.source.join("src/lib.rs"),
        "pub fn consumer() { private_pkg::dependency(); }\n",
    );
    write(&f.source.join("Cargo.lock"), &format!("version=4\n[[package]]\nname='consumer'\nversion='0.1.0'\ndependencies=['private-pkg']\n[[package]]\nname='private-pkg'\nversion='0.1.0'\nsource='git+{url}?rev={oid}#{oid}'\n"));
    let mut r = f.request();
    r.git_dependencies.push(motor_protocol::GitDependency {
        url: url.into(),
        commits: vec![oid.clone()],
        bundle: None,
    });
    let reference = format!("refs/ck-motor/dep/{oid}");
    git(&private, &["update-ref", &reference, &oid]);
    let upload = f.scratch.join("upload-ssh");
    host::create_dir_all(&upload).unwrap();
    let bundle = upload.join("0");
    git(
        &private,
        &["bundle", "create", bundle.to_str().unwrap(), &reference],
    );
    let bytes = host::read(&bundle).unwrap();
    r.git_dependencies[0].bundle = Some(motor_protocol::BundleManifest {
        index: 0,
        repository: url.into(),
        length: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(&bytes)),
    });
    f.staging
        .trees
        .validate_dependency_bundles(&upload, &r.git_dependencies)
        .unwrap();
    f.staging
        .trees
        .import_dependencies(&upload, &r.git_dependencies)
        .unwrap();
    r.job_id = uuid::Uuid::now_v7();
    let prepared = f.staging.prepare(&r, Cancellation::default()).unwrap();
    assert!(prepared.cargo_home.join("git/checkouts").is_dir());
    for password_url in [
        "ssh://user:secret@127.0.0.1:1/never-contact/private",
        "https://user:secret@127.0.0.1:1/never-contact/private",
    ] {
        let g = Fixture::new();
        write(&g.source.join("Cargo.toml"), &format!("[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nprivate-pkg={{git='{password_url}',rev='{oid}'}}\n"));
        write(&g.source.join("Cargo.lock"), &format!("version=4\n[[package]]\nname='consumer'\nversion='0.1.0'\ndependencies=['private-pkg']\n[[package]]\nname='private-pkg'\nversion='0.1.0'\nsource='git+{password_url}?rev={oid}#{oid}'\n"));
        let r = g.request();
        let error = g
            .staging
            .prepare(&r, Cancellation::default())
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("unsupported"),
            "password URL was not refused: {error}"
        );
    }
}

#[test]
fn relative_install_links_and_symlinked_package_ancestors_stay_inside_job_tree() {
    let f = Fixture::new();
    let root = f.scratch.join("mirrored/Users/motor/main");
    let sibling = f.scratch.join("mirrored/Users/motor/sibling");
    write(&sibling.join("bin/run"), "binary");
    host::create_dir_all(root.join("node_modules/.bin")).unwrap();
    symlink("../../sibling", root.join("node_modules/sibling")).unwrap();
    symlink("../sibling/bin/run", root.join("node_modules/.bin/run")).unwrap();
    let roots = vec![root.clone(), sibling.clone()];
    preflight::validate_links(
        &root,
        &roots,
        &Control {
            cancel: Cancellation::default(),
            deadline: Instant::now() + PREP_TIMEOUT,
        },
    )
    .unwrap();
    host::remove_file(root.join("node_modules/sibling")).unwrap();
    symlink("/outside", root.join("node_modules/sibling")).unwrap();
    assert!(preflight::validate_links(
        &root,
        &roots,
        &Control {
            cancel: Cancellation::default(),
            deadline: Instant::now() + PREP_TIMEOUT
        }
    )
    .unwrap_err()
    .to_string()
    .contains("node_modules"));
}

#[test]
fn private_source_cannot_hide_behind_an_at_sign_in_bun_lock() {
    let f = Fixture::new();
    write(&f.source.join("package.json"), "{}");
    write(
        &f.source.join("bun.lock"),
        r#"{"packages":{"bad":["bad@git+file:///outside@1.0.0",{},""]}}"#,
    );
    let r = f.request();
    let error = f
        .staging
        .prepare(&r, Cancellation::default())
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("git+file:///outside@1.0.0"), "{error}");
    assert!(!f.staging.state.join("prep-bun").exists());
}

#[test]
fn cancelled_prep_never_publishes_and_mirror_lock_wait_is_interruptible() {
    let f = Fixture::new();
    write(
        &f.source.join("Cargo.toml"),
        "[package]\nname='locked'\nversion='0.1.0'\n",
    );
    let url = "https://private.invalid/repo";
    let oid = "a".repeat(40);
    write(
        &f.source.join("Cargo.lock"),
        &format!("[[package]]\nname='private'\nversion='0.1.0'\nsource='git+{url}#{oid}'\n"),
    );
    let mut request = f.request();
    request
        .git_dependencies
        .push(motor_protocol::GitDependency {
            url: url.into(),
            commits: vec![oid],
            bundle: None,
        });
    let cancelled = Cancellation::default();
    cancelled.cancel();
    assert!(f
        .staging
        .prepare(&request, cancelled)
        .err()
        .unwrap()
        .to_string()
        .contains("cancelled"));
    assert!(!f.staging.state.join("jobs").exists());
    let lock = f
        .staging
        .trees
        .dependency_lock(&f.staging.trees.dependency_mirror(url));
    let _held = lock.lock().unwrap();
    let cancel = Cancellation::default();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| f.staging.prepare(&request, cancel.clone()));
        let copied = f
            .staging
            .state
            .join("prep")
            .join(request.job_id.to_string())
            .join("Users/motor/project/Cargo.lock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !copied.exists() {
            assert!(Instant::now() < deadline);
            std::thread::park_timeout(Duration::from_millis(10));
        }
        let start = Instant::now();
        cancel.cancel();
        let error = worker.join().unwrap().err().unwrap().to_string();
        assert!(error.contains("cancelled"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(2));
    });
    assert!(!f.staging.state.join("prep-cargo").exists());
}

#[test]
fn binary_bun_lock_refusal_is_actionable_before_fetch() {
    let mut f = Fixture::new();
    let marker = f.scratch.join("must-not-fetch");
    f.staging.tools.bun = tool(
        f.scratch.join("tools/bun"),
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    );
    write(&f.source.join("package.json"), "{}");
    write(
        &f.source.join("bun.lockb"),
        "untrusted binary lockfile input",
    );
    let request = f.request();
    let error = f
        .staging
        .prepare(&request, Cancellation::default())
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("/Users/motor/project/bun.lockb"), "{error}");
    assert!(
        error.contains("bun install --save-text-lockfile"),
        "{error}"
    );
    assert!(error.contains("commit bun.lock"), "{error}");
    assert!(!marker.exists());
    let job = f
        .staging
        .state
        .join("jobs")
        .join(request.job_id.to_string());
    assert!(!job.join("cargo-home").exists());
    assert!(!job.join("Users/motor/project/node_modules").exists());
}

/// Job prep must read the same Git dependency mirrors the engine imports
/// bundles into and reports to clients; otherwise a client skips uploading a
/// commit the engine holds and prep then refuses it as missing.
#[test]
fn staging_reads_the_engines_git_dependency_mirrors() {
    let f = Fixture::new();
    let mut config = crate::engine::Config::new(f.scratch.join("root"), "macos");
    config.macos = Some(Arc::new(VmConfig {
        job_vms: 2,
        build_disk_reserve_gib: 128,
        image: "/image".into(),
        helper: "/helper".into(),
        tools: f.staging.tools.clone(),
        toolchain_version: "sealed".into(),
        hold_window: None,
    }));
    host::create_dir_all(config.state_dir().join("mirrors")).unwrap();
    let engine_trees = crate::workspace::Trees {
        mirrors: config.state_dir().join("mirrors"),
        state: config.state_dir(),
        compacting: Arc::default(),
        mirror_locks: std::sync::Mutex::new(std::collections::BTreeMap::new()),
    };
    let staging = lifecycle::staging(&config, engine_trees.mirrors.clone()).unwrap();
    let url = "ssh://git@github.com/cortexkit/avatar.git";
    assert_eq!(
        staging.trees.dependency_mirror(url),
        engine_trees.dependency_mirror(url)
    );
}

#[test]
fn disk_eviction_uses_canonical_workspace_and_prep_locks() {
    let f = Fixture::new();
    let request = f.request();
    let prepared = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    let mut config = crate::engine::Config::new(f.staging.state.clone(), "macos");
    config.free_space_probe = Arc::new(|_| Ok(30 << 30));
    config.macos = Some(Arc::new(VmConfig {
        job_vms: 2,
        build_disk_reserve_gib: 128,
        image: "/image".into(),
        helper: "/helper".into(),
        tools: f.staging.tools.clone(),
        toolchain_version: "sealed".into(),
        hold_window: None,
    }));
    let control = Control {
        cancel: Cancellation::default(),
        deadline: Instant::now() + PREP_TIMEOUT,
    };
    let path_lock = control
        .lock(&f.staging.path_lock(&request.workspace_key))
        .unwrap();
    let prep_lock = control.lock(&config.state_root.join("prep.lock")).unwrap();
    let entry = config
        .macos_runtime
        .begin(&config.state_root, request.job_id, &request.workspace_key)
        .unwrap();
    config
        .macos_runtime
        .workspace(&config.state_root, &entry)
        .unwrap();
    let canonical = config
        .state_root
        .join("canonical")
        .join(mapped(&request.workspace_key).unwrap());
    let store = config
        .state_root
        .join("targets")
        .join(lifecycle::image(&request.workspace_key));
    write_build_disk(&store, b"kept");
    let legacy = config
        .state_root
        .join("targets")
        .join(lifecycle::key(&request.workspace_key));
    host::create_dir_all(&legacy).unwrap();
    host::write(legacy.join("cached"), "whole").unwrap();
    assert!(evict(&config, f.staging.trees.mirrors.clone())
        .unwrap()
        .is_none());
    assert!(canonical.exists());
    assert!(store.exists());
    assert!(legacy.exists());
    assert!(config.state_root.join("prep-cargo").exists());
    // Controller guards explicitly unlock when dropped.
    drop(path_lock);
    drop(prep_lock);
    entry.owned.lock().unwrap().workspace_lock.take();
    assert!(canonical.join(".git").is_dir());
    // Git in the job must not list the `target` build-disk link as untracked.
    assert_eq!(
        std::fs::read_to_string(canonical.join(".git/info/exclude")).unwrap(),
        "/target\n"
    );
    evict(&config, f.staging.trees.mirrors.clone()).unwrap();
    assert!(!canonical.exists());
    assert!(!store.exists());
    assert!(!legacy.exists());
    assert!(!config.state_root.join("prep-cargo").exists());
    assert!(prepared.workspace.exists());
    config.free_space_probe = Arc::new(|_| Ok(19 << 30));
    assert!(evict(&config, f.staging.trees.mirrors.clone())
        .unwrap()
        .is_some());
}
#[test]
fn cross_job_poisoning_never_runs_guest_git_hooks_or_follows_guest_links() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let mut request = f.request();
    let config = crate::engine::Config::new(f.staging.state.clone(), "macos");
    let runtime = Runtime::default();
    let entry = runtime
        .begin(&config.state_root, request.job_id, &request.workspace_key)
        .unwrap();
    let first = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    let marker = f.scratch.join("marker");
    let sentinel = f.scratch.join("sentinel");
    host::create_dir(&sentinel).unwrap();
    host::write(sentinel.join("whole"), "unchanged").unwrap();
    let script = format!("#!/bin/sh\nprintf poisoned > '{}'\n", marker.display());
    let hook = first.workspace.join(".git/hooks/post-checkout");
    host::create_dir_all(hook.parent().unwrap()).unwrap();
    tool(hook, &script);
    host::write(
        first.workspace.join(".git/config"),
        format!(
            "[core]\nfsmonitor = sh -c 'printf poisoned > {}'\n",
            marker.display()
        ),
    )
    .unwrap();
    host::create_dir(first.workspace.join("node_modules")).unwrap();
    symlink(&config.state_root, first.workspace.join("node_modules/x")).unwrap();
    symlink(&sentinel, first.workspace.join("target")).unwrap();
    runtime.stop(&config.state_root, &entry).unwrap();
    // The job never got a build disk, so there is nothing to publish.
    assert!(execution::target_out(&config, &entry).is_err());
    entry.owned.lock().unwrap().record.stop_proven = true;
    runtime.finish(&config.state_root, &entry);
    request.job_id = uuid::Uuid::now_v7();
    let entry = runtime
        .begin(&config.state_root, request.job_id, &request.workspace_key)
        .unwrap();
    let second = f
        .staging
        .prepare(&request, Cancellation::default())
        .unwrap();
    execution::target_in(&second).unwrap();
    // The guest builds on its own build mount; the share holds only the link,
    // which cleanup removes without following.
    assert_eq!(
        std::fs::read_link(second.workspace.join("target")).unwrap(),
        Path::new(motor_macvm::BUILD_MOUNT)
    );
    let clone = entry.owned.lock().unwrap().record.paths.clone.clone();
    host::create_dir_all(&clone).unwrap();
    motor_macvm::create_blank_build_disk(&clone.join(motor_macvm::BUILD_DISK)).unwrap();
    runtime.stop(&config.state_root, &entry).unwrap();
    execution::target_out(&config, &entry).unwrap();
    entry.owned.lock().unwrap().record.stop_proven = true;
    runtime.finish(&config.state_root, &entry);
    assert!(!marker.exists());
    assert_eq!(
        host::read_to_string(sentinel.join("whole")).unwrap(),
        "unchanged"
    );
    assert!(!second.workspace.exists());
    assert!(!first.workspace.exists());
}

#[test]
fn apfs_case_aliases_share_locks_and_cannot_overlap() {
    let f = Fixture::new();
    let mut request = f.request();
    assert_eq!(
        f.staging.path_lock("/Users/Motor/Project"),
        f.staging.path_lock("/Users/motor/project")
    );
    assert_eq!(
        lifecycle::key("/Users/Motor/Project"),
        lifecycle::key("/Users/motor/project")
    );
    request.siblings.push(motor_protocol::SiblingSnapshot {
        canonical_path: "/Users/MOTOR/PROJECT/sub".into(),
        commit: request.snapshot_commit.clone(),
        base_commit: None,
        tree_hash: String::new(),
    });
    assert!(validate_paths(&request)
        .unwrap_err()
        .to_string()
        .contains("overlapping"));
}

#[test]
fn guest_copy_rejects_excessive_depth_before_stack_or_fd_exhaustion() {
    let scratch = ScratchDir::new("macos-copy-depth");
    let source = scratch.join("source");
    let destination = scratch.join("destination");
    let mut dir = Dir::open(&source, true).unwrap();
    for _ in 0..(fs::MAX_TREE_DEPTH + 16) {
        dir = dir.child("d".as_ref(), true).unwrap();
    }
    drop(dir);
    std::thread::Builder::new()
        .name("bounded-tree-walks".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let source = Dir::open(&source, false).unwrap();
            let destination = Dir::open(&destination, true).unwrap();
            let control = Control {
                cancel: Cancellation::default(),
                deadline: Instant::now() + PREP_TIMEOUT,
            };
            assert!(source
                .clone_into(&destination, &control)
                .unwrap_err()
                .to_string()
                .contains("depth limit"));
            assert!(source
                .copy_inputs(&destination, &control)
                .unwrap_err()
                .to_string()
                .contains("depth limit"));
        })
        .unwrap()
        .join()
        .unwrap();
}
