use super::ControlStream;
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{
    future::Future,
    io::{self, Read, Write},
    os::windows::io::AsRawHandle,
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
    runtime::{Builder, Runtime},
};
use windows_service::{
    service::{ServiceAccess, ServiceState},
    service_manager::{ServiceManager, ServiceManagerAccess},
};
use windows_sys::Win32::{
    Foundation::ERROR_PIPE_BUSY, Storage::FileSystem::SECURITY_IDENTIFICATION,
    System::Pipes::GetNamedPipeServerProcessId,
};

const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

// The pipe must stay registered with a live I/O completion port when handed
// from a blocking control thread to the async relay. A shared reactor outlives
// every handoff.
fn reactor() -> io::Result<&'static Runtime> {
    static IO: OnceLock<io::Result<Runtime>> = OnceLock::new();
    IO.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
    })
    .as_ref()
    .map_err(|error| io::Error::other(format!("named pipe reactor: {error}")))
}

pub struct RelayStream {
    pipe: NamedPipeClient,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

impl RelayStream {
    pub(crate) fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.read_timeout = timeout;
        Ok(())
    }

    pub(crate) fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.write_timeout = timeout;
        Ok(())
    }
}

fn blocking_io<T>(
    timeout: Option<Duration>,
    io: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    reactor()?.block_on(async {
        if let Some(timeout) = timeout {
            tokio::time::timeout(timeout, io).await?
        } else {
            io.await
        }
    })
}

impl Read for RelayStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        blocking_io(self.read_timeout, self.pipe.read(bytes))
    }
}

impl Write for RelayStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        blocking_io(self.write_timeout, self.pipe.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        blocking_io(self.write_timeout, self.pipe.flush())
    }
}

impl ControlStream for RelayStream {
    type Async = NamedPipeClient;

    fn into_async(self) -> io::Result<Self::Async> {
        Ok(self.pipe)
    }

    fn exchange_control(mut self, _: &str, request: &Value, deadline: Duration) -> Result<Value> {
        self.set_read_timeout(Some(deadline))?;
        self.set_write_timeout(Some(WRITE_TIMEOUT))?;
        crate::helper::write_json(&mut self, request)?;
        crate::helper::read_json(&mut self)
    }
}

pub(super) fn validate_path(path: &Path) -> Result<()> {
    ensure!(
        path.to_str()
            .and_then(|path| path.strip_prefix(r"\\.\pipe\"))
            .is_some_and(|name| !name.is_empty() && !name.contains(['\\', '/', '\0'])),
        "local runner channel must name a local Windows pipe"
    );
    Ok(())
}

fn open(path: &Path) -> io::Result<NamedPipeClient> {
    let _guard = reactor()?.enter();
    ClientOptions::new()
        // Opening an unverified endpoint must not let it impersonate MotorHost.
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)
}

fn connect_before(path: &Path, deadline: Instant) -> Result<RelayStream> {
    validate_path(path)?;
    let pipe = loop {
        match open(path) {
            Ok(pipe) => break pipe,
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error).context("open local runner pipe"),
        }
    };
    authenticate(&pipe)?;
    Ok(RelayStream {
        pipe,
        read_timeout: None,
        write_timeout: Some(WRITE_TIMEOUT),
    })
}

fn authenticate(pipe: &NamedPipeClient) -> Result<()> {
    let mut pipe_pid = 0;
    // SAFETY: the handle remains owned by the connected client and the PID
    // output pointer is writable for the duration of the call.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pipe_pid) } == 0 {
        return Err(io::Error::last_os_error()).context("local runner pipe server PID");
    }
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let status = manager
        .open_service("MotorRunner", ServiceAccess::QUERY_STATUS)?
        .query_status()?;
    ensure!(
        status.current_state == ServiceState::Running
            && pipe_pid != 0
            && status.process_id == Some(pipe_pid),
        "local pipe is not owned by the running MotorRunner service"
    );
    Ok(())
}

pub(super) fn connect(path: &Path) -> Result<RelayStream> {
    connect_before(path, Instant::now() + STATUS_TIMEOUT)
}

pub(super) fn status(path: &Path, request: &Value) -> Result<Value> {
    let deadline = Instant::now() + STATUS_TIMEOUT;
    let mut pipe = connect_before(path, deadline)?.pipe;
    reactor()?.block_on(async {
        tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
            crate::server::write_frame(&mut pipe, request).await?;
            crate::server::read_frame(&mut pipe).await
        })
        .await
        .context("local runner status timed out")?
    })
}
