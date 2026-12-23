//! How many build jobs and test threads a job runs when it names no number.
//!
//! The machine decides how many processors and how much memory the VM has, so
//! the agent measures its guest instead of assuming a size.

/// Memory allowed for each parallel compiler or test process. Without this
/// bound, a VM with many processors and little memory would page to disk.
const MIB_PER_JOB: u64 = 1536;
const GIB: u64 = 1024 * 1024 * 1024;

/// One job per processor, but at most one per 1,536 MiB of memory and always at
/// least one. `usable_memory_bytes` is what the guest reports. That is slightly
/// less than the VM was given, because firmware reserves some, and VMs are sized
/// in whole GiB: round up, or a 12 GiB VM would lose its eighth job.
pub fn default_for(processors: u32, usable_memory_bytes: u64) -> u32 {
    let memory_mib = usable_memory_bytes.div_ceil(GIB) * 1024;
    let by_memory = u32::try_from(memory_mib / MIB_PER_JOB).unwrap_or(u32::MAX);
    processors.min(by_memory).max(1)
}

/// The default for the machine this process runs on.
#[cfg(windows)]
pub fn guest_default() -> std::io::Result<u32> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let processors = std::thread::available_parallelism()?.get();
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // The API writes to the supplied structure after checking dwLength.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(default_for(
        u32::try_from(processors).unwrap_or(u32::MAX),
        status.ullTotalPhys,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_uses_every_processor_that_memory_allows() {
        for (processors, memory_gib, expected) in [
            (4, 8, 4),
            (8, 12, 8),
            (8, 8, 5),
            (16, 12, 8),
            (16, 16, 10),
            (2, 2, 1),
            (4, 1, 1),
        ] {
            // Windows never reports the reserved part; both must agree.
            for reserved in [0, 5 * 1024 * 1024] {
                assert_eq!(
                    default_for(processors, memory_gib * GIB - reserved),
                    expected,
                    "{processors} processors, {memory_gib} GiB less {reserved} bytes"
                );
            }
        }
    }
}
