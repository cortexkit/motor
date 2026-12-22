use super::*;
use cortexkit_test_support::ScratchDir;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

#[cfg(target_os = "linux")]
#[test]
fn job_environment_forwards_only_rustup_toolchain_and_refuses_secret_names() {
    let scratch = ScratchDir::new("job-environment-filter");
    fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    let mut setup = setup(&scratch);
    setup.request.base_commit = Some("source".into());
    let denied = [
        "RUSTUP_HOME",
        "RUSTUP_DIST_SERVER",
        "RUSTUP_UPDATE_ROOT",
        "RUSTUP_TOOLCHAIN_PATH",
        "RUST_TOKEN",
        "CARGO_SECRET",
        "NEXTEST_PASSWORD",
        "RUST_API_KEY",
        "RUST_CREDENTIAL",
        "RUSTUP_TOOLCHAIN_TOKEN",
        "RUSTUP_TOOLCHAIN_SECRET",
        "RUSTUP_TOOLCHAIN_PASSWORD",
        "RUSTUP_TOOLCHAIN_KEY",
        "RUSTUP_TOOLCHAIN_CREDENTIAL",
    ];
    setup.request.env = denied
        .iter()
        .map(|name| ((*name).into(), "private-value".into()))
        .chain([("RUSTUP_TOOLCHAIN".into(), "1.100.0".into())])
        .collect();
    let target = scratch.join("target");
    let inputs = EnvironmentInputs::before_setup(&config, &setup, &scratch, &target, None).unwrap();
    let env = job_environment(&config, &trees(&config), &setup, &inputs, 2).unwrap();
    assert_eq!(env["RUSTUP_TOOLCHAIN"], "1.100.0");
    // RUSTUP_HOME belongs to the runner's base environment, not the request.
    assert_eq!(
        env.get("RUSTUP_HOME"),
        std::env::var("RUSTUP_HOME").ok().as_ref()
    );
    for name in denied {
        if name != "RUSTUP_HOME" {
            assert!(!env.contains_key(name), "forwarded {name}");
        }
    }
    assert!(!env.values().any(|value| value == "private-value"));
}

