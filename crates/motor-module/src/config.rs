use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_url: Option<String>,
    #[serde(skip_serializing_if = "BrokerTokenSource::is_default")]
    pub broker_token_source: BrokerTokenSource,
    /// Storage namespace and endpoint for persisted pre-cutover direct jobs.
    /// New Linux jobs never select this instance.
    pub runner_instance: String,
    /// Ordered Windows endpoints.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub windows_runners: Vec<WindowsRunner>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub macos_runner: Option<MacosRunner>,
    pub worktree_roots: Vec<PathBuf>,
    pub ssh_config_override: Option<PathBuf>,
    pub inject_tree_hash_mismatch: bool,
    pub inject_snapshot_failure: bool,
    /// Relay outbound-network requests only when explicitly enabled. Omit the
    /// default so older ck-motor versions that reject unknown keys can load it.
    #[serde(skip_serializing_if = "is_false")]
    pub network_routing: bool,
    /// Give Linux jobs outbound internet by default when network routing is on.
    #[serde(default, skip_serializing_if = "is_false")]
    pub linux_jobs_online_by_default: bool,
    /// Require `--force` to cancel a job from another checkout in the CLI.
    #[serde(
        default = "default_cancel_other_checkout_requires_force",
        skip_serializing_if = "is_true"
    )]
    pub cancel_other_checkout_requires_force: bool,
    /// Admit plain local clients of the subc daemon (`Principal::Direct`, which
    /// is any process running as this user, agent shells included) for their
    /// own jobs: `exec.run`, and `exec.attach`, `exec.cancel` and `exec.status`
    /// of jobs their route started or whose secret they hold. Off by default;
    /// when off, ck-motor refuses direct binds on these routes.
    // Omitted from serialized configs at its default so
    // a config written by this version still loads in an older ck-motor, whose
    // Config rejects unknown fields. scripts/mixed-version.py checks that the
    // pinned production ck-motor can load a config written by this version.
    #[serde(skip_serializing_if = "is_false")]
    pub admit_direct_exec: bool,
    /// Allow Linux memory sizes and advertise support for them.
    #[serde(skip_serializing_if = "is_false")]
    pub memory_sizes: bool,
    /// Allow a run to send explicitly named Git-ignored files.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_named_ignored_files: bool,
    /// The longest timeout, in seconds, a direct `exec.run` may ask for. A
    /// disconnected caller may never return with its secret, so every direct
    /// job must end on its own: ck-motor refuses a direct
    /// run with no timeout or a longer one before anything is uploaded.
    #[serde(skip_serializing_if = "is_default_direct_timeout")]
    pub direct_exec_max_timeout_secs: u64,
}

/// Local launch overrides, never part of the daemon-managed settings.
#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DevConfig {
    pub broker_url: Option<String>,
    pub broker_token_source: BrokerTokenSource,
    pub runner_instance: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_config_override: Option<PathBuf>,
    #[serde(skip_serializing_if = "is_false")]
    pub inject_tree_hash_mismatch: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub inject_snapshot_failure: bool,
}

impl Default for DevConfig {
    fn default() -> Self {
        Self {
            broker_url: None,
            broker_token_source: BrokerTokenSource::default(),
            runner_instance: "main".into(),
            ssh_config_override: None,
            inject_tree_hash_mismatch: false,
            inject_snapshot_failure: false,
        }
    }
}

