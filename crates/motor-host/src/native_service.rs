use anyhow::{ensure, Context, Result};
use motor_host::{
    broker::Flush,
    server::{unix_ms, Runtime},
};
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{mpsc, Arc},
    time::Duration,
};
use tokio::{
    sync::{oneshot, watch},
    task::JoinSet,
    time::Instant,
};
use windows_service::{
    define_windows_service,
    service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
};

const NAME: &str = "MotorHost";
const RELAY_GRACE: Duration = Duration::from_secs(10);
const FLUSH_GRACE: Duration = Duration::from_secs(22);
const RUNTIME_GRACE: Duration = Duration::from_secs(1);
define_windows_service!(service_entry, service_main);

pub(super) fn dispatch() -> Result<()> {
    config_path()?;
    service_dispatcher::start(NAME, service_entry).context("start MotorHost service dispatcher")
}

fn config_path() -> Result<PathBuf> {
    let mut args = std::env::args_os().skip(2);
    let path = args
        .next()
        .context("usage: motor-host service <config.json>")?;
    ensure!(
        args.next().is_none(),
        "usage: motor-host service <config.json>"
    );
    Ok(path.into())
}

fn status(state: ServiceState, code: u32) -> ServiceStatus {
    let wait_hint = match state {
        ServiceState::StartPending => Duration::from_secs(30),
        ServiceState::StopPending => {
            RELAY_GRACE + FLUSH_GRACE + RUNTIME_GRACE + Duration::from_secs(2)
        }
        _ => Duration::ZERO,
    };
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: ServiceExitCode::Win32(code),
        checkpoint: u32::from(!wait_hint.is_zero()),
        wait_hint,
        process_id: None,
    }
}

fn service_main(_: Vec<OsString>) {
    if let Err(error) = serve() {
        // If startup failed before validating the private log location, only stderr is safe.
        let _ = motor_protocol::logging::init_stderr("[motor-host]");
        tracing::error!(%error, "MotorHost service failed");
    }
}

fn serve() -> Result<()> {
    let (signal, stop) = watch::channel(false);
    let handle = service_control_handler::register(NAME, move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            signal.send_replace(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let result = (|| {
        handle.set_service_status(status(ServiceState::StartPending, 0))?;
        let path = config_path()?;
        let runtime = super::tokio_runtime()?;
        let result = runtime.block_on(super::run_host(path, Some(Service { handle, stop })));
        runtime.shutdown_timeout(RUNTIME_GRACE);
        result
    })();
    handle.set_service_status(status(ServiceState::Stopped, u32::from(result.is_err())))?;
    result
}

pub(super) struct Service {
    handle: ServiceStatusHandle,
    stop: watch::Receiver<bool>,
}

impl Service {
    pub(super) fn ready(&self) -> Result<()> {
        self.handle
            .set_service_status(status(ServiceState::Running, 0))?;
        Ok(())
    }
}

pub(super) async fn stop_requested(service: Option<&mut Service>) {
    let Some(service) = service else {
        std::future::pending::<()>().await;
        return;
    };
    let _ = service.stop.wait_for(|requested| *requested).await;
    if let Err(error) = service
        .handle
        .set_service_status(status(ServiceState::StopPending, 0))
    {
        tracing::warn!(%error, "could not report MotorHost stop pending");
    }
}

pub(super) async fn finish_stop(
    runtime: Arc<Runtime>,
    mut connections: JoinSet<()>,
    sender: mpsc::Sender<Flush>,
) -> Result<()> {
    let detach_at = Instant::now() + RELAY_GRACE;
    let drain = runtime.begin_service_stop(unix_ms());
    if tokio::time::timeout_at(detach_at, async {
        while connections.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tracing::info!(
            connections = connections.len(),
            "detaching MotorHost relays at service stop deadline"
        );
        // Dropping a local-runner pipe only detaches the client. The job and
        // lifecycle replay stay with MotorRunner; never issue a cancel or stop.
        connections.abort_all();
    }
    drop(connections);

    runtime.flush_usage_at_stop(unix_ms())?;
    let (reply, flushed) = oneshot::channel();
    let flush_deadline = Instant::now() + FLUSH_GRACE;
    let sent = sender.send((flush_deadline.into_std(), reply));
    if sent.is_err()
        || !matches!(
            tokio::time::timeout_at(flush_deadline, flushed).await,
            Ok(Ok(Ok(())))
        )
    {
        tracing::warn!("MotorHost stopped with unsent broker requests retained in SQLite");
    }
    drain
}
