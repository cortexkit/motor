use super::*;

const CONTENT: &str = r#"{"owner":"nightly-check","expires_at":"2026-01-01T04:00:00Z"}"#;

fn config(f: &Fixture, window: Option<&str>) -> (Config, PathBuf, PathBuf) {
    let mut config = platform_config(f, BackendKind::WindowsVm);
    if let Some(window) = window {
        let path = config.vm_config.as_ref().unwrap();
        let text = fs::read_to_string(path).unwrap();
        fs::write(path, format!("{text}hold_window = '{window}'\n")).unwrap();
    }
    config.manual_tick = true;
    f.clock.store(1_767_238_200_000, Ordering::SeqCst); // 2026-01-01 03:30 UTC.
    let hold = f.scratch.join("hold");
    let grant = f.scratch.join("grant");
    fs::create_dir(&hold).unwrap();
    fs::create_dir(&grant).unwrap();
    config.macos_hold_paths = Some((hold.clone(), grant.clone()));
    (config, hold.join("hold.json"), grant.join("granted.json"))
}

#[test]
fn honoured_hold_refuses_hyperv_run() {
    let f = Fixture::new();
    let (config, hold, grant) = config(&f, Some("always"));
    fs::write(hold, CONTENT).unwrap();
    let runner = Runner::open_with_backend(config, Box::new(backend::HostBackend)).unwrap();
    let (mut request, _) = f.run("must not start");
    request.platform = Some(Platform::Windows);
    let id = request.job_id;
    assert!(matches!(
        runner.accept(request).unwrap(),
        Admission::Refused(RefusalReason::RunnerDraining)
    ));
    let terminal = runner.job_status(id).unwrap().terminal.unwrap();
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(terminal.refusal_detail(), Some("runner_draining"));
    assert_eq!(fs::read_to_string(grant).unwrap(), CONTENT);
    assert_eq!(
        runner
            .runner_status()
            .health
            .unwrap()
            .admission_blocked
            .as_deref(),
        Some("held for nightly-check until 2026-01-01T04:00:00Z (granted: true)")
    );
}

#[test]
fn hyperv_cleanup_must_finish_before_hold_is_granted() {
    let f = Fixture::new();
    let (config, hold, grant) = config(&f, Some("03:00-05:00"));
    let runner = Runner::open_with_backend(config, Box::new(backend::HostBackend)).unwrap();
    let id = Uuid::now_v7();
    let runtime = &runner.config().windows_runtime;
    runtime.set_cleanup_pending(id, true);
    fs::write(hold, CONTENT).unwrap();
    runner.tick().unwrap();
    assert!(!grant.exists());
    assert_eq!(
        runner
            .runner_status()
            .health
            .unwrap()
            .admission_blocked
            .as_deref(),
        Some("held for nightly-check until 2026-01-01T04:00:00Z (granted: false)")
    );

    runtime.set_cleanup_pending(id, false);
    runner.tick().unwrap();
    assert_eq!(fs::read_to_string(grant).unwrap(), CONTENT);
}

#[test]
fn unset_hyperv_window_ignores_hold() {
    let f = Fixture::new();
    let (config, hold, grant) = config(&f, None);
    fs::write(hold, CONTENT).unwrap();
    let runner = Runner::open_with_backend(config, Box::new(backend::HostBackend)).unwrap();
    let (mut request, _) = f.run("not uploaded");
    request.platform = Some(Platform::Windows);
    assert!(matches!(
        runner.accept(request).unwrap(),
        Admission::Accepted(_)
    ));
    assert!(!grant.exists());
    assert_eq!(
        runner.runner_status().health.unwrap().admission_blocked,
        None
    );
}