impl DevConfig {
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let json = subc_jsonc::jsonc_to_json(&text).map_err(io::Error::other)?;
        let value: serde_json::Value = serde_json::from_str(&json).map_err(io::Error::other)?;
        let config: Self = serde_json::from_value(value.clone()).map_err(io::Error::other)?;
        if config.runner_instance == "main"
            && [
                "ssh_config_override",
                "inject_tree_hash_mismatch",
                "inject_snapshot_failure",
            ]
            .iter()
            .any(|name| value.get(*name).is_some())
        {
            return Err(io::Error::other(
                "test control fields are forbidden for runner_instance main",
            ));
        }
        config.validate()?;
        Ok(config)
    }

    pub fn into_config(self) -> Config {
        Config {
            broker_url: self.broker_url,
            broker_token_source: self.broker_token_source,
            runner_instance: self.runner_instance,
            ssh_config_override: self.ssh_config_override,
            inject_tree_hash_mismatch: self.inject_tree_hash_mismatch,
            inject_snapshot_failure: self.inject_snapshot_failure,
            ..Config::default()
        }
    }

    fn validate(&self) -> io::Result<()> {
        validate_launch(
            &self.runner_instance,
            self.broker_token_source,
            self.broker_url.as_deref(),
            self.ssh_config_override.is_some()
                || self.inject_tree_hash_mismatch
                || self.inject_snapshot_failure,
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokerTokenSource {
    #[default]
    CkAccount,
    Fake,
}

impl BrokerTokenSource {
    fn is_default(&self) -> bool {
        *self == Self::CkAccount
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_cancel_other_checkout_requires_force() -> bool {
    true
}

fn is_default_direct_timeout(value: &u64) -> bool {
    *value == DEFAULT_DIRECT_EXEC_MAX_TIMEOUT_SECS
}

/// The default for [`Config::direct_exec_max_timeout_secs`]: two hours.
pub const DEFAULT_DIRECT_EXEC_MAX_TIMEOUT_SECS: u64 = 7200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WindowsRunner {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(skip_serializing_if = "is_ssh_port")]
    pub port: u16,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host_key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instance: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub state_root: String,
    #[serde(skip_serializing_if = "is_one")]
    pub max_concurrent: usize,
}

fn is_ssh_port(port: &u16) -> bool {
    *port == 22
}
fn is_one(count: &usize) -> bool {
    *count == 1
}
impl Default for WindowsRunner {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            port: 22,
            user: String::new(),
            host_key: String::new(),
            instance: String::new(),
            state_root: String::new(),
            max_concurrent: 1,
        }
    }
}
impl WindowsRunner {
    pub(crate) fn target(&self) -> RunnerTarget {
        RunnerTarget {
            instance: self.instance.clone(),
            state_root: Some(self.state_root.clone()),
            windows: Some(self.clone()),
            macos: None,
        }
    }
    fn validate(&self) -> io::Result<()> {
        let plain = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        let drive_root = self.state_root.as_bytes().get(..3).is_some_and(|root| {
            root[0].is_ascii_alphabetic() && root[1] == b':' && root[2] == b'/'
        });
        // Only a drive prefix may contain ':'. The allowlist excludes whitespace
        // and shell metacharacters from this unquoted remote-command argument.
        let path = if drive_root {
            &self.state_root[3..]
        } else {
            self.state_root.as_str()
        };
        let invalid = if !plain(&self.name) {
            Some("name must be nonempty ASCII letters, digits, '.', '_' or '-'")
        } else if !plain(&self.host) || self.host.starts_with('-') {
            Some("host must be nonempty ASCII letters, digits, '.', '_' or '-', and not start with '-'")
        } else if !plain(&self.user) || self.user.starts_with('-') {
            Some("user must be nonempty ASCII letters, digits, '.', '_' or '-', and not start with '-'")
        } else if self.port == 0 {
            Some("port must be nonzero")
        } else if self.instance.is_empty()
            || !self
                .instance
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            Some("instance must be nonempty ASCII letters, digits, '_' or '-'")
        } else if !(drive_root || self.state_root.starts_with('/'))
            || !path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
            || path.split('/').any(|part| part == "..")
        {
            Some("state_root must be an absolute POSIX path or a drive-letter path like C:/..., using only ASCII letters, digits, '/', '.', '_' or '-' after the root, without '..' segments")
        } else if self.max_concurrent == 0
            || self.max_concurrent > tokio::sync::Semaphore::MAX_PERMITS
        {
            Some("max_concurrent must be positive and no larger than the semaphore permit limit")
        } else if self.host_key.contains(['\r', '\n'])
            || ssh_key::PublicKey::from_openssh(&self.host_key).is_err()
        {
            Some("host_key must be a single-line OpenSSH public key")
        } else {
            None
        };
        if let Some(message) = invalid {
            return Err(io::Error::other(message));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MacosRunner {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(skip_serializing_if = "is_ssh_port")]
    pub port: u16,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host_key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instance: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub state_root: String,
}
impl Default for MacosRunner {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 22,
            user: String::new(),
            host_key: String::new(),
            instance: String::new(),
            state_root: String::new(),
        }
    }
}
impl MacosRunner {
    fn target(&self) -> RunnerTarget {
        RunnerTarget {
            instance: self.instance.clone(),
            state_root: Some(self.state_root.clone()),
            windows: None,
            macos: Some(self.clone()),
        }
    }
    fn validate(&self) -> io::Result<()> {
        if self.host.is_empty()
            || self.host.starts_with('-')
            || !self
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || self.port == 0
            || self.user != "motor"
            || self.instance.is_empty()
            || !self
                .instance
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || !self.state_root.starts_with('/')
            || !self
                .state_root
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
            || self.host_key.contains(['\r', '\n'])
            || ssh_key::PublicKey::from_openssh(&self.host_key).is_err()
        {
            return Err(io::Error::other(
                "invalid macOS runner endpoint, motor user, instance, state root or host key",
            ));
        }
        Ok(())
    }
}

