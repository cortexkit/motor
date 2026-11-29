use crate::engine::Config;

#[cfg(test)]
pub(crate) type Probe = std::sync::Arc<dyn Fn() -> std::io::Result<u64> + Send + Sync>;

// Size Hyper-V job VMs in whole GiB to fit the supported Windows hosts.
#[cfg(any(windows, test))]
pub(super) const MIN_MEMORY_MIB: u64 = 8192;
#[cfg(any(windows, test))]
pub(super) const MAX_MEMORY_MIB: u64 = 16384;
#[cfg(any(windows, test))]
pub(super) const MEMORY_STEP_MIB: u64 = 1024;

#[cfg(any(windows, test))]
pub(super) fn hyperv_memory_mib_allowed(mib: u64) -> bool {
    (MIN_MEMORY_MIB..=MAX_MEMORY_MIB).contains(&mib) && mib.is_multiple_of(MEMORY_STEP_MIB)
}

#[cfg(any(windows, test))]
const MIB: u64 = 1024 * 1024;
// Leave physical memory for the host and Hyper-V beyond the guest's RAM.
#[cfg(any(windows, test))]
const HOST_HEADROOM_MIB: u64 = 1024;

#[cfg(any(windows, test))]
pub(crate) fn vm_start_wait(config: &Config) -> Option<String> {
    let vm = config.windows.as_ref()?;
    #[cfg(test)]
    let injected = config
        .windows_runtime
        .available_memory_probe
        .lock()
        .unwrap()
        .clone();
    #[cfg(windows)]
    let probe = available_physical_bytes;
    #[cfg(all(not(windows), test))]
    let probe = { injected.as_deref()? };
    #[cfg(all(windows, test))]
    let probe = injected.as_deref().unwrap_or(&probe);

    let needed_mib = vm.memory_mib.saturating_add(HOST_HEADROOM_MIB);
    match probe() {
        Ok(bytes) if bytes / MIB >= needed_mib => None,
        Ok(bytes) => Some(format!(
            "host_memory (available {} MiB, need {needed_mib} MiB)",
            bytes / MIB
        )),
        Err(error) => Some(format!(
            "host_memory (available unknown, need {needed_mib} MiB: {error})"
        )),
    }
}

#[cfg(not(any(windows, test)))]
pub(crate) fn vm_start_wait(_: &Config) -> Option<String> {
    None
}

#[cfg(windows)]
fn available_physical_bytes() -> std::io::Result<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // The API writes to the supplied structure after checking dwLength.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(status.ullAvailPhys)
}

#[cfg(test)]
mod tests {
    use super::hyperv_memory_mib_allowed;

    #[test]
    fn hyperv_memory_accepts_supported_sizes() {
        for mib in [8192, 12288, 16384] {
            assert!(hyperv_memory_mib_allowed(mib), "should accept {mib} MiB");
        }
    }

    #[test]
    fn hyperv_memory_refuses_unsupported_sizes() {
        for mib in [7168, 16385, 17408, 9000] {
            assert!(!hyperv_memory_mib_allowed(mib), "should refuse {mib} MiB");
        }
    }
}
