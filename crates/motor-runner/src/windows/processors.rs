//! How many processors a Hyper-V job VM gets, set per machine by
//! `vm_processors` in the installed `vm.toml`.
//!
//! The setting never changes what a job books: see [`VmConfig::vm_processors`].
use super::VmConfig;
use crate::storage::invalid;
use std::io;

const DEFAULT_PROCESSORS: u32 = 4;
const MAX_PROCESSORS: u32 = 16;

/// Check a configured count against the supported range and the host. An absent
/// setting skips the host check, so an installation that never chose a count
/// starts exactly as it did before the setting existed.
pub(super) fn check(vm: &VmConfig, host_processors: u32) -> io::Result<()> {
    let Some(processors) = vm.vm_processors else {
        return Ok(());
    };
    if !(DEFAULT_PROCESSORS..=MAX_PROCESSORS).contains(&processors) {
        return Err(invalid(format!(
            "vm_processors = {processors} in vm.toml is not supported: use a whole number from {DEFAULT_PROCESSORS} to {MAX_PROCESSORS}"
        )));
    }
    if processors > host_processors {
        return Err(invalid(format!(
            "vm_processors = {processors} in vm.toml is more than this host has: it has {host_processors} logical processors"
        )));
    }
    Ok(())
}

/// The size arguments of the control script's `Prepare` operation.
pub(super) fn prepare_size_args(vm: &VmConfig) -> [String; 4] {
    [
        "-MemoryMiB".into(),
        vm.memory_mib.to_string(),
        "-VmProcessors".into(),
        vm.vm_processors.unwrap_or(DEFAULT_PROCESSORS).to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(setting: &str) -> Result<VmConfig, toml::de::Error> {
        let native_fields = if cfg!(windows) {
            "parent_sha256 = 'parent'\nprep_cargo_sha256 = 'cargo'\n"
        } else {
            ""
        };
        toml::from_str(&format!(
            "layout_root = 'vm'\nbaseline = 'base'\ncpu_set = [0, 1, 2, 3]\n\
             toolchain_version = 'test'\nmemory_mib = 12288\n{native_fields}{setting}"
        ))
    }

    fn refusal(setting: &str, host_processors: u32) -> String {
        check(&parse(setting).unwrap(), host_processors)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn supported_counts_reach_the_control_script() {
        for (setting, expected) in [
            ("", "4"),
            ("vm_processors = 4", "4"),
            ("vm_processors = 8", "8"),
            ("vm_processors = 16", "16"),
        ] {
            let vm = parse(setting).unwrap();
            check(&vm, 16).unwrap();
            assert_eq!(
                prepare_size_args(&vm),
                ["-MemoryMiB", "12288", "-VmProcessors", expected],
                "{setting:?}"
            );
        }
    }

    #[test]
    fn counts_outside_the_range_or_above_the_host_are_refused() {
        for setting in [
            "vm_processors = 0",
            "vm_processors = 3",
            "vm_processors = 17",
        ] {
            let message = refusal(setting, 64);
            assert!(message.contains(setting), "{message}");
            assert!(message.contains("a whole number from 4 to 16"), "{message}");
        }
        let message = refusal("vm_processors = 12", 8);
        assert!(message.contains("it has 8 logical processors"), "{message}");
        check(&parse("vm_processors = 8").unwrap(), 8).unwrap();
        // No configured count: a small host keeps starting as before.
        check(&parse("").unwrap(), 2).unwrap();
    }

    #[test]
    fn values_that_are_not_whole_numbers_do_not_parse() {
        for value in ["'8'", "8.5", "-8", "true", "[8]"] {
            let message = parse(&format!("vm_processors = {value}"))
                .unwrap_err()
                .to_string();
            assert!(message.contains("vm_processors"), "{value}: {message}");
        }
    }
}