pub(crate) fn data_home() -> io::Result<PathBuf> {
    // The XDG base-directory specification ignores non-absolute paths.
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".local/share"))
        })
        .ok_or_else(|| io::Error::other("neither XDG_DATA_HOME nor HOME is an absolute path"))
}

impl Default for Config {
    fn default() -> Self {
        Self {
            broker_url: None,
            broker_token_source: BrokerTokenSource::CkAccount,
            runner_instance: "main".into(),
            windows_runners: Vec::new(),
            macos_runner: None,
            worktree_roots: data_home()
                .into_iter()
                .map(|data| data.join("cortexkit/alfonso/worktrees"))
                .collect(),
            ssh_config_override: None,
            inject_tree_hash_mismatch: false,
            inject_snapshot_failure: false,
            network_routing: false,
            linux_jobs_online_by_default: false,
            cancel_other_checkout_requires_force: default_cancel_other_checkout_requires_force(),
            admit_direct_exec: false,
            memory_sizes: false,
            allow_named_ignored_files: false,
            direct_exec_max_timeout_secs: DEFAULT_DIRECT_EXEC_MAX_TIMEOUT_SECS,
        }
    }
}

impl Config {
    pub fn validate(&self) -> io::Result<()> {
        validate_launch(
            &self.runner_instance,
            self.broker_token_source,
            self.broker_url.as_deref(),
            self.ssh_config_override.is_some()
                || self.inject_tree_hash_mismatch
                || self.inject_snapshot_failure,
        )?;
        self.validate_settings().map_err(|error| error.reason)
    }

