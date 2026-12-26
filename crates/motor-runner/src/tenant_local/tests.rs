use super::unix::{
    bind, private_directory, serve_listeners, serve_tenant_local, trusted_ancestors,
    validate_directory, UnixChannel,
};
use super::*;
use cortexkit_test_support::ScratchDir;
use motor_protocol::{
    read_frame_async, write_frame_async, Frame, LeasePurpose, Uuid, VerifiedLease,
};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use tokio::net::UnixStream;

fn owner() -> u32 {
    // SAFETY: geteuid has no arguments or preconditions.
    unsafe { libc::geteuid() }
}

#[test]
fn vm_channel_directory_requires_exact_owner_and_nonwritable_group() {
    let directory = SocketDirectory::new();
    assert!(validate_directory(&directory.0, owner(), 0o750).is_err());
    std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o750)).unwrap();
    assert!(validate_directory(&directory.0, owner(), 0o750).is_ok());
    assert!(validate_directory(&directory.0, owner() ^ 1, 0o750).is_err());
    std::fs::set_permissions(&directory.0, std::fs::Permissions::from_mode(0o770)).unwrap();
    assert!(validate_directory(&directory.0, owner(), 0o750).is_err());
}

async fn closes_unlisted_peer_before_reading(channel: UnixChannel, path: &Path) {
    let task = tokio::spawn(async move {
        // Any accepted stream would wait for bytes that the client never sends.
        channel.accept().await.unwrap().read_u8().await
    });
    let mut client = UnixStream::connect(path).await.unwrap();
    let mut data = [0];
    let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut data)).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(read.expect("peer was not closed promptly").unwrap(), 0);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn vm_tenant_refuses_unlisted_unix_uid_before_reading() {
    let directory = SocketDirectory::new();
    let mut config = Config::new("/runner", "vm-test");
    config.backend = BackendKind::MacosVm;
    config.vm_tenant_test_platform = Some("macos-arm64");
    config.vm_tenant_channels = Some(directory.0.clone());
    config.vm_tenant_host = Some((owner() ^ 1).to_string());
    check_vm_options(&config).unwrap();
    let host = config.vm_tenant_host.unwrap().parse().unwrap();
    let listener = bind(&directory.0, "jobs.sock", owner()).unwrap();
    closes_unlisted_peer_before_reading(
        UnixChannel(listener, Some(host)),
        &directory.0.join("jobs.sock"),
    )
    .await;

    let listener = bind(&directory.0, "jobs.sock", owner()).unwrap();
    let channel = UnixChannel(listener, Some(owner()));
    let mut client = UnixStream::connect(directory.0.join("jobs.sock"))
        .await
        .unwrap();
    client.write_u8(42).await.unwrap();
    let mut server = tokio::time::timeout(Duration::from_secs(5), channel.accept())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(server.read_u8().await.unwrap(), 42);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[tokio::test]
#[ignore = "requires a dedicated runner-owned 0750 directory below root-owned ancestors"]
async fn operator_macos_vm_channels_check_uid_before_reading() {
    let directory = std::env::var_os("MOTOR_TEST_VM_TENANT_DIRECTORY")
        .expect("set a dedicated empty test directory");
    let directory = Path::new(&directory);
    assert_eq!(std::fs::read_dir(directory).unwrap().count(), 0);
    let (jobs, events, admin) = super::unix::bind_vm_channels(directory, owner() ^ 1).unwrap();
    for (name, channel) in [
        ("jobs.sock", jobs),
        ("events.sock", events),
        ("admin.sock", admin),
    ] {
        let path = directory.join(name);
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(metadata.uid(), owner());
        assert_eq!(metadata.gid(), std::fs::metadata(directory).unwrap().gid());
        assert_eq!(metadata.mode() & 0o7777, 0o660);
        closes_unlisted_peer_before_reading(channel, &path).await;
        std::fs::remove_file(path).unwrap();
    }
}
struct SocketDirectory(std::path::PathBuf);
impl SocketDirectory {
    fn new() -> Self {
        // Process scratch includes a kernel start-time identity. Socket paths
        // need the shorter shared root to fit Darwin's sun_path limit.
        let root = cortexkit_test_support::scratch_root();
        let path = root.parent().unwrap().join(format!(
            "s{:x}-{:x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }
}
impl Drop for SocketDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn hello() -> Frame {
    Frame::Hello {
        return_paths: false,
        return_chunked_max_bytes: None,
        job_vm_memory_mib: None,
        return_chunked: false,
        queue_move: false,
        sibling_paths: false,
        dependency_deltas: false,
        payload_records: false,
        protocol_version: 1,
        started: true,
        default_branch_tip: false,
        gate_jobs: false,
        platforms: vec![],
    }
}
async fn next(socket: &mut UnixStream) -> Option<Frame> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_frame_async(socket).await.unwrap() {
                Some(Frame::Heartbeat { .. }) => {}
                frame => return frame,
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn local_tenant_sockets_only_replace_owned_dead_socket_nodes() {
    let socket_directory = SocketDirectory::new();
    let directory = socket_directory.0.clone();
    let path = directory.join("jobs.sock");
    std::fs::write(&path, "not a socket").unwrap();
    assert!(bind(&directory, "jobs.sock", owner()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"not a socket");
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("absent", &path).unwrap();
    assert!(bind(&directory, "jobs.sock", owner()).is_err());
    std::fs::remove_file(&path).unwrap();
    let listener = bind(&directory, "jobs.sock", owner()).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert!(bind(&directory, "jobs.sock", owner()).is_err());
    assert!(private_directory(&directory, owner() + 1).is_err());
    drop(listener);
    let _listener = bind(&directory, "jobs.sock", owner()).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(bind(&directory, "events.sock", owner()).is_err());
    assert!(trusted_ancestors(Path::new("relative")).is_err());
    let link = directory.join("link");
    std::os::unix::fs::symlink(&directory, &link).unwrap();
    assert!(private_directory(&link, owner()).is_err());
}

#[tokio::test]
async fn local_tenant_channels_require_lease_preserve_purpose_and_cancel_via_admin() {
    let scratch = ScratchDir::new("tenant-channels");
    let socket_directory = SocketDirectory::new();
    let directory = socket_directory.0.clone();
    let mut config = crate::Config::new(scratch.join("state"), "local-tenant");
    assert!(config.tenant_socket_dir.is_none());
    config.manual_tick = true;
    config.free_space_floor_bytes = 0;
    config.tenant_vm = true;
    let runner = Runner::open(config).unwrap();
    assert!(serve_tenant_local(runner.clone(), &directory)
        .await
        .is_err());
    let jobs = bind(&directory, "jobs.sock", owner()).unwrap();
    let events = bind(&directory, "events.sock", owner()).unwrap();
    let admin = bind(&directory, "admin.sock", owner()).unwrap();
    let task = tokio::spawn(serve_listeners(runner.clone(), jobs, events, admin));
    let mut client = UnixStream::connect(directory.join("jobs.sock"))
        .await
        .unwrap();
    write_frame_async(&mut client, &hello()).await.unwrap();
    assert!(next(&mut client).await.is_none());
    let id = Uuid::now_v7();
    let mut client = UnixStream::connect(directory.join("jobs.sock"))
        .await
        .unwrap();
    write_frame_async(
        &mut client,
        &Frame::VerifiedLease(VerifiedLease {
            jti: id,
            purpose: LeasePurpose::Attach,
            sub: "acct:test".into(),
            vcpus: 1,
            mem_mib: Some(16384),
            mem_burst_mib: None,
            workspace_key_hash: None,
            mirror_reports: false,
            cache_write: false,
            platform: "linux-x64".into(),
            net: false,
            max_s: 30,
            exp: u64::MAX / 1000,
        }),
    )
    .await
    .unwrap();
    write_frame_async(&mut client, &hello()).await.unwrap();
    assert!(matches!(next(&mut client).await, Some(Frame::Hello { .. })));
    write_frame_async(&mut client, &Frame::Status)
        .await
        .unwrap();
    assert!(next(&mut client).await.is_none());
    assert!(!runner.has_job_record(id));
    assert!(dispatch(
        runner.clone(),
        TenantAgentRequest::RecoverWorkspace { budget_ms: 1 }
    )
    .await
    .is_err());
    assert_eq!(
        dispatch(runner.clone(), TenantAgentRequest::Cancel { job_id: id })
            .await
            .unwrap(),
        json!({"ok":true})
    );
    assert!(runner.has_job_record(id));
    let mut event_client = UnixStream::connect(directory.join("events.sock"))
        .await
        .unwrap();
    let len = event_client.read_u32().await.unwrap();
    let mut bytes = vec![0; len as usize];
    event_client.read_exact(&mut bytes).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["type"],
        "event_replay"
    );
    let mut admin_client = UnixStream::connect(directory.join("admin.sock"))
        .await
        .unwrap();
    let request = br#"{"op":"resume"}"#;
    admin_client.write_u32(request.len() as u32).await.unwrap();
    admin_client.write_all(request).await.unwrap();
    let len = admin_client.read_u32().await.unwrap();
    let mut reply = vec![0; len as usize];
    admin_client.read_exact(&mut reply).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&reply).unwrap(),
        json!({"ok":true})
    );
    drop(client);
    drop(event_client);
    drop(admin_client);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}
