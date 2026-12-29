use super::*;
use std::{sync::mpsc, thread};

const MOD: &str = "module github.com/motor-fixtures/dependency\n\ngo 1.24\n";
const VERSION_DIR: &str = "go-proxy/github.com/motor-fixtures/dependency/@v";

fn publish_fixture(cargo_home: &Path) -> io::Result<go_modules::Outcome> {
    let proxy = cargo_home.join("go-proxy");
    host::create_dir(&proxy)?;
    host::set_permissions(proxy, host::Permissions::from_mode(0o700))?;
    let dir = cargo_home.join(VERSION_DIR);
    host::create_dir_all(&dir)?;
    host::write(dir.join("v1.0.0.mod"), MOD)?;
    host::write(dir.join("v1.0.0.info"), br#"{"Version":"v1.0.0"}"#)?;
    Ok(go_modules::Outcome {
        populated: true,
        advisory: None,
    })
}

#[test]
fn prepared_go_metadata_is_in_the_job_share_not_in_the_checkout_or_shared_cache() {
    let f = Fixture::new();
    let content = "module github.com/motor-fixtures/main\n\ngo 1.24\n";
    write(&f.source.join("Service/go.mod"), content);
    let mut request = f.request();
    request.cwd = "/Users/MOTOR/project/Service".into();
    let shared = f.staging.state.join("prep-cargo");
    write(&shared.join("cached"), "keep this");
    let mirror = f.staging.trees.mirror(&request.repository_root);
    let job = f
        .staging
        .state
        .join("jobs")
        .join(request.job_id.to_string());

    let enclosing = Duration::from_secs(60);
    let prepared = crate::workspace::sharing_tree_listings(|| {
        f.staging.prepare_with_timeout(
            &request,
            Cancellation::default(),
            enclosing,
            |control, objects, snapshot, cwd, cargo_home| {
                control.check().unwrap();
                assert!(control.deadline <= Instant::now() + enclosing);
                assert_eq!(objects.as_path(), mirror);
                assert_eq!(snapshot, request.snapshot_commit);
                assert!(crate::workspace::kept_tree_entries(snapshot).is_some());
                assert_eq!(cwd, Path::new("Service"));
                assert_eq!(cargo_home.as_path(), job.join("cargo-home"));
                publish_fixture(cargo_home.as_path())
            },
        )
    })
    .unwrap();
    assert_eq!(prepared.warnings, "");
    let vm = execution::job_vm_config(
        &prepared,
        &request.workspace_key,
        &f.scratch.join("clone"),
        &f.scratch.join("nonce"),
    )
    .unwrap();
    assert_eq!(vm.network_devices(), 0);
    let cargo = vm
        .shares()
        .iter()
        .find(|s| s.location.tag == "cargo-home")
        .unwrap();
    assert_eq!(cargo.location.guest, Path::new("/opt/motor/job/cargo-home"));
    assert_eq!(cargo.location.host, prepared.cargo_home);
    assert_eq!(
        host::read_to_string(cargo.location.host.join(VERSION_DIR).join("v1.0.0.mod")).unwrap(),
        MOD,
    );
    assert_eq!(
        host::read_to_string(cargo.location.host.join(VERSION_DIR).join("v1.0.0.info")).unwrap(),
        r#"{"Version":"v1.0.0"}"#,
    );
    for checkout in [&f.source, &prepared.workspace] {
        assert_eq!(
            host::read_to_string(checkout.join("Service/go.mod")).unwrap(),
            content
        );
        assert_eq!(
            git(
                checkout,
                &["status", "--porcelain", "--untracked-files=all"]
            ),
            ""
        );
    }
    assert_eq!(host::read_dir(&shared).unwrap().count(), 1);
    assert_eq!(
        host::read_to_string(shared.join("cached")).unwrap(),
        "keep this"
    );
}

#[test]
fn second_job_takes_prep_lock_while_first_jobs_go_download_waits() {
    let f = Fixture::new();
    let first = f.request();
    let mut second = first.clone();
    second.job_id = uuid::Uuid::now_v7();

    let (waiting_tx, waiting_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let hang_guard = Duration::from_secs(30);
    thread::scope(|scope| {
        let staging = &f.staging;
        let waiting = scope.spawn(move || {
            staging.prepare_with_timeout(
                &first,
                Cancellation::default(),
                PREP_TIMEOUT,
                |_, _, _, _, cargo_home| {
                    waiting_tx.send(()).unwrap();
                    release_rx.recv_timeout(hang_guard * 2).unwrap();
                    publish_fixture(cargo_home.as_path())
                },
            )
        });
        waiting_rx
            .recv_timeout(hang_guard)
            .expect("first job reached the Go download");
        scope.spawn(move || {
            let prepared = staging.prepare(&second, Cancellation::default()).unwrap();
            done_tx.send(prepared).unwrap();
        });
        let done = done_rx.recv_timeout(hang_guard);
        release_tx.send(()).unwrap();
        let prepared = done.expect("second job finished preparation while the first waited for Go");
        assert_eq!(prepared.warnings, "");
        assert!(!prepared.cargo_home.join("go-proxy").exists());
        assert!(waiting
            .join()
            .unwrap()
            .unwrap()
            .cargo_home
            .join("go-proxy")
            .is_dir());
    });
}

#[test]
fn real_go_planning_advisory_leaves_no_proxy_and_does_not_stop_setup() {
    let f = Fixture::new();
    write(
        &f.source.join("go.mod"),
        "module github.com/motor-fixtures/main\nfeature not-supported\n",
    );
    let prepared = f
        .staging
        .prepare(&f.request(), Cancellation::default())
        .unwrap();
    assert_eq!(prepared.warnings.lines().count(), 1);
    assert!(prepared
        .warnings
        .starts_with("warning: Go proxy preparation incomplete:"));
    assert!(!prepared.cargo_home.join("go-proxy").exists());
}

#[test]
fn staged_go_download_checks_the_shared_cancellation() {
    let f = Fixture::new();
    let request = f.request();
    let cancel = Cancellation::default();
    let (active_tx, active_rx) = mpsc::channel();
    let (stopped_tx, stopped_rx) = mpsc::channel();
    let result = thread::scope(|scope| {
        let worker_cancel = cancel.clone();
        let staging = &f.staging;
        let request = &request;
        let preparing = scope.spawn(move || {
            staging.prepare_with_timeout(
                request,
                worker_cancel,
                PREP_TIMEOUT,
                |control, _, _, _, _| {
                    active_tx.send(()).unwrap();
                    stopped_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                    match control.check() {
                        Err(go_modules::InputError::Stopped(error)) => Err(error),
                        result => panic!("expected a setup stop, got {result:?}"),
                    }
                },
            )
        });
        active_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        cancel.cancel();
        stopped_tx.send(()).unwrap();
        preparing.join().unwrap()
    });
    assert!(result.err().unwrap().to_string().contains("cancelled"));
    assert!(!f.staging.state.join("prep.lock").exists());
    assert!(!f
        .staging
        .state
        .join("jobs")
        .join(request.job_id.to_string())
        .join("cargo-home")
        .exists());
}

#[test]
fn cancellation_after_go_preparation_discards_the_unshared_proxy() {
    let f = Fixture::new();
    let request = f.request();
    let cancel = Cancellation::default();
    let result = f.staging.prepare_with_timeout(
        &request,
        cancel.clone(),
        PREP_TIMEOUT,
        |_, _, _, _, cargo_home| {
            let outcome = publish_fixture(cargo_home.as_path())?;
            cancel.cancel();
            Ok(outcome)
        },
    );
    assert!(result.err().unwrap().to_string().contains("cancelled"));
    assert!(!f
        .staging
        .state
        .join("jobs")
        .join(request.job_id.to_string())
        .join("cargo-home")
        .exists());
}

#[test]
fn unsafe_go_proxy_destination_fails_platform_preparation() {
    let f = Fixture::new();
    let request = f.request();
    let target = f.scratch.join("untouched");
    write(&target.join("marker"), "not a proxy");
    let result = f.staging.prepare_with_timeout(
        &request,
        Cancellation::default(),
        PREP_TIMEOUT,
        |control, objects, snapshot, cwd, cargo_home| {
            symlink(&target, cargo_home.as_path().join("go-proxy"))?;
            go_modules::prepare(control, objects, snapshot, cwd, cargo_home)
        },
    );
    assert!(result
        .err()
        .unwrap()
        .to_string()
        .contains("unsafe Go proxy staging"));
    assert!(!f
        .staging
        .state
        .join("jobs")
        .join(request.job_id.to_string())
        .join("cargo-home")
        .exists());
    assert!(!f.staging.state.join("prep.lock").exists());
    assert_eq!(
        host::read_to_string(target.join("marker")).unwrap(),
        "not a proxy"
    );
}
