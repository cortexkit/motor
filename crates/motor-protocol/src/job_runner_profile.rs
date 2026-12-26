//! Fixed capability options for a Linux per-job VM. The helper supplies the
//! boot role and return limits; the guest adds the per-job flag before serve.

pub const NAME: &str = "linux-per-job";
pub const BOOT_ROLE_ARGS: &str = "--backend host --tenant-vm";
pub const BOOT_RETURN_ARGS: &str =
    "--return-chunked-max-bytes 134217728 --return-budget-bytes 2147483648";
pub const GUEST_FLAG: &str = "--per-job";