    pub(crate) fn validate_settings(&self) -> Result<(), SettingsError> {
        if let Some(runner) = &self.macos_runner {
            runner.validate().map_err(|reason| SettingsError {
                paths: vec!["/macos_runner"],
                reason,
            })?;
            if runner.instance == self.runner_instance {
                return Err(SettingsError {
                    paths: vec!["/macos_runner/instance"],
                    reason: io::Error::other(
                        "macos_runner instance must differ from the Linux instance",
                    ),
                });
            }
            if let Some((index, windows)) = self
                .windows_runners
                .iter()
                .enumerate()
                .find(|(_, windows)| windows.instance == runner.instance)
            {
                return Err(SettingsError {
                    paths: vec!["/windows_runners", "/macos_runner/instance"],
                    reason: io::Error::other(format!(
                        "windows_runners[{index}] ({}): instance must differ from macos_runner.instance",
                        windows.name
                    )),
                });
            }
        }
        let mut names = std::collections::HashSet::new();
        for (index, runner) in self.windows_runners.iter().enumerate() {
            let error = |message| SettingsError {
                paths: vec!["/windows_runners"],
                reason: io::Error::other(format!(
                    "windows_runners[{index}] ({}): {message}",
                    runner.name
                )),
            };
            runner.validate().map_err(|e| error(e.to_string()))?;
            if !names.insert(&runner.name) {
                return Err(error("name must be unique".into()));
            }
        }
        if self.worktree_roots.iter().any(|p| !p.is_absolute()) {
            return Err(SettingsError {
                paths: vec!["/worktree_roots"],
                reason: io::Error::other("worktree_roots must be absolute"),
            });
        }
        Ok(())
    }

    pub(crate) fn target(
        &self,
        platform: Option<&motor_protocol::Platform>,
    ) -> io::Result<RunnerTarget> {
        use motor_protocol::Platform;
        match platform {
            None | Some(Platform::Linux) => {
                Err(io::Error::other("Linux jobs require a hosted lease"))
            }
            Some(Platform::Windows) if !self.windows_runners.is_empty() => {
                Ok(self.windows_runners[0].target())
            }
            Some(Platform::Windows) => Err(io::Error::other(
                "requested platform windows is not configured",
            )),
            Some(Platform::Macos) => self
                .macos_runner
                .as_ref()
                .map(MacosRunner::target)
                .ok_or_else(|| io::Error::other("requested platform macos is not configured")),
            Some(platform) => Err(io::Error::other(format!(
                "requested platform {platform:?} is unsupported"
            ))),
        }
    }

    pub(crate) fn stored_target(&self, instance: Option<&str>) -> io::Result<RunnerTarget> {
        if let Some(runner) = &self.macos_runner {
            if instance == Some(runner.instance.as_str()) {
                return Ok(runner.target());
            }
        }
        if instance.is_none() || instance == Some(self.runner_instance.as_str()) {
            // Only persisted pre-cutover jobs may use the former Linux instance.
            return Ok(RunnerTarget {
                instance: self.runner_instance.clone(),
                state_root: None,
                windows: None,
                macos: None,
            });
        }
        Err(io::Error::other(format!(
            "stored runner instance {} is no longer configured",
            instance.unwrap()
        )))
    }
}

pub(crate) struct SettingsError {
    pub paths: Vec<&'static str>,
    pub reason: io::Error,
}

