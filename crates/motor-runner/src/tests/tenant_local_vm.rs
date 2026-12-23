use super::{
    platform_refusal::{macos_request, platform_config},
    tenant::{connect, frame, lease},
    *,
};
use motor_protocol::{write_frame_async, LeasePurpose};

fn mac_config(fixture: &Fixture) -> Config {
    let mut config = platform_config(fixture, BackendKind::MacosVm);
    config.vm_tenant_channels = Some(fixture.scratch.join("channels"));
    config.vm_tenant_host = Some(unsafe { libc::geteuid() }.to_string());
    config.manual_tick = true;
    config
}

async fn mac_admission(fixture: &Fixture, runner: &Runner) {
    for (memory, vcpus, rejected) in [
        (6145, 4, Some("mem_mib")),
        (6144, 3, Some("vcpus")),
        (6144, 4, None),
    ] {
        let mut run = macos_request(fixture);
        let id = run.job_id;
        run.timeout = Some(30);
        run.weight_hint = Some(vcpus);
        let mut lease = lease(id, LeasePurpose::Run);
        lease.platform = "macos-arm64".into();
        lease.vcpus = vcpus;
        lease.mem_mib = Some(memory);
        lease.mem_burst_mib = Some(9000);
        lease.workspace_key_hash = Some("broker-affinity-key".into());
        let (mut client, task) = connect(runner, lease).await;
        write_frame_async(&mut client, &Frame::Run(run))
            .await
            .unwrap();
        let response = frame(&mut client).await.unwrap();
        if let Some(field) = rejected {
            let Frame::Refusal(refusal) = response else {
                panic!("expected pre-upload refusal, got {response:?}");
            };
            assert_eq!(refusal.reason, RefusalReason::RequestRejected);
            assert!(refusal.detail.unwrap().contains(field));
            assert!(frame(&mut client).await.is_none());
        } else {
            assert!(matches!(response, Frame::Accepted(_)), "{response:?}");
            let job: Job = read_json(&runner.record_path(id)).unwrap();
            assert_eq!(
                job.workspace_key_hash.as_deref(),
                Some("broker-affinity-key")
            );
            assert_eq!(job.memory_burst_mib, None);
            assert!(job.mem_over_mib_ms.is_none());
            assert_eq!(job.state, JobState::AwaitingBundles);
        }
        drop(client);
        task.await.unwrap().unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn macos_lease_admits_and_validates_fixed_vm_size_before_upload() {
    let fixture = Fixture::new();
    let mut config = mac_config(&fixture);
    config.vm_tenant_test_platform = Some("macos-arm64");
    let runner = Runner::open_with_backend(config, Box::new(backend::HostBackend)).unwrap();
    mac_admission(&fixture, &runner).await;
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[tokio::test]
#[ignore = "requires the native macOS runner's motor user"]
async fn operator_macos_vm_lease_admission() {
    let fixture = Fixture::new();
    let runner = Runner::open(mac_config(&fixture)).unwrap();
    mac_admission(&fixture, &runner).await;
}

#[cfg(target_os = "linux")]
#[test]
fn vm_admin_status_bounds_warm_keys_and_orders_by_disk_publication_time() {
    let fixture = Fixture::new();
    let mut config = mac_config(&fixture);
    config.vm_tenant_test_platform = Some("macos-arm64");
    let runner = Runner::open_with_backend(config, Box::new(backend::HostBackend)).unwrap();
    let targets = runner.config().state_root.join("targets");
    fs::create_dir_all(&targets).unwrap();
    for i in 0..68 {
        let disk = format!("{i:064x}");
        let image = fs::File::create(targets.join(format!("{disk}.img"))).unwrap();
        image
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(i))
            .unwrap();
        if i != 67 {
            let note = targets.join(format!("{disk}.workspace-key.json"));
            fs::write(note, format!("\"hash-{i}\"")).unwrap();
        }
    }
    // A surviving workspace-key file alone is not evidence that the disk is still held.
    fs::remove_file(targets.join(format!("{:064x}.img", 66))).unwrap();
    let status = runner.tenant_admin_status().unwrap();
    let expected = (2..=65)
        .rev()
        .map(|i| format!("hash-{i}"))
        .collect::<Vec<_>>();
    assert_eq!(status["warm"], serde_json::json!(expected));
}

#[cfg(target_os = "linux")]
#[test]
fn windows_lease_uses_configured_memory_and_an_offline_matching_run() {
    let fixture = Fixture::new();
    let mut config = platform_config(&fixture, BackendKind::WindowsVm);
    config.vm_tenant_test_platform = Some("windows-x64");
    config.vm_tenant_channels = Some("tenant-windows-test".into());
    config.vm_tenant_host = Some("S-1-5-80-123-456-789-1001-1002".into());
    config.manual_tick = true;
    let runner = Runner::open_with_backend(config, Box::new(backend::HostBackend)).unwrap();
    let status = runner.tenant_admin_status().unwrap();
    assert_eq!(status["vm_memory_mib"], 16384);
    assert_eq!(status["vm_vcpus"], 4);
    assert_eq!(status["slots_free"], 1);
    let (mut run, _) = fixture.run("exit 0");
    run.platform = Some(Platform::Windows);
    run.timeout = Some(30);
    run.weight_hint = Some(4);
    let mut lease = lease(run.job_id, LeasePurpose::Run);
    lease.platform = "windows-x64".into();
    lease.vcpus = 4;
    lease.mem_mib = Some(16385);
    assert!(crate::tenant::matches(
        runner.config().tenant_platform(),
        &lease,
        &run
    ));
    let mut outbound = run.clone();
    outbound.network = Some(Network::Outbound);
    lease.net = true;
    assert!(!crate::tenant::matches(
        runner.config().tenant_platform(),
        &lease,
        &outbound
    ));
    lease.net = false;
    lease.max_s = 29;
    assert!(!crate::tenant::matches(
        runner.config().tenant_platform(),
        &lease,
        &run
    ));
    assert!(matches!(
        runner.accept_tenant(run, &lease).unwrap(),
        Admission::Refused(RefusalReason::RequestRejected)
    ));
    assert!(runner
        .job_status(lease.jti)
        .unwrap()
        .terminal
        .unwrap()
        .refusal_detail()
        .unwrap()
        .contains("16384 MiB"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_windows_job_books_four_vcpus_on_a_vm_with_more_processors() {
    let fixture = Fixture::new();
    let mut config = platform_config(&fixture, BackendKind::WindowsVm);
    config.vm_tenant_test_platform = Some("windows-x64");
    config.vm_tenant_channels = Some("tenant-windows-test".into());
    config.vm_tenant_host = Some("S-1-5-80-123-456-789-1001-1002".into());
    config.manual_tick = true;
    let path = config.vm_config.clone().unwrap();
    let mut settings = fs::read_to_string(&path).unwrap();
    settings.push_str("vm_processors = 8\n");
    fs::write(&path, settings).unwrap();
    let runner = Runner::open_with_backend(config, Box::new(backend::HostBackend)).unwrap();
    let vm = runner.config().windows.as_ref().unwrap();
    assert_eq!(vm.vm_processors, Some(8));

    let status = runner.tenant_admin_status().unwrap();
    assert_eq!(status["vm_vcpus"], 4);
    assert_eq!(status["slots_total"], 1);
    assert_eq!(status["slots_free"], 1);

    let submit = |vcpus| {
        let (mut run, _) = fixture.run("exit 0");
        run.platform = Some(Platform::Windows);
        run.timeout = Some(30);
        run.weight_hint = Some(vcpus);
        let mut lease = lease(run.job_id, LeasePurpose::Run);
        lease.platform = "windows-x64".into();
        lease.vcpus = vcpus;
        lease.mem_mib = Some(8192);
        (lease.jti, runner.accept_tenant(run, &lease).unwrap())
    };
    let (refused, admission) = submit(8);
    assert!(matches!(
        admission,
        Admission::Refused(RefusalReason::RequestRejected)
    ));
    let terminal = runner.job_status(refused).unwrap().terminal.unwrap();
    assert!(terminal
        .refusal_detail()
        .unwrap()
        .contains("lease vcpus must equal 4"));
    let (_, admission) = submit(4);
    assert!(
        !matches!(admission, Admission::Refused(_)),
        "a lease of the booked size was refused"
    );
    let status = runner.tenant_admin_status().unwrap();
    assert_eq!(status["slots_free"], 0);
}
