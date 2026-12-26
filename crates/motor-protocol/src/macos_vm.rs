//! The size of a macOS job VM. The VM driver builds the machine from it, and
//! the runner's admission and the client's lease request must name the same
//! memory: a lease for more than the VM has would let a job start that can't
//! get what it was promised.

/// Processors the VM gets. The vCPUs that a job books and pays for are a
/// separate number, because a VM may have more processors than its job books.
pub const PROCESSORS: u32 = 4;
/// Memory the VM gets, in MiB.
pub const MEMORY_MIB: u64 = 6144;
