use super::*;

pub(crate) fn assert_job_source_env(assemble: impl Fn(&Trees, &Run) -> motor_winagent::Command) {
    let scratch = cortexkit_test_support::ScratchDir::new("vm-job-source-env");
    let trees = Trees {
        mirrors: scratch.join("mirrors"),
        state: scratch.join("state"),
        compacting: Arc::default(),
        mirror_locks: Mutex::default(),
    };
    let repository = "/Users/test/repo";
    let mirror = trees.mirror(repository);
    fs::create_dir_all(&mirror).unwrap();
    let git = |args: &[&str]| super::git(&mirror, args).unwrap();
    git(&["init", "-q"]);
    git(&["config", "user.name", "ck-motor"]);
    git(&["config", "user.email", "test@example.invalid"]);
    let write_tree = |value: &str| {
        fs::write(mirror.join("source"), value).unwrap();
        git(&["add", "source"]);
        git(&["write-tree"])
    };
    let clean_tree = write_tree("committed");
    let head = git(&["commit-tree", &clean_tree, "-m", "HEAD"]);
    let dirty_tree = write_tree("uncommitted edit");
    let snapshot = git(&[
        "commit-tree",
        &dirty_tree,
        "-p",
        &head,
        "-m",
        "ck-motor snapshot",
    ]);

    let mut request = Run {
        return_paths: vec![],
        return_max_bytes: RETURN_MAX_BYTES,
        return_chunked: false,
        gate_job: false,
        network: None,
        platform: None,
        workspace_kind: None,
        job_id: uuid::Uuid::now_v7(),
        workspace_key: repository.into(),
        repository_root: repository.into(),
        cwd: repository.into(),
        command: "true".into(),
        env: BTreeMap::from([
            ("CK_REMOTE_SOURCE_CLEAN".into(), "spoofed".into()),
            ("ck_remote_source_clean".into(), "spoofed".into()),
            ("RUST_BACKTRACE".into(), "1".into()),
            ("MOTOR_PIPESTATUS".into(), "spoofed".into()),
        ]),
        weight_hint: None,
        timeout: None,
        queue_wait_limit_s: 300,
        snapshot_commit: head.clone(),
        tree_hash: clean_tree,
        integration_tip: head.clone(),
        siblings: vec![],
        bundles: vec![],
        git_dependencies: vec![],
        base_commit: Some(head),
    };
    let check = |request: &Run, expected: Option<&str>| {
        let command = assemble(&trees, request);
        assert_eq!(
            command.env.get(SOURCE_CLEAN_ENV).map(String::as_str),
            expected
        );
        assert!(!command.env.contains_key("ck_remote_source_clean"));
        assert_eq!(command.env["RUST_BACKTRACE"], "1");
        assert_eq!(command.source_commit, request.snapshot_commit);
        let piped = request.command.contains('|');
        assert_eq!(
            command.env.get("MOTOR_PIPESTATUS").map(String::as_str),
            piped.then_some("1")
        );
    };

    check(&request, Some("1"));
    request.command = "true | cat".into();
    check(&request, Some("1"));
    request.snapshot_commit = snapshot;
    request.tree_hash = dirty_tree;
    check(&request, Some("0"));
    // The verified snapshot is still present, but its claimed caller commit is not.
    request.base_commit = Some("f".repeat(40));
    check(&request, None);
}