#[cfg(target_os = "linux")]
#[test]
fn job_environment_sets_cargo_defaults_for_network_access() {
    let scratch = ScratchDir::new("job-environment-cargo-network");
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    let mut setup = setup(&scratch);
    setup.request.base_commit = Some("source".into());
    setup.request.env = BTreeMap::from([("CARGO_NET_OFFLINE".into(), "false".into())]);
    let trees = trees(&config);
    let target = scratch.join("target");
    let inputs = EnvironmentInputs::before_setup(&config, &setup, &scratch, &target, None).unwrap();
    let offline = job_environment(&config, &trees, &setup, &inputs, 2).unwrap();
    assert_eq!(offline["CARGO_NET_OFFLINE"], "true");

    setup.request.network = Some(Network::Outbound);
    setup
        .request
        .env
        .insert("CARGO_NET_OFFLINE".into(), "true".into());
    let network = job_environment(&config, &trees, &setup, &inputs, 2).unwrap();
    assert!(!network.contains_key("CARGO_NET_OFFLINE"));
    assert!(!network.contains_key("CARGO_NET_GIT_FETCH_WITH_CLI"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_boat_job_defaults_to_every_core_of_its_machine() {
    let scratch = ScratchDir::new("job-environment-concurrency");
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    config.max_weight = 8;
    let mut setup = setup(&scratch);
    setup.request.base_commit = Some("source".into());
    setup.request.env = BTreeMap::from([("CARGO_BUILD_JOBS".into(), "3".into())]);
    let trees = trees(&config);
    let target = scratch.join("target");
    for (boat, threads) in [(false, "2"), (true, "8")] {
        config.boat_profile = boat;
        let inputs =
            EnvironmentInputs::before_setup(&config, &setup, &scratch, &target, None).unwrap();
        let env = job_environment(&config, &trees, &setup, &inputs, 2).unwrap();
        assert_eq!(env["RUST_TEST_THREADS"], threads);
        assert_eq!(env["NEXTEST_TEST_THREADS"], threads);
        assert_eq!(env["CARGO_BUILD_JOBS"], "3", "the caller's value stays");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn stored_job_grant_selects_write_environment_only_for_its_keyed_account() {
    use crate::remote_cache::{gateway::Tool, transport::Forwarder};
    let scratch = ScratchDir::new("cache-write-environment");
    let mut config = Config::new(scratch.join("state"), "tenant");
    config.tenant_vm = true;
    let mut setup = setup(scratch.path());
    setup.cache_write_account = Some("acct:admitted".into());
    let mut generation = crate::remote_cache::gateway::tests::generation("1", "acct:admitted");
    let forwarders = [Forwarder::new(Tool::Sccache, 4181)];
    for case in ["keyed", "keyless", "other-account", "no-account"] {
        if case == "keyless" {
            generation.write_key = None;
        }
        if case == "other-account" {
            generation = crate::remote_cache::gateway::tests::generation("2", "acct:other");
        }
        if case == "no-account" {
            generation = crate::remote_cache::gateway::tests::generation("3", "acct:admitted");
            setup.cache_write_account = None;
        }
        let inputs = EnvironmentInputs {
            host_cwd: scratch.path(),
            target: scratch.path(),
            wrapper: None,
            remote: Some((&generation, &forwarders)),
        };
        let mut env = BTreeMap::new();
        remote_cache_environment(&config, &setup, &inputs, &mut env).unwrap();
        assert_eq!(
            env["SCCACHE_S3_RW_MODE"],
            if case == "keyed" {
                "READ_WRITE"
            } else {
                "READ_ONLY"
            }
        );
        assert!(!env.contains_key("SCCACHE_RECACHE"));
        assert!(!env.contains_key("SCCACHE_MULTILEVEL_WRITE_ERROR_POLICY"));
    }
}

#[cfg(unix)]
#[test]
fn job_write_environment_changes_only_sccache_mode_and_never_exposes_keys() {
    use crate::remote_cache::{
        environment::Mode, gateway::Tool, provisioning::HostRole, transport::Forwarder,
    };
    let generation = crate::remote_cache::gateway::tests::generation("environment", "tenant");
    let forwarders = [
        Forwarder::new(Tool::Sccache, 4181),
        Forwarder::new(Tool::Ccache, 4182),
    ];
    for role in [HostRole::BuildServer, HostRole::Boat, HostRole::TenantVm] {
        let environment = |mode| {
            let mut env = BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]);
            remote_cache_job_environment(
                role,
                &forwarders,
                &generation,
                mode,
                "/caller/project",
                &mut env,
            );
            env
        };
        let mut expected = environment(Mode::JobRead);
        if role == HostRole::TenantVm {
            expected.insert("SCCACHE_S3_RW_MODE".into(), "READ_WRITE".into());
        }
        let written = environment(Mode::JobWrite);
        assert_eq!(written, expected, "{role:?}");
        assert_eq!(written["SCCACHE_ENDPOINT"], "http://127.0.0.1:4181");
        assert_eq!(written["AWS_ACCESS_KEY_ID"], "remote-cache");
        assert_eq!(written["AWS_SECRET_ACCESS_KEY"], "remote-cache");
        assert!(!written.contains_key("SCCACHE_RECACHE"));
        assert!(!written.contains_key("SCCACHE_MULTILEVEL_WRITE_ERROR_POLICY"));
        for credential in [&generation.read_key, generation.write_key.as_ref().unwrap()] {
            assert!(!written.values().any(|value| {
                value.contains(&credential.access_key_id)
                    || value.contains(&credential.secret_access_key)
            }));
        }
        assert!(!written
            .values()
            .any(|value| value.contains(&generation.endpoint)));
        if crate::remote_cache::ccache::installed(role) {
            assert_eq!(
                written["CCACHE_REMOTE_STORAGE"],
                "http://127.0.0.1:4182|read-only"
            );
        } else {
            assert!(!written.keys().any(|key| key.starts_with("CCACHE_")));
        }
        assert!(!written.contains_key("CCACHE_RECACHE"));
    }
}

#[cfg(target_os = "linux")]
struct ArgumentIsolationLauncher {
    scratch: PathBuf,
    tenant_vm: bool,
    generation: Option<crate::remote_cache::provisioning::ActiveGeneration>,
    forwarders: Vec<crate::remote_cache::transport::Forwarder>,
    arguments: Arc<Mutex<Vec<std::ffi::OsString>>>,
}

#[cfg(target_os = "linux")]
impl IsolationLauncher for ArgumentIsolationLauncher {
    fn cache_generation(
        &self,
    ) -> Option<(
        &crate::remote_cache::provisioning::ActiveGeneration,
        &[crate::remote_cache::transport::Forwarder],
    )> {
        self.generation
            .as_ref()
            .map(|g| (g, self.forwarders.as_slice()))
    }

    fn launch(
        &self,
        _command: &str,
        _cwd: &Path,
        env: &[(String, String)],
        _cpus: &[u32],
        _resources: JobResources,
        _sources: crate::source_seal::Sources<'_>,
    ) -> io::Result<platform::Launch> {
        *self.arguments.lock().unwrap() = crate::isolation::Sandbox::environment_test_arguments(
            &self.scratch,
            self.tenant_vm,
            env,
        )?;
        Err(io::Error::other("unit arguments captured"))
    }
}

#[cfg(target_os = "linux")]
#[test]
fn pre_setup_fingerprint_matches_launched_setenv_in_build_server_and_tenant_vm() {
    use crate::compile_cache::environment_fingerprint;
    use crate::remote_cache::{gateway::Tool, transport::Forwarder};
    for tenant in [false, true] {
        for remote in [false, true] {
            for fill in [false, true] {
                for supervisor in [false, true] {
                    let scratch = ScratchDir::new("pre-setup-environment");
                    fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
                    // Half the cases install an llvm-mingw root: its ARM64 Windows
                    // variables must then be in both the planned and launched environment.
                    let mingw = remote == supervisor;
                    let mingw_root = scratch.join("llvm-mingw");
                    if mingw {
                        fs::create_dir_all(mingw_root.join("bin")).unwrap();
                    }
                    crate::isolation::cross_compilers::TEST_ROOT
                        .with(|root| *root.borrow_mut() = mingw.then(|| mingw_root.clone()));
                    // The same cases have an Android SDK root and its variables.
                    let android_root = scratch.join("android-sdk");
                    if mingw {
                        fs::create_dir_all(&android_root).unwrap();
                    }
                    crate::isolation::cross_compilers::TEST_ANDROID_ROOT
                        .with(|root| *root.borrow_mut() = mingw.then(|| android_root.clone()));
                    if supervisor {
                        let source = scratch.join("crates/prefrontal-build-slot/src");
                        fs::create_dir_all(&source).unwrap();
                        fs::write(source.join("main.rs"), "unbuilt source marker").unwrap();
                    }
                    let mut config = Config::new(scratch.join("state"), "main");
                    config.isolate_jobs = true;
                    config.tenant_vm = tenant;
                    let mut setup = setup(&scratch);
                    setup.base = fill;
                    setup.request.base_commit = Some("source".into());
                    setup.request.env = BTreeMap::from([
                        ("CARGO_CUSTOM".into(), "é=value".into()),
                        ("CARGO_NET_OFFLINE".into(), "false".into()),
                        ("CARGO_INCREMENTAL".into(), "0".into()),
                        ("RUSTFLAGS".into(), "-C debuginfo=1".into()),
                        ("RUSTDOCFLAGS".into(), "".into()),
                    ]);
                    let generation = remote
                        .then(|| crate::remote_cache::gateway::tests::generation("test", "tenant"));
                    let forwarders = vec![Forwarder::new(Tool::Sccache, 4181)];
                    let target = scratch.join("target");
                    let inputs = EnvironmentInputs::before_setup(
                        &config,
                        &setup,
                        &scratch,
                        &target,
                        generation.as_ref().map(|g| (g, forwarders.as_slice())),
                    )
                    .unwrap();
                    let trees = trees(&config);
                    let before = job_environment(&config, &trees, &setup, &inputs, 2).unwrap();
                    assert_eq!(before["CARGO_HOME"], "/motor-home/cargo");
                    assert_eq!(before["CARGO_NET_OFFLINE"], "true");
                    assert_eq!(before["CARGO_CUSTOM"], "é=value");
                    assert_eq!(before["RUSTDOCFLAGS"], "");
                    assert_eq!(before.contains_key("CC_aarch64_pc_windows_gnullvm"), mingw);
                    for name in ["ANDROID_HOME", "ANDROID_NDK_HOME", "JAVA_HOME"] {
                        assert_eq!(before.contains_key(name), mingw, "{name}");
                    }
                    let wrapper = inputs.wrapper.map(Path::to_path_buf);
                    let arguments = Arc::new(Mutex::new(Vec::new()));
                    let prepared = Prepared {
                        host_cwd: scratch.path().to_owned(),
                        target,
                        wrapper,
                        sandbox: Some(Box::new(ArgumentIsolationLauncher {
                            scratch: scratch.path().to_owned(),
                            tenant_vm: tenant,
                            generation,
                            forwarders,
                            arguments: arguments.clone(),
                        })),
                        vm: None,
                    };
                    let error =
                        launch_error(HostBackend.launch(&config, &trees, &setup, &prepared, 7));
                    assert_eq!(error.to_string(), "unit arguments captured");
                    let mut launched = BTreeMap::new();
                    for arg in arguments.lock().unwrap().iter() {
                        if let Some(entry) = arg.to_str().unwrap().strip_prefix("--setenv=") {
                            let (key, value) = entry.split_once('=').unwrap();
                            assert!(launched.insert(key.to_owned(), value.to_owned()).is_none());
                        }
                    }
                    assert!(!launched.is_empty());
                    assert_eq!(launched["CARGO_BUILD_JOBS"], "7");
                    assert_eq!(
                        launched.contains_key("CC_aarch64_pc_windows_gnullvm"),
                        mingw
                    );
                    assert_eq!(
                        environment_fingerprint(&before),
                        environment_fingerprint(&launched),
                        "tenant={tenant}, remote={remote}, fill={fill}, supervisor={supervisor}"
                    );
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn job_profile_environment_uses_mirror_when_checkout_git_is_unavailable() {
    use crate::remote_cache::{gateway::Tool, transport::Forwarder};
    let scratch = ScratchDir::new("job-profile-mirror");
    let source = scratch.join("source");
    let checkout = scratch.join("checkout");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&checkout).unwrap();
    fs::write(
        source.join("Cargo.toml"),
        "[workspace]\n[profile.dev]\ndebug = 2\n[profile.test]\ndebug = 2\n",
    )
    .unwrap();
    crate::workspace::git(&source, &["init", "-q"]).unwrap();
    crate::workspace::git(&source, &["add", "."]).unwrap();
    let tree = crate::workspace::git(&source, &["write-tree"]).unwrap();
    crate::workspace::git(
        &source,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "profiles",
        ],
    )
    .unwrap();
    let tip = crate::workspace::git(&source, &["rev-parse", "HEAD"]).unwrap();
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    config.tenant_vm = true;
    let trees = trees(&config);
    let repository = source.to_str().unwrap();
    let mirror = trees.mirror(repository);
    fs::create_dir_all(mirror.parent().unwrap()).unwrap();
    crate::workspace::git(
        &source,
        &["clone", "--bare", repository, mirror.to_str().unwrap()],
    )
    .unwrap();
    // Checkout Git metadata may be inaccessible after sandbox preparation.
    // Only the trusted mirror's immutable tree should select profile defaults.
    fs::write(checkout.join("Cargo.toml"), "[workspace]\n").unwrap();
    assert!(crate::workspace::git(&checkout, &["rev-parse", "HEAD"]).is_err());
    let mut setup = setup(&checkout);
    setup.request.repository_root = repository.into();
    setup.request.tree_hash = tree;
    setup.request.snapshot_commit = tip.clone();
    setup.request.base_commit = Some(tip);
    setup.request.env.clear();
    let generation = crate::remote_cache::gateway::tests::generation("profiles", "tenant");
    let forwarders = vec![Forwarder::new(Tool::Sccache, 4181)];
    let target = checkout.join("target");
    let inputs = EnvironmentInputs::before_setup(
        &config,
        &setup,
        &checkout,
        &target,
        Some((&generation, &forwarders)),
    )
    .unwrap();
    let before = job_environment(&config, &trees, &setup, &inputs, 2).unwrap();
    for key in ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"] {
        assert!(
            !before.contains_key(key),
            "pre-seed environment ignored snapshot profiles: {before:?}"
        );
    }
    let arguments = Arc::new(Mutex::new(Vec::new()));
    let prepared = Prepared {
        host_cwd: checkout,
        target,
        wrapper: None,
        sandbox: Some(Box::new(ArgumentIsolationLauncher {
            scratch: scratch.path().into(),
            tenant_vm: true,
            generation: Some(generation),
            forwarders,
            arguments: arguments.clone(),
        })),
        vm: None,
    };
    let error = launch_error(HostBackend.launch(&config, &trees, &setup, &prepared, 4));
    assert_eq!(error.to_string(), "unit arguments captured");
    let launched: BTreeMap<_, _> = arguments
        .lock()
        .unwrap()
        .iter()
        .filter_map(|arg| {
            arg.to_str()?
                .strip_prefix("--setenv=")?
                .split_once('=')
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
        })
        .collect();
    for key in ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"] {
        assert!(
            !launched.contains_key(key),
            "launch environment ignored snapshot profiles: {launched:?}"
        );
    }
    assert_eq!(
        crate::compile_cache::environment_fingerprint(&before),
        crate::compile_cache::environment_fingerprint(&launched)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn pre_setup_fingerprint_respects_configured_wrapper_and_fill_differences() {
    use crate::compile_cache::environment_fingerprint;
    let scratch = ScratchDir::new("pre-setup-wrapper");
    fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::create_dir(scratch.join(".cargo")).unwrap();
    fs::write(
        scratch.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper='custom'\n",
    )
    .unwrap();
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    let mut setup = setup(&scratch);
    setup.request.base_commit = Some("source".into());
    let trees = trees(&config);
    let target = scratch.join("target");
    let env = |setup: &Setup| {
        let inputs =
            EnvironmentInputs::before_setup(&config, setup, &scratch, &target, None).unwrap();
        job_environment(&config, &trees, setup, &inputs, 2).unwrap()
    };
    let job = env(&setup);
    setup.base = true;
    let fill = env(&setup);
    assert!(!job.contains_key("RUSTC_WRAPPER"));
    assert_eq!(fill["RUSTC_WRAPPER"], "sccache");
    assert_ne!(
        environment_fingerprint(&job),
        environment_fingerprint(&fill)
    );
    fs::remove_file(scratch.join(".cargo/config.toml")).unwrap();
    setup.base = false;
    assert_eq!(
        environment_fingerprint(&env(&setup)),
        environment_fingerprint(&fill)
    );
    setup.request.env.insert("CARGO_CUSTOM".into(), "".into());
    assert_ne!(
        environment_fingerprint(&env(&setup)),
        environment_fingerprint(&fill)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn boat_launch_rechecks_storage_and_workspace() {
    // Use /dev/shm so this scratch directory is on a different device from
    // root, even when the usual test temp directory shares root's XFS disk.
    let scratch = PathBuf::from("/dev/shm").join(format!("motor-boat-storage-{}", Uuid::now_v7()));
    fs::create_dir(&scratch).unwrap();
    let state = scratch.join("state");
    let workspace = scratch.join("workspace");
    fs::create_dir(&state).unwrap();
    fs::create_dir(&workspace).unwrap();
    verify_boat_storage(&scratch, &state, &workspace).unwrap();
    let error = verify_boat_storage(Path::new("/proc"), &state, &workspace).unwrap_err();
    assert!(error
        .to_string()
        .contains("/Users is not on the runner state disk"));
    fs::remove_dir(&workspace).unwrap();
    let error = verify_boat_storage(&scratch, &state, &workspace).unwrap_err();
    assert!(error.to_string().contains("before job launch"));
    fs::write(&workspace, "not a directory").unwrap();
    assert!(verify_boat_storage(&scratch, &state, &workspace).is_err());
    assert!(verify_boat_storage(Path::new("/"), Path::new("/"), Path::new("/")).is_err());
    fs::remove_dir_all(&scratch).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn boat_backend_refuses_storage_before_dispatch() {
    let scratch = ScratchDir::new("boat-launch-storage");
    let mut config = Config::new(scratch.join("runner"), "boat");
    config.boat_profile = true;
    config.isolate_jobs = true;
    let setup = setup(&scratch);
    let prepared = Prepared {
        host_cwd: scratch.join("missing-workspace"),
        target: scratch.join("target"),
        sandbox: None,
        wrapper: None,
        vm: None,
    };
    let error = HostBackend
        .launch(&config, &trees(&config), &setup, &prepared, 1)
        .err()
        .unwrap();
    assert!(error
        .to_string()
        .contains("Boat storage verification failed before job launch"));
}

#[cfg(target_os = "linux")]
#[test]
fn boat_launch_without_a_quota_lease_never_starts_even_without_isolation() {
    let scratch = ScratchDir::new("boat-launch-no-quota");
    let mut config = Config::new(scratch.join("runner"), "boat");
    config.boat_profile = true;
    let mut setup = setup(scratch.path());
    setup.request.base_commit = Some("source".into());
    let prepared = Prepared {
        host_cwd: scratch.path().to_owned(),
        target: scratch.join("target"),
        sandbox: None,
        wrapper: None,
        vm: None,
    };
    match HostBackend.launch(&config, &trees(&config), &setup, &prepared, 1) {
        Ok(mut launch) => {
            // The native fixture holds its harmless `exit 0` behind a gate.
            // Release and reap it before reporting the missing quota backstop.
            launch.execution.release().unwrap();
            let _ = launch.execution.wait();
            launch.execution.reap();
            panic!("Boat launched without a quota lease");
        }
        Err(error) => assert!(error.to_string().contains("Boat quota lease"), "{error}"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn boat_cached_depth_is_bounded_before_permission_repair() {
    let scratch = ScratchDir::new("boat-preflight-before-repair");
    let workspace = scratch.join("remote/worktrees/deep");
    fs::create_dir_all(&workspace).unwrap();
    let _tree = crate::boat_quota::DeepTree::unlabelled(&workspace, 2200, 1);
    let mut config = Config::new(scratch.join("runner"), "boat");
    config.boat_profile = true;
    config.isolate_jobs = true;
    config.workspace_roots = vec![scratch.join("remote/worktrees")];
    config.owned_workspace_roots = vec![scratch.join("remote")];
    crate::systemd::with_process_hook(
        Box::new(|_| panic!("privileged permission repair ran before the quota preflight")),
        || {
            let error = HostBackend
                .materialize(&config, &trees(&config), &setup(&workspace))
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("traversal depth budget"),
                "{error}"
            );
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn boat_cached_long_names_request_cold_eviction_before_path_based_helpers() {
    let scratch = ScratchDir::new("boat-preflight-long-names");
    let workspace = scratch.join("remote/worktrees/long");
    fs::create_dir_all(&workspace).unwrap();
    let _tree = crate::boat_quota::DeepTree::unlabelled(&workspace, 30, 200);
    let mut config = Config::new(scratch.join("runner"), "boat");
    config.boat_profile = true;
    config.isolate_jobs = true;
    config.workspace_roots = vec![scratch.join("remote/worktrees")];
    config.owned_workspace_roots = vec![scratch.join("remote")];
    crate::systemd::with_process_hook(
        Box::new(|_| panic!("path-based permission helper reached an over-PATH_MAX cached tree")),
        || {
            let error = HostBackend
                .materialize(&config, &trees(&config), &setup(&workspace))
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("pathname-length budget"),
                "{error}"
            );
            assert!(
                crate::boat_quota::cold_cache(&error).is_some(),
                "cached path rejection must request the ordinary cold eviction"
            );
        },
    );
}

fn trees(config: &Config) -> Trees {
    Trees {
        mirror_locks: Mutex::new(BTreeMap::new()),
        mirrors: config.state_dir().join("mirrors"),
        state: config.state_dir(),
        compacting: Arc::default(),
    }
}

#[cfg(target_os = "linux")]
#[path = "version_sweep_tests.rs"]
mod version_sweep;

#[cfg(target_os = "linux")]
#[test]
fn mapped_base_materialize_leaves_unrelated_caller_sibling_untouched() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let scratch = ScratchDir::new("mapped-base-sibling-repair");
    let caller_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/scratch")
        .join(format!("caller-sibling-{}", Uuid::now_v7()));
    let sibling = caller_root.join("user/source/commons");
    fs::create_dir_all(&sibling).unwrap();
    fs::write(sibling.join("unrelated"), "host data, not a job checkout").unwrap();
    fs::set_permissions(&sibling, fs::Permissions::from_mode(0o700)).unwrap();
    let before = fs::metadata(&sibling).unwrap();
    let host_root = scratch.join("mapped");
    fs::create_dir_all(host_root.join("user/source/commons")).unwrap();
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    config.writer_account = Some(crate::isolation::WriterAccount {
        uid: unsafe { libc::geteuid() },
    });
    config.caller_roots = vec![crate::CallerRoot {
        caller_prefix: caller_root.to_string_lossy().into_owned(),
        host_root,
    }];
    let mut setup = setup(&caller_root.join("user/worktrees/main"));
    setup.base = true;
    setup.request.siblings = vec![motor_protocol::SiblingSnapshot {
        canonical_path: sibling.to_string_lossy().into_owned(),
        commit: "a".repeat(40),
        tree_hash: "b".repeat(40),
        base_commit: None,
    }];
    // Intercept every privileged subprocess so this regression is safe without
    // root and cannot repair the unrelated tree even on a broken runner.
    crate::systemd::with_process_hook(
        Box::new(|command| panic!("unexpected privileged sibling repair: {command:?}")),
        || {
            let error = HostBackend
                .materialize(&config, &trees(&config), &setup)
                .err()
                .unwrap();
            assert!(error.to_string().contains("checkout workspace"), "{error}");
        },
    );
    let after = fs::metadata(&sibling).unwrap();
    assert_eq!(
        (after.uid(), after.gid(), after.mode()),
        (before.uid(), before.gid(), before.mode())
    );
    assert_eq!(
        fs::read_to_string(sibling.join("unrelated")).unwrap(),
        "host data, not a job checkout"
    );
    fs::remove_dir_all(caller_root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn mapped_materialize_refuses_siblings_without_snapshots_before_repair() {
    let scratch = ScratchDir::new("mapped-siblings-without-snapshots");
    let caller_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/scratch")
        .join(format!("caller-no-snapshots-{}", Uuid::now_v7()));
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    config.caller_roots = vec![crate::CallerRoot {
        caller_prefix: caller_root.to_string_lossy().into_owned(),
        host_root: scratch.join("mapped"),
    }];
    let mut setup = setup(&caller_root.join("user/worktrees/main"));
    setup.request.siblings = vec![motor_protocol::SiblingSnapshot {
        canonical_path: caller_root
            .join("user/source/commons")
            .to_string_lossy()
            .into_owned(),
        commit: "a".repeat(40),
        tree_hash: "b".repeat(40),
        base_commit: None,
    }];
    crate::systemd::with_process_hook(
        Box::new(|command| panic!("privileged repair before mapped-sibling refusal: {command:?}")),
        || {
            let error = HostBackend
                .materialize(&config, &trees(&config), &setup)
                .err()
                .unwrap();
            assert_eq!(
                error.to_string(),
                "mapped siblings require resolved snapshots"
            );
        },
    );
}

fn setup(cwd: &Path) -> Setup {
    let cwd = cwd.to_string_lossy().into_owned();
    let id = Uuid::now_v7();
    Setup {
        cache_write_account: None,
        id,
        memory_mib: None,
        cpus: vec![1, 17],
        request: Run {
            return_paths: Vec::new(),
            return_max_bytes: motor_protocol::RETURN_MAX_BYTES,
            return_chunked: false,
            gate_job: false,
            network: None,
            platform: None,
            job_id: id,
            base_commit: None,
            workspace_kind: None,
            git_dependencies: Vec::new(),
            workspace_key: cwd.clone(),
            repository_root: cwd.clone(),
            cwd,
            command: "exit 0".into(),
            env: BTreeMap::from([("RUSTFLAGS".into(), "-C debuginfo=1".into())]),
            weight_hint: None,
            timeout: None,
            queue_wait_limit_s: 300,
            snapshot_commit: String::new(),
            tree_hash: String::new(),
            integration_tip: String::new(),
            siblings: Vec::new(),
            bundles: Vec::new(),
        },
        base: false,
        recorded: BTreeMap::new(),
        snapshots: None,
        #[cfg(target_os = "linux")]
        previous_snapshot: None,
    }
}

#[derive(Debug, PartialEq)]
struct LaunchCall {
    command: String,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    cpus: Vec<u32>,
    requested_vcpus: u32,
    memory_mib: Option<u64>,
}

/// Records dispatch through the same IsolationLauncher boundary as systemd.
/// A direct process launch would neither record the call nor return the
/// PermissionDenied error with the "isolation launcher observed" message.
struct ObservedIsolationLauncher(Arc<Mutex<Option<LaunchCall>>>);

impl IsolationLauncher for ObservedIsolationLauncher {
    fn launch(
        &self,
        command: &str,
        cwd: &Path,
        env: &[(String, String)],
        cpus: &[u32],
        resources: JobResources,
        #[cfg(target_os = "linux")] _sources: crate::source_seal::Sources<'_>,
    ) -> io::Result<platform::Launch> {
        *self.0.lock().unwrap() = Some(LaunchCall {
            command: command.into(),
            cwd: cwd.into(),
            env: env.iter().cloned().collect(),
            cpus: cpus.to_vec(),
            requested_vcpus: resources.vcpus,
            memory_mib: resources.memory_mib,
        });
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "isolation launcher observed",
        ))
    }
}

fn launch_error(result: io::Result<Launch>) -> io::Error {
    match result {
        Err(error) => error,
        Ok(mut launch) => {
            // A broken isolation path may have spawned a child waiting for the
            // execution gate. Release, wait for and reap it before failing the
            // assertion so the test leaves no waiting process behind.
            launch.execution.release().unwrap();
            launch.execution.wait().unwrap();
            launch.execution.reap();
            panic!("HostBackend bypassed the prepared isolation launcher");
        }
    }
}

#[test]
fn host_backend_launch_uses_isolation_launcher() {
    let scratch = ScratchDir::new("motor-host-launch-dispatch");
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    let setup = setup(scratch.path());
    let observed = Arc::new(Mutex::new(None));
    let prepared = Prepared {
        host_cwd: scratch.path().into(),
        target: scratch.join("target"),
        wrapper: Some("/motor-tools/prefrontal-build-slot".into()),
        sandbox: Some(Box::new(ObservedIsolationLauncher(observed.clone()))),
        vm: None,
    };
    let error = launch_error(HostBackend.launch(&config, &trees(&config), &setup, &prepared, 8));
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(error.to_string(), "isolation launcher observed");
    let observed = observed.lock().unwrap();
    let call = observed
        .as_ref()
        .expect("isolation launcher must be invoked");
    assert_eq!(call.command, "exit 0");
    assert_eq!(call.cpus, setup.cpus);
    assert_eq!(call.requested_vcpus, 8);
    assert_eq!(call.memory_mib, None);
    assert_eq!(call.cwd, scratch.path());
    assert_eq!(
        call.env["CARGO_TARGET_DIR"],
        prepared.target.to_string_lossy()
    );
    assert_eq!(
        call.env["RUSTC_WRAPPER"],
        "/motor-tools/prefrontal-build-slot"
    );
    assert_eq!(call.env["RUSTFLAGS"], "-C debuginfo=1");
}

#[test]
fn host_backend_carries_tenant_memory_to_the_isolation_launcher() {
    let scratch = ScratchDir::new("motor-tenant-memory-dispatch");
    for tenant in [false, true] {
        let mut config = Config::new(scratch.join("state"), "main");
        config.isolate_jobs = true;
        config.tenant_vm = tenant;
        let mut setup = setup(scratch.path());
        setup.memory_mib = Some(6144);
        let observed = Arc::new(Mutex::new(None));
        let prepared = Prepared {
            host_cwd: scratch.path().into(),
            target: scratch.join("target"),
            wrapper: None,
            sandbox: Some(Box::new(ObservedIsolationLauncher(observed.clone()))),
            vm: None,
        };
        let error =
            launch_error(HostBackend.launch(&config, &trees(&config), &setup, &prepared, 2));
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let captured = observed.lock().unwrap();
        let captured = captured.as_ref().unwrap();
        assert_eq!(captured.requested_vcpus, 2);
        assert_eq!(captured.memory_mib, tenant.then_some(6144));
    }
}

#[test]
fn host_backend_refuses_isolated_launch_without_prepared_sandbox() {
    let scratch = ScratchDir::new("motor-host-launch-missing-sandbox");
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    let prepared = Prepared {
        host_cwd: scratch.path().into(),
        target: scratch.join("target"),
        wrapper: None,
        sandbox: None,
        vm: None,
    };
    let error = launch_error(HostBackend.launch(
        &config,
        &trees(&config),
        &setup(scratch.path()),
        &prepared,
        8,
    ));
    assert_eq!(error.to_string(), "isolated job has no prepared sandbox");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires trusted operator, motor-job account, ACL tools and systemd private PID support"]
fn isolated_host_backend_launch_runs_in_motor_job_service_with_022_umask() {
    let scratch = ScratchDir::new("motor-host-isolated-service");
    let workspace = scratch.join("workspace");
    let target = workspace.join("target");
    let state = scratch.join("state");
    let cleanup = crate::test_cleanup::Cleanup::default();
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&state).unwrap();
    let mut config = Config::new(&state, "main");
    config.isolate_jobs = true;
    let mut setup = setup(&workspace);
    setup.request.command = "id -un; umask".into();
    let sandbox = crate::isolation::Sandbox::prepare(
        setup.id,
        &state,
        &workspace,
        &target,
        &[],
        None,
        &config.build_slot_root,
        config.rustc_slots,
    )
    .unwrap();
    let prepared = Prepared {
        host_cwd: workspace,
        target,
        wrapper: None,
        sandbox: Some(Box::new(sandbox)),
        vm: None,
    };
    let mut launch = HostBackend
        .launch(&config, &trees(&config), &setup, &prepared, 8)
        .unwrap();
    cleanup.0.lock().unwrap().register(launch.process.unwrap());
    let unit = launch.process.unwrap().unit;
    launch.execution.release().unwrap();
    let status = launch.execution.wait().unwrap();
    let output = state
        .join("sandboxes")
        .join(setup.id.to_string())
        .join("output");
    let stdout = fs::read_to_string(output.join("stdout")).unwrap();
    let stderr = fs::read_to_string(output.join("stderr")).unwrap();
    launch.execution.reap();
    assert!(
        unit.is_some(),
        "isolated job must retain its systemd unit identity"
    );
    assert!(status.success(), "{stderr}");
    assert_eq!(stdout, "motor-job\n0022\n");
}

#[cfg(target_os = "linux")]
#[test]
fn hosted_jobs_bypass_shared_compile_cache_but_keep_the_fixed_target_folder() {
    for rust in [false, true] {
        let scratch = ScratchDir::new("motor-hosted-cache-env");
        if rust {
            fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
        }
        for (boat, tenant) in [(false, false), (true, false), (false, true), (true, true)] {
            for supervisor in [false, true] {
                for writer in [false, true] {
                    hosted_cache_case(&scratch, rust, boat, tenant, supervisor, writer);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn tenant_rust_launch_builds_in_fixed_target_without_compile_cache() {
    let scratch = ScratchDir::new("motor-tenant-launch-target");
    fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    config.tenant_vm = true;
    let mut setup = setup(scratch.path());
    setup
        .request
        .env
        .insert("SCCACHE_DIR".into(), "/submitted".into());
    let observed = Arc::new(Mutex::new(None));
    let prepared = Prepared {
        host_cwd: scratch.path().into(),
        target: scratch.join("target"),
        wrapper: None,
        sandbox: Some(Box::new(ObservedIsolationLauncher(observed.clone()))),
        vm: None,
    };
    let error = launch_error(HostBackend.launch(&config, &trees(&config), &setup, &prepared, 2));
    assert_eq!(error.to_string(), "isolation launcher observed");
    let observed = observed.lock().unwrap();
    let env = &observed.as_ref().unwrap().env;
    assert_eq!(env["CARGO_TARGET_DIR"], "/run/motor/target");
    assert_eq!(env["CARGO_PROFILE_DEV_DEBUG"], "line-tables-only");
    assert_eq!(env["CARGO_PROFILE_TEST_DEBUG"], "line-tables-only");
    assert_eq!(
        env["CARGO_BUILD_BUILD_DIR"],
        "/run/motor/target/bd/{workspace-path-hash}"
    );
    assert!(!env.contains_key("RUSTC_WRAPPER"), "{env:?}");
    assert!(
        !env.keys().any(|key| key.starts_with("SCCACHE_")),
        "{env:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_fill_and_job_share_cargo_environment() {
    for file in [
        None,
        Some("Cargo.toml"),
        Some(".cargo/config.toml"),
        Some(".cargo/config"),
    ] {
        let scratch = ScratchDir::new("motor-fill-job-profile-parity");
        fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
        if let Some(file) = file {
            let path = scratch.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "[profile.test]\ndebug = true\n").unwrap();
        }
        let mut config = Config::new(scratch.join("state"), "main");
        config.isolate_jobs = true;
        let mut setup = setup(scratch.path());
        crate::workspace::git(scratch.path(), &["init", "-q"]).unwrap();
        crate::workspace::git(scratch.path(), &["add", "."]).unwrap();
        setup.request.tree_hash = crate::workspace::git(scratch.path(), &["write-tree"]).unwrap();
        let prepared = Prepared {
            host_cwd: scratch.join("member"),
            target: scratch.join("target"),
            wrapper: None,
            sandbox: None,
            vm: None,
        };
        let mut job = BTreeMap::new();
        compile_cache_environment(&config, &setup, &prepared.environment_inputs(), &mut job)
            .unwrap();
        setup.base = true;
        let mut fill = BTreeMap::new();
        compile_cache_environment(&config, &setup, &prepared.environment_inputs(), &mut fill)
            .unwrap();
        // The writer opts into Cargo incremental builds; its compiler shim
        // strips the environment override before calling sccache.
        let shared_cargo = |env: &mut BTreeMap<String, String>| {
            env.retain(|key, _| key.starts_with("CARGO_") && key != "CARGO_INCREMENTAL");
        };
        shared_cargo(&mut job);
        shared_cargo(&mut fill);
        assert_eq!(job, fill, "{file:?}");
        for key in ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"] {
            assert_eq!(
                job.get(key).map(String::as_str),
                file.is_none().then_some("line-tables-only"),
                "{file:?}: {key}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_jobs_preserve_submitted_profile_debug() {
    for hosted in [false, true] {
        for key in ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"] {
            let scratch = ScratchDir::new("motor-job-profile-opt-out");
            fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
            let mut config = Config::new(scratch.join("state"), "main");
            config.isolate_jobs = true;
            config.tenant_vm = hosted;
            let mut setup = setup(scratch.path());
            setup.request.env.insert(key.into(), "true".into());
            let observed = Arc::new(Mutex::new(None));
            let prepared = Prepared {
                host_cwd: scratch.path().into(),
                target: scratch.join("target"),
                wrapper: None,
                sandbox: Some(Box::new(ObservedIsolationLauncher(observed.clone()))),
                vm: None,
            };
            let error =
                launch_error(HostBackend.launch(&config, &trees(&config), &setup, &prepared, 2));
            assert_eq!(error.to_string(), "isolation launcher observed");
            let observed = observed.lock().unwrap();
            let env = &observed.as_ref().unwrap().env;
            assert_eq!(env[key], "true");
            assert_eq!(
                env.keys()
                    .filter(|key| {
                        matches!(
                            key.as_str(),
                            "CARGO_PROFILE_DEV_DEBUG" | "CARGO_PROFILE_TEST_DEBUG"
                        )
                    })
                    .count(),
                1
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn hosted_cache_case(
    scratch: &ScratchDir,
    rust: bool,
    boat: bool,
    tenant: bool,
    supervisor: bool,
    writer: bool,
) {
    let case =
        format!("rust={rust} boat={boat} tenant={tenant} supervisor={supervisor} writer={writer}");
    let mut config = Config::new(scratch.join("state"), "main");
    config.isolate_jobs = true;
    config.boat_profile = boat;
    config.tenant_vm = tenant;
    let mut setup = setup(scratch.path());
    setup.base = writer;
    let prepared = Prepared {
        host_cwd: scratch.path().into(),
        target: scratch.join("target"),
        wrapper: supervisor.then(|| "/motor-tools/prefrontal-build-slot".into()),
        sandbox: None,
        vm: None,
    };
    let mut env = BTreeMap::from([(
        "CARGO_TARGET_DIR".into(),
        prepared.target.to_string_lossy().into_owned(),
    )]);
    compile_cache_environment(&config, &setup, &prepared.environment_inputs(), &mut env).unwrap();
    let mut read_only = Vec::new();
    let mut read_write = Vec::new();
    let mut destinations = Vec::new();
    crate::isolation::compile_cache_mounts(
        &config.state_dir(),
        scratch.path(),
        &prepared.target,
        writer,
        config.shared_compile_cache(),
        &mut read_only,
        &mut read_write,
        &mut destinations,
    )
    .unwrap();
    // Isolated Rust jobs and warm-build commands use /run/motor/target on
    // every Linux runner, even when the warm checkout has no Cargo manifest.
    let fixed_target = format!("{}:/run/motor/target", prepared.target.display());
    if rust || writer {
        assert_eq!(env["CARGO_TARGET_DIR"], "/run/motor/target", "{case}");
        let mut fill_environment = BTreeMap::new();
        crate::compile_cache::cargo_environment(
            &mut fill_environment,
            scratch.path(),
            &setup.request.tree_hash,
        );
        assert_eq!(
            env["CARGO_BUILD_BUILD_DIR"], "/run/motor/target/bd/{workspace-path-hash}",
            "{case}"
        );
        assert_eq!(
            env["CARGO_BUILD_BUILD_DIR"], fill_environment["CARGO_BUILD_BUILD_DIR"],
            "{case}"
        );
        assert!(read_write.contains(&fixed_target), "{case}: {read_write:?}");
        assert!(
            destinations.contains(&PathBuf::from("/run/motor/target")),
            "{case}: {destinations:?}"
        );
    } else {
        assert_eq!(
            env["CARGO_TARGET_DIR"],
            prepared.target.to_string_lossy(),
            "{case}"
        );
        assert!(
            read_only.is_empty() && read_write.is_empty() && destinations.is_empty(),
            "{case}"
        );
    }
    if boat || tenant {
        // Hosted runners have no shared compile cache: no wrapper, no sccache
        // settings and no cache mount.
        assert!(!env.contains_key("RUSTC_WRAPPER"), "{case}: {env:?}");
        assert!(
            !env.keys().any(|key| key.starts_with("SCCACHE_")),
            "{case}: {env:?}"
        );
        assert!(
            !read_only
                .iter()
                .chain(&read_write)
                .any(|mount| mount.ends_with(":/motor-cache")),
            "{case}"
        );
        assert!(
            !destinations.contains(&PathBuf::from("/motor-cache")),
            "{case}"
        );
    } else if rust || writer {
        assert_eq!(
            env["RUSTC_WRAPPER"],
            if supervisor {
                "/motor-tools/prefrontal-build-slot"
            } else {
                "sccache"
            },
            "{case}"
        );
        assert_eq!(env["SCCACHE_DIR"], "/motor-cache", "{case}");
        assert_eq!(
            env["SCCACHE_LOCAL_RW_MODE"],
            if writer { "READ_WRITE" } else { "READ_ONLY" },
            "{case}"
        );
        let mounts = if writer { &read_write } else { &read_only };
        assert!(
            mounts.iter().any(|mount| mount.ends_with(":/motor-cache")),
            "{case}: {mounts:?}"
        );
        assert!(
            destinations.contains(&PathBuf::from("/motor-cache")),
            "{case}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_launch_cache_environment_preserves_wrapper_precedence() {
    for rust in [false, true] {
        for supervisor in [false, true] {
            for configured in [false, true] {
                let scratch = ScratchDir::new("motor-reader-launch-env");
                if rust {
                    fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
                }
                if configured {
                    fs::create_dir_all(scratch.join(".cargo")).unwrap();
                    fs::write(
                        scratch.join(".cargo/config.toml"),
                        "[build]\nrustc-wrapper='sentinel'\n",
                    )
                    .unwrap();
                }
                let mut config = Config::new(scratch.join("state"), "main");
                config.isolate_jobs = true;
                config.sccache_size_gib = 17;
                let mut setup = setup(scratch.path());
                setup
                    .request
                    .env
                    .insert("RUSTC_WRAPPER".into(), "submitted-sentinel".into());
                setup
                    .request
                    .env
                    .insert("CARGO_INCREMENTAL".into(), "1".into());
                setup
                    .request
                    .env
                    .insert("CARGO_NET_OFFLINE".into(), "false".into());
                let observed = Arc::new(Mutex::new(None));
                let prepared = Prepared {
                    host_cwd: scratch.path().into(),
                    target: scratch.join("target"),
                    wrapper: supervisor.then(|| "/motor-tools/prefrontal-build-slot".into()),
                    sandbox: Some(Box::new(ObservedIsolationLauncher(observed.clone()))),
                    vm: None,
                };
                let error = launch_error(HostBackend.launch(
                    &config,
                    &trees(&config),
                    &setup,
                    &prepared,
                    2,
                ));
                assert_eq!(error.to_string(), "isolation launcher observed");
                let observed = observed.lock().unwrap();
                let env = &observed.as_ref().unwrap().env;
                let expected = if supervisor {
                    Some("/motor-tools/prefrontal-build-slot")
                } else if rust && !configured {
                    Some("sccache")
                } else {
                    None
                };
                assert_eq!(env.get("RUSTC_WRAPPER").map(String::as_str), expected);
                if rust {
                    assert_eq!(env["CARGO_TARGET_DIR"], "/run/motor/target");
                    assert_eq!(env["CARGO_HOME"], "/motor-home/cargo");
                    assert_eq!(env["CARGO_NET_OFFLINE"], "true");
                    assert!(!env.contains_key("CARGO_INCREMENTAL"));
                    assert_eq!(env["SCCACHE_DIR"], "/motor-cache");
                    assert_eq!(env["SCCACHE_CACHE_SIZE"], "17G");
                    assert_eq!(env["SCCACHE_LOCAL_RW_MODE"], "READ_ONLY");
                    assert_eq!(env["SCCACHE_IGNORE_SERVER_IO_ERROR"], "1");
                } else {
                    assert!(!env.keys().any(|key| key.starts_with("SCCACHE_")));
                    assert_eq!(env["CARGO_TARGET_DIR"], prepared.target.to_string_lossy());
                }
            }
        }
    }
}

/// With the remote cache disabled, these expected environments follow the
/// local-cache rules for each role and unit kind, with the per-workspace
/// intermediate-folder setting added. These values are written independently
/// of the code under test, so a change to either side shows up as a difference.
///
/// The fixture is a Cargo workspace at `<scratch>/workspace`, an inherited
/// `RUSTFLAGS=-C debuginfo=1`, and `SCCACHE_LOCAL_RW_MODE`, `SCCACHE_DIR` and
/// `SCCACHE_BUCKET` exported by the runner's own environment.
#[cfg(target_os = "linux")]
#[test]
fn switched_off_environments_match_the_base_runner_for_every_role_and_kind() {
    // Base clears RUSTC_WRAPPER and every SCCACHE_* name whenever it has no
    // shared compile cache, and replaces them on the build server with its own
    // read-only local level 1.
    const BUILD_SERVER_JOB: &[(&str, &str)] = &[
        (
            "CARGO_BUILD_BUILD_DIR",
            "/run/motor/target/bd/{workspace-path-hash}",
        ),
        ("CARGO_HOME", "/motor-home/cargo"),
        ("CARGO_NET_OFFLINE", "true"),
        ("CARGO_PROFILE_DEV_DEBUG", "line-tables-only"),
        ("CARGO_PROFILE_TEST_DEBUG", "line-tables-only"),
        ("CARGO_TARGET_DIR", "/run/motor/target"),
        ("RUSTC_WRAPPER", "sccache"),
        ("RUSTFLAGS", "-C debuginfo=1"),
        ("SCCACHE_CACHE_SIZE", "200G"),
        ("SCCACHE_DIR", "/motor-cache"),
        ("SCCACHE_IGNORE_SERVER_IO_ERROR", "1"),
        ("SCCACHE_LOCAL_RW_MODE", "READ_ONLY"),
    ];
    // A build-server fill also makes the local level 1 writable, compiles
    // dependencies with Cargo's incremental flag, and gets its own sccache
    // server on an abstract socket named from the instance and the fill id.
    // The runner strips every SCCACHE_* value it inherited before adding its
    // own, so base's fill keeps only the runner's names.
    const BUILD_SERVER_FILL: &[(&str, &str)] = &[
        (
            "CARGO_BUILD_BUILD_DIR",
            "/run/motor/target/bd/{workspace-path-hash}",
        ),
        ("CARGO_INCREMENTAL", "1"),
        ("CARGO_HOME", "/motor-home/cargo"),
        ("CARGO_NET_OFFLINE", "true"),
        ("CARGO_PROFILE_DEV_DEBUG", "line-tables-only"),
        ("CARGO_PROFILE_TEST_DEBUG", "line-tables-only"),
        ("CARGO_TARGET_DIR", "/run/motor/target"),
        ("RUSTC_WRAPPER", "sccache"),
        ("RUSTFLAGS", "-C debuginfo=1"),
        ("SCCACHE_CACHE_SIZE", "200G"),
        ("SCCACHE_DIR", "/motor-cache"),
        ("SCCACHE_IGNORE_SERVER_IO_ERROR", "1"),
        ("SCCACHE_LOCAL_RW_MODE", "READ_WRITE"),
    ];
    // Boat and tenant VMs have no shared compile cache, so base strips both
    // the wrapper and every cache setting, and the Cargo environment that goes
    // with them; a Rust job there keeps the fixed output layout and debug defaults.
    const HOSTED_JOB: &[(&str, &str)] = &[
        (
            "CARGO_BUILD_BUILD_DIR",
            "/run/motor/target/bd/{workspace-path-hash}",
        ),
        ("CARGO_PROFILE_DEV_DEBUG", "line-tables-only"),
        ("CARGO_PROFILE_TEST_DEBUG", "line-tables-only"),
        ("CARGO_TARGET_DIR", "/run/motor/target"),
        ("RUSTFLAGS", "-C debuginfo=1"),
    ];
    // Those roles have no writer, so with the switch off a hosted job and a
    // hosted fill share one set.
    const HOSTED_FILL: &[(&str, &str)] = HOSTED_JOB;

    let exported = [
        ("SCCACHE_LOCAL_RW_MODE", "operator-mode"),
        ("SCCACHE_DIR", "/operator/cache"),
        ("SCCACHE_BUCKET", "operator-bucket"),
    ];
    // (case, boat, tenant, fill, pinned environment)
    type Case<'a> = (&'a str, bool, bool, bool, &'a [(&'a str, &'a str)]);
    let cases: [Case; 6] = [
        ("build-server job", false, false, false, BUILD_SERVER_JOB),
        ("build-server fill", false, false, true, BUILD_SERVER_FILL),
        ("boat job", true, false, false, HOSTED_JOB),
        ("boat fill", true, false, true, HOSTED_FILL),
        ("tenant job", false, true, false, HOSTED_JOB),
        ("tenant fill", false, true, true, HOSTED_FILL),
    ];
    for (case, boat, tenant, fill, pinned) in cases {
        let scratch = ScratchDir::new("motor-switch-off-golden");
        fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
        let mut config = Config::new(scratch.join("state"), "main");
        config.isolate_jobs = true;
        config.boat_profile = boat;
        config.tenant_vm = tenant;
        let mut setup = setup(scratch.path());
        setup.base = fill;
        let prepared = Prepared {
            host_cwd: scratch.path().into(),
            target: scratch.join("target"),
            wrapper: None,
            sandbox: None,
            vm: None,
        };
        // The switch is off: nothing starts the gateway, so no generation is
        // served and the unit must look exactly as it did before the cache.
        assert!(config.unit_remote_cache(fill).is_none(), "{case}");
        let mut env: BTreeMap<String, String> = exported
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        env.insert("RUSTFLAGS".into(), "-C debuginfo=1".into());
        compile_cache_environment(&config, &setup, &prepared.environment_inputs(), &mut env)
            .unwrap();
        let mut expected: BTreeMap<String, String> = pinned
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        if fill && !boat && !tenant {
            let uds = config.writer_sccache_server_uds(setup.id);
            assert!(uds.starts_with("\\x00motor-sccache-"), "{case}");
            expected.insert("SCCACHE_SERVER_UDS".into(), uds);
        }
        assert_eq!(env, expected, "{case}");
    }
}

/// Nothing the runner inherited survives into a unit the remote cache can be
/// on for, and everything base kept survives into one it cannot be on for.
/// Which of the two applies depends on the switch, never on nothing: with the
/// switch off a unit's environment is exactly what it was before the cache.
#[cfg(target_os = "linux")]
#[test]
fn inherited_sccache_and_aws_settings_follow_the_switch_state() {
    let inherited = || {
        BTreeMap::from([
            ("SCCACHE_LOG".to_string(), "trace".to_string()),
            ("AWS_ACCESS_KEY_ID".to_string(), "real-key".to_string()),
            (
                "AWS_SECRET_ACCESS_KEY".to_string(),
                "real-secret".to_string(),
            ),
            ("AWS_EC2_METADATA_DISABLED".to_string(), "false".to_string()),
            ("RUSTFLAGS".to_string(), "-C debuginfo=1".to_string()),
        ])
    };
    let run = |boat: bool, tenant: bool, fill: bool, isolate: bool| {
        let scratch = ScratchDir::new("motor-cache-scrub");
        fs::write(scratch.join("Cargo.toml"), "[workspace]\n").unwrap();
        let mut config = Config::new(scratch.join("state"), "main");
        config.isolate_jobs = isolate;
        config.remote_cache = !boat && !tenant;
        config.boat_profile = boat;
        config.tenant_vm = tenant;
        let mut setup = setup(scratch.path());
        setup.base = fill;
        let prepared = Prepared {
            host_cwd: scratch.path().into(),
            target: scratch.join("target"),
            wrapper: None,
            sandbox: None,
            vm: None,
        };
        let available = config.remote_cache_available(fill).is_some();
        let mut env = inherited();
        compile_cache_environment(&config, &setup, &prepared.environment_inputs(), &mut env)
            .unwrap();
        (available, env)
    };

    // A build-server unit with the switch on: an inherited sccache or AWS
    // setting would override the local level-1 values or point the tool at a
    // store the unit may not use, so none of them survives.
    for fill in [false, true] {
        let (available, env) = run(false, false, fill, true);
        assert!(available, "fill={fill}");
        assert!(env.keys().all(|key| !key.starts_with("AWS_")), "{env:?}");
        assert_eq!(env.get("SCCACHE_LOG"), None, "fill={fill}: {env:?}");
        assert_eq!(env["RUSTFLAGS"], "-C debuginfo=1", "fill={fill}");
    }

    // Without isolation the switch is ignored, so the unit keeps base's
    // environment, inherited values included.
    for fill in [false, true] {
        let (available, env) = run(false, false, fill, false);
        assert!(!available, "fill={fill}");
        assert_eq!(env["AWS_ACCESS_KEY_ID"], "real-key", "fill={fill}");
        assert_eq!(env["AWS_SECRET_ACCESS_KEY"], "real-secret", "fill={fill}");
        assert_eq!(env["AWS_EC2_METADATA_DISABLED"], "false", "fill={fill}");
        assert_eq!(env["SCCACHE_LOG"], "trace", "fill={fill}");
        assert_eq!(env["RUSTFLAGS"], "-C debuginfo=1", "fill={fill}");
    }

    // Boat and tenant VMs leave the runner switch off in these baseline cases, so
    // the scrub never runs for them. What their units keep is base's own
    // answer: every SCCACHE_* value is stripped because these profiles have no
    // shared compile cache, while an AWS setting, which base never touched,
    // stays.
    for (boat, tenant) in [(true, false), (false, true)] {
        for fill in [false, true] {
            let (available, env) = run(boat, tenant, fill, true);
            let case = format!("boat={boat} tenant={tenant} fill={fill}");
            assert!(!available, "{case}");
            assert_eq!(env["AWS_ACCESS_KEY_ID"], "real-key", "{case}");
            assert_eq!(env["AWS_SECRET_ACCESS_KEY"], "real-secret", "{case}");
            assert_eq!(env["AWS_EC2_METADATA_DISABLED"], "false", "{case}");
            assert_eq!(env.get("SCCACHE_LOG"), None, "{case}: {env:?}");
            assert_eq!(env["RUSTFLAGS"], "-C debuginfo=1", "{case}");
        }
    }
}

#[test]
fn a_long_job_command_in_the_unit_description_does_not_refuse_the_listing() {
    // systemd-run puts the whole command line in the description column, so
    // a caller's long command produced a row of several kilobytes and every
    // later admission failed with "listing exceeds row limit".
    let long = "x".repeat(64 * 1024);
    let listing = format!(
        "motor-job-a.service loaded active running [systemd-run] /bin/bash -c {long}\n\
         motor-job-b.service loaded inactive dead [systemd-run] /bin/bash -c true\n"
    );
    let units = super::parse_live_job_units(listing.as_bytes()).unwrap();
    assert_eq!(
        units.into_iter().collect::<Vec<_>>(),
        vec!["motor-job-a.service"]
    );
}

#[test]
fn the_listing_stays_bounded_by_rows_and_total_size() {
    let rows: String = (0..10_001)
        .map(|i| format!("motor-job-{i}.service loaded active running d\n"))
        .collect();
    assert!(super::parse_live_job_units(rows.as_bytes()).is_err());
    let huge = vec![b'x'; 64 * 1024 * 1024 + 1];
    assert!(super::parse_live_job_units(&huge).is_err());
}
