use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostMode {
    PerJob,
    LocalRunner,
}

impl HostMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerJob => "per_job",
            Self::LocalRunner => "local_runner",
        }
    }
}

impl<'de> Deserialize<'de> for HostMode {
    /// Serde also calls this for a configuration without the field, where the
    /// optional string is `None`, so both refusals say what to set.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mode = Option::<String>::deserialize(deserializer)?;
        let problem = match mode.as_deref() {
            Some("per_job") => return Ok(Self::PerJob),
            Some("local_runner") => return Ok(Self::LocalRunner),
            Some(other) => {
                format!("the setting \"mode\" is {other:?}, which motor-host cannot run")
            }
            None => "the setting \"mode\" is missing".to_owned(),
        };
        Err(serde::de::Error::custom(format!(
            "{problem}; set it to \"per_job\" on a Linux server or to \"local_runner\" on a machine that runs its own build VM"
        )))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum LocalPlatform {
    #[serde(rename = "linux-x64")]
    LinuxX64,
    #[serde(rename = "macos-arm64")]
    MacosArm64,
    #[serde(rename = "windows-x64")]
    WindowsX64,
}

impl LocalPlatform {
    pub fn native() -> Option<Self> {
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Self::LinuxX64)
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(Self::MacosArm64)
        } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            Some(Self::WindowsX64)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinuxX64 => "linux-x64",
            Self::MacosArm64 => "macos-arm64",
            Self::WindowsX64 => "windows-x64",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LocalRunnerSettings {
    pub platform: LocalPlatform,
    pub accounts: Vec<String>,
    pub job_channel: PathBuf,
    pub event_channel: PathBuf,
    pub admin_channel: PathBuf,
    #[serde(default)]
    pub report_reservation: bool,
}

impl LocalRunnerSettings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            Some(self.platform) == LocalPlatform::native(),
            "local_runner.platform {} does not match the machine's OS and architecture",
            self.platform.as_str()
        );
        ensure!(!self.accounts.is_empty(), "local_runner.accounts is empty");
        ensure!(
            self.accounts
                .iter()
                .all(|subject| motor_lease::valid_erasure_subject(subject)),
            "local_runner.accounts entries must be acct: or org: subjects with a ULID"
        );
        #[cfg(windows)]
        crate::local_runner::validate_windows_channels(self)?;
        Ok(())
    }
}

/// Operator-selected per-job settings. None of these values has a compiled-in default.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PerJobSettings {
    pub fork_checkouts: bool,
    pub vcpu_ceiling: u32,
    pub permit_budget: u32,
    pub host_reserve_mib: u64,
    pub critical_free_mib: u64,
    pub boot_reserve_mib: u64,
    pub per_vm_overhead_mib: u64,
    #[serde(deserialize_with = "PerJobSettings::deserialize_unused_memory_hold_percent")]
    pub unused_memory_hold_percent: u8,
    pub reclaim_timeout_ms: u64,
    pub hysteresis_mib: u64,
    pub workspace_disk_cap_bytes: u64,
    pub workspace_growth_reservation_bytes: u64,
    pub boot_deadline_ms: u64,
    pub recovery_timeout_ms: u64,
    pub exit_evidence_bound_ms: u64,
    pub teardown_timeout_ms: u64,
}

impl PerJobSettings {
    fn deserialize_unused_memory_hold_percent<'de, D>(deserializer: D) -> Result<u8, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Serde's integer bounds errors omit the field name unless it is added here.
        u8::deserialize(deserializer).map_err(|error| {
            serde::de::Error::custom(format!("per_job.unused_memory_hold_percent: {error}"))
        })
    }

    fn validate_storage(&self) -> Result<()> {
        ensure!(
            self.workspace_growth_reservation_bytes > 0
                && self.workspace_growth_reservation_bytes <= self.workspace_disk_cap_bytes
                && self.workspace_growth_reservation_bytes.is_multiple_of(4096),
            "per_job workspace_growth_reservation_bytes must be positive, at most workspace_disk_cap_bytes, and a multiple of 4096"
        );
        Ok(())
    }

    pub(crate) fn validate_cpus(&self, online: u32) -> Result<()> {
        ensure!(
            self.vcpu_ceiling >= 1 && self.vcpu_ceiling <= online,
            "per_job vcpu_ceiling must be between 1 and online CPUs"
        );
        ensure!(
            self.permit_budget >= self.vcpu_ceiling
                && u64::from(self.permit_budget) <= 4 * u64::from(online),
            "per_job permit_budget must be between vcpu_ceiling and 4 * online CPUs"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostSettings {
    /// One runner that is already running inside this machine, a provider's
    /// sandbox. Never selected by a configuration file's `mode`.
    Sandbox {
        vcpu_ceiling: u32,
    },
    PerJob(PerJobSettings),
    LocalRunner(LocalRunnerSettings),
}

impl HostSettings {
    pub fn from_config(
        mode: HostMode,
        per_job: Option<PerJobSettings>,
        local_runner: Option<LocalRunnerSettings>,
        control: &dyn crate::helper::Control,
    ) -> Result<Self> {
        #[cfg(windows)]
        ensure!(
            mode == HostMode::LocalRunner,
            "Windows motor-host requires local_runner mode"
        );
        Ok(match mode {
            HostMode::PerJob => {
                let settings = per_job.context("per_job settings are required")?;
                ensure!(
                    settings.critical_free_mib > 0
                        && settings.critical_free_mib < settings.host_reserve_mib,
                    "per_job.critical_free_mib must be greater than 0 to leave headroom before exhaustion and less than host_reserve_mib to allow balloon reclaim before an immediate stop"
                );
                ensure!(
                    settings.unused_memory_hold_percent <= 100,
                    "per_job.unused_memory_hold_percent must be between 0 and 100"
                );
                settings.validate_storage()?;
                settings.validate_cpus(control.online_cpus()?)?;
                Self::PerJob(settings)
            }
            HostMode::LocalRunner => {
                let settings = local_runner.context("local_runner settings are required")?;
                settings.validate()?;
                Self::LocalRunner(settings)
            }
        })
    }

    /// The name used in logs.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Sandbox { .. } => "sandbox",
            Self::PerJob(_) => HostMode::PerJob.as_str(),
            Self::LocalRunner(_) => HostMode::LocalRunner.as_str(),
        }
    }

    pub fn local_runner(&self) -> Option<&LocalRunnerSettings> {
        match self {
            Self::LocalRunner(settings) => Some(settings),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reservation_reporting_is_opt_in() {
        let mut config = json!({
            "platform": "macos-arm64",
            "accounts": ["acct:01ARZ3NDEKTSV4RRFFQ69G5FAW"],
            "job_channel": "/runner/jobs.sock",
            "event_channel": "/runner/events.sock",
            "admin_channel": "/runner/admin.sock",
        });
        let settings: LocalRunnerSettings = serde_json::from_value(config.clone()).unwrap();
        assert!(!settings.report_reservation);
        config["report_reservation"] = json!(true);
        let settings: LocalRunnerSettings = serde_json::from_value(config).unwrap();
        assert!(settings.report_reservation);
    }
}