fn validate_launch(
    runner_instance: &str,
    token_source: BrokerTokenSource,
    broker_url: Option<&str>,
    has_test_controls: bool,
) -> io::Result<()> {
    if runner_instance == "main" && token_source == BrokerTokenSource::Fake {
        return Err(io::Error::other(
            "fake broker is forbidden for runner_instance main",
        ));
    }
    if let Some(url) = broker_url {
        let url = reqwest::Url::parse(url).map_err(io::Error::other)?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (url.scheme() != "https"
                && !(token_source == BrokerTokenSource::Fake
                    && url.scheme() == "http"
                    && url.host_str().is_some_and(|h| {
                        h == "localhost"
                            || h.parse::<std::net::IpAddr>()
                                .is_ok_and(|ip| ip.is_loopback())
                    })))
        {
            return Err(io::Error::other(
                "broker_url requires HTTPS (loopback HTTP is allowed only for fake)",
            ));
        }
    }
    if runner_instance.is_empty()
        || !runner_instance
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::other(
            "runner_instance must be a plain instance name",
        ));
    }
    if runner_instance == "main" && has_test_controls {
        return Err(io::Error::other(
            "test controls are forbidden for runner_instance main",
        ));
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct RunnerTarget {
    pub instance: String,
    pub state_root: Option<String>,
    pub windows: Option<WindowsRunner>,
    pub macos: Option<MacosRunner>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safety_settings_omit_defaults_and_round_trip_nondefaults() {
        let defaults: Config = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!defaults.linux_jobs_online_by_default);
        assert!(defaults.cancel_other_checkout_requires_force);
        let serialized = serde_json::to_value(&defaults).unwrap();
        assert!(serialized.get("linux_jobs_online_by_default").is_none());
        assert!(serialized
            .get("cancel_other_checkout_requires_force")
            .is_none());

        let config = Config {
            linux_jobs_online_by_default: true,
            cancel_other_checkout_requires_force: false,
            ..defaults
        };
        let serialized = serde_json::to_value(config).unwrap();
        assert_eq!(serialized["linux_jobs_online_by_default"], true);
        assert_eq!(serialized["cancel_other_checkout_requires_force"], false);
        let config: Config = serde_json::from_value(serialized).unwrap();
        assert!(config.linux_jobs_online_by_default);
        assert!(!config.cancel_other_checkout_requires_force);
    }

    #[test]
    fn memory_sizes_defaults_off_omits_false_and_gates_the_capability() {
        let config = Config::default();
        assert!(!config.memory_sizes);
        assert!(serde_json::to_value(&config)
            .unwrap()
            .get("memory_sizes")
            .is_none());
        assert!(!crate::module::manifest_with_config("motor", &config)
            .capabilities
            .unwrap()
            .provides
            .contains(&motor_protocol::MEMORY_CAPABILITY.into()));
        let config: Config =
            serde_json::from_value(serde_json::json!({"memory_sizes":true})).unwrap();
        assert!(config.memory_sizes);
        assert_eq!(serde_json::to_value(&config).unwrap()["memory_sizes"], true);
        assert!(crate::module::manifest_with_config("motor", &config)
            .capabilities
            .unwrap()
            .provides
            .contains(&motor_protocol::MEMORY_CAPABILITY.into()));
    }

    #[test]
    fn named_ignored_files_default_off_and_gate_the_capability() {
        use cortexkit_exec_remote_types::NAMED_IGNORED_FILES_CAPABILITY;

        for (settings, enabled) in [
            (serde_json::json!({}), false),
            (
                serde_json::json!({"allow_named_ignored_files": false}),
                false,
            ),
            (serde_json::json!({"allow_named_ignored_files": true}), true),
        ] {
            let config: Config = serde_json::from_value(settings).unwrap();
            assert_eq!(config.allow_named_ignored_files, enabled);
            assert_eq!(
                serde_json::to_value(&config)
                    .unwrap()
                    .get("allow_named_ignored_files")
                    .and_then(serde_json::Value::as_bool),
                enabled.then_some(true)
            );
            assert_eq!(
                crate::module::manifest_with_config("motor", &config)
                    .capabilities
                    .unwrap()
                    .provides
                    .iter()
                    .any(|capability| capability == NAMED_IGNORED_FILES_CAPABILITY),
                enabled
            );
        }
    }

    #[test]
    fn dev_config_refuses_test_controls_on_main_without_reading_managed_settings() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-dev-config");
        let path = scratch.join("dev.jsonc");
        for (contents, reason) in [
            (
                r#"{"runner_instance":"main","inject_snapshot_failure":false}"#,
                "test control fields",
            ),
            (
                r#"{"runner_instance":"main","broker_token_source":"fake"}"#,
                "fake broker",
            ),
        ] {
            std::fs::write(&path, contents).unwrap();
            assert!(DevConfig::load(&path)
                .unwrap_err()
                .to_string()
                .contains(reason));
        }
        std::fs::write(
            &path,
            r#"{"runner_instance":"test","inject_snapshot_failure":true}"#,
        )
        .unwrap();
        assert!(DevConfig::load(&path).unwrap().inject_snapshot_failure);
    }
}
