use motor_runner::local_transport::TenantPipe;
use std::{ffi::OsString, io, path::PathBuf, process::Command, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::ClientOptions,
    time::timeout,
};
use windows_service::{
    define_windows_service,
    service::{ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType},
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
};

const SERVICE: &str = "MotorHost";
const LIMIT: Duration = Duration::from_secs(10);
const PROBE_TEST: &str = "vm_tenant_windows_tests::motorhost_service_probe_entry";
define_windows_service!(probe_entry, probe_main);

fn sc(args: &[&str]) -> io::Result<String> {
    let output = Command::new("sc.exe").args(args).output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(io::Error::other(format!("sc.exe {args:?}: {stdout}")));
    }
    Ok(stdout.into_owned())
}

fn motorhost_sid() -> String {
    sc(&["showsid", SERVICE])
        .unwrap()
        .split_whitespace()
        .find(|word| word.starts_with("S-1-5-80-"))
        .expect("sc.exe did not print a MotorHost service SID")
        .into()
}

fn pipe_name() -> PathBuf {
    format!(
        r"\\.\pipe\motor-tenant-test-{}",
        motor_protocol::Uuid::now_v7()
    )
    .into()
}

struct FixtureService;
impl FixtureService {
    fn create() -> Self {
        let exe = std::env::current_exe().unwrap();
        let command = format!("\"{}\" --ignored --exact {PROBE_TEST}", exe.display());
        // CreateService fails if a service of this name already exists. Never
        // stop, reconfigure or delete a deployed MotorHost service.
        sc(&["create", SERVICE, "binPath=", &command, "start=", "demand"])
            .expect("requires a disposable Windows machine where MotorHost is not installed");
        let service = Self;
        // Run it as the installer does: as its own virtual account, whose token
        // user (not a group) is the MotorHost service SID.
        sc(&["config", SERVICE, "obj=", r"NT SERVICE\MotorHost"]).unwrap();
        sc(&["sidtype", SERVICE, "unrestricted"]).unwrap();
        service
    }
}
impl Drop for FixtureService {
    fn drop(&mut self) {
        let _ = sc(&["stop", SERVICE]);
        if let Err(error) = sc(&["delete", SERVICE]) {
            eprintln!("failed to remove test-only MotorHost service: {error}");
        }
    }
}

#[test]
#[ignore = "SCM fixture entry; do not run directly"]
fn motorhost_service_probe_entry() {
    service_dispatcher::start(SERVICE, probe_entry).unwrap();
}

fn probe_main(args: Vec<OsString>) {
    let status =
        service_control_handler::register(SERVICE, |_| ServiceControlHandlerResult::NotImplemented)
            .unwrap();
    let report = |current_state, code| {
        status
            .set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state,
                controls_accepted: ServiceControlAccept::empty(),
                exit_code: ServiceExitCode::Win32(code),
                checkpoint: 0,
                wait_hint: Duration::ZERO,
                process_id: None,
            })
            .unwrap()
    };
    report(ServiceState::Running, 0);
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            timeout(LIMIT, async {
                let path = args
                    .get(1)
                    .ok_or_else(|| io::Error::other("missing test pipe path"))?;
                let mut socket = ClientOptions::new().open(path)?;
                socket.write_u8(42).await?;
                if socket.read_u8().await? != 43 {
                    return Err(io::Error::other("unexpected test reply"));
                }
                socket.write_u8(44).await
            })
            .await
            .map_err(io::Error::other)?
        });
    report(ServiceState::Stopped, if result.is_ok() { 0 } else { 1 });
}

#[tokio::test]
#[ignore = "requires native Windows; run as LocalSystem"]
async fn operator_windows_vm_pipe_refuses_a_second_first_instance() {
    let path = pipe_name();
    let sid = motorhost_sid();
    let _holder = TenantPipe::bind(path.clone(), &sid).unwrap();
    match TenantPipe::bind(path, &sid) {
        Ok(_) => panic!("a runner must not start on an already-owned channel name"),
        Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
    }
}

#[tokio::test]
#[ignore = "requires LocalSystem on native Windows and no deployed MotorHost service"]
async fn operator_windows_vm_pipe_checks_motorhost_service_identity_before_reading() {
    let path = pipe_name();
    let sid = motorhost_sid();
    let channel = TenantPipe::bind(path.clone(), &sid).unwrap();
    // The DACL lets SYSTEM try to connect. Unlike the fixture service below,
    // this process's token carries no MotorHost service SID.
    let mut unlisted = ClientOptions::new().open(&path).unwrap();
    let server = tokio::spawn(async move {
        let mut listed = channel.accept().await.unwrap();
        assert_eq!(listed.read_u8().await.unwrap(), 42);
        listed.write_u8(43).await.unwrap();
        assert_eq!(listed.read_u8().await.unwrap(), 44);
    });
    let read = timeout(LIMIT, unlisted.read_u8())
        .await
        .expect("unlisted client was not closed promptly")
        .unwrap_err();
    assert!(
        matches!(
            read.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
        ),
        "{read}"
    );
    assert!(
        !server.is_finished(),
        "the unlisted client reached the frame reader"
    );

    let _service = FixtureService::create();
    sc(&["start", SERVICE, path.to_str().unwrap()]).unwrap();
    timeout(LIMIT, server)
        .await
        .expect("listed MotorHost client not served")
        .unwrap();
}
