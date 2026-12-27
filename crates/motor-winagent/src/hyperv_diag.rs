//! The guest agent's private diagnostic log.
use std::{
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    sync::{Mutex, OnceLock},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use crate::cleanup_log::{Slot, Step};

static LOG: OnceLock<Mutex<(File, Slot)>> = OnceLock::new();
// A second handle to the same log, used only for flushing to disk. Flushing
// through it does not hold the writers' mutex, so a slow disk flush cannot
// stall a thread that logs from inside its I/O path.
static SYNC: OnceLock<File> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

pub fn init() -> io::Result<()> {
    use sha2::Digest;
    let _ = START.set(Instant::now());
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(r"C:\ProgramData\Motor\hyperv-agent.log")?;
    file.seek(SeekFrom::End(0))?;
    let executable = std::env::current_exe()?;
    let hash = sha2::Sha256::digest(std::fs::read(&executable)?);
    writeln!(
        file,
        "agent_diag=3 feature=hyperv-spike transport={} exe={} sha256={hash:x}",
        if cfg!(feature = "hyperv-spike") {
            "com"
        } else {
            "hvsock"
        },
        executable.display()
    )?;
    let slot = Slot::reserve(&mut file)?;
    // Flush file creation and startup identity before opening the host channel.
    // A forced VM stop otherwise need not preserve an open cached log file.
    file.sync_all()?;
    let _ = SYNC.set(file.try_clone()?);
    LOG.set(Mutex::new((file, slot)))
        .map_err(|_| io::Error::other("Hyper-V diagnostic log already initialized"))?;
    event("service starting");
    sync();
    Ok(())
}

pub fn sync() {
    if let Some(file) = SYNC.get() {
        let _ = file.sync_data();
    }
}

pub fn milestone(message: &str) {
    event(message);
    sync();
}

pub fn cleanup_failure(step: Step, error: &io::Error) {
    if let Some(log) = LOG.get()
        && let Ok(mut guard) = log.lock()
    {
        let (file, slot) = &mut *guard;
        let _ = slot.record(file, step, error);
    }
    sync();
}

pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // PanicHookInfo displays both the panic message and its location.
        milestone(&format!("{info}"));
        previous(info);
    }));
}

pub fn event(message: &str) {
    if let Some(log) = LOG.get()
        && let Ok(mut guard) = log.lock()
    {
        let (file, _) = &mut *guard;
        // Opened as SYSTEM before impersonation; never expose this handle to a job.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let elapsed = START
            .get()
            .map(|start| start.elapsed().as_millis())
            .unwrap_or_default();
        let _ = writeln!(file, "{now} elapsed_ms={elapsed} {message}");
        let _ = file.flush();
    }
}
