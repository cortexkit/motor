use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Ignored legacy switches. All Linux jobs now use hosted leases, including
    /// gate jobs, and a lease refusal never selects a direct Linux runner.
    #[serde(skip_serializing)]
    pub hosted_runners: serde::de::IgnoredAny,
    #[serde(skip_serializing)]
    pub hosted_fleet_routing: serde::de::IgnoredAny,
    /// Main-checkout repository identities using repository-specific lease placement.
    /// Workspace paths are deliberately not matched: linked worktrees share the
    /// resolved repository_root of their main checkout. Windows and macOS stay direct.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosted_repositories: Vec<String>,
    /// Pin repository-routed leases to this broker placement hint. Spill and
    /// fleet routes ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosted_repositories_placement_hint: Option<motor_lease::Placement>,
    /// Per-repository overrides for the shared repository placement hint.
    /// Keys must be roots listed in hosted_repositories.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hosted_repositories_placement_hints: BTreeMap<String, motor_lease::Placement>,
    /// Ignored legacy keys: Linux jobs now require a hosted lease and never
    /// queue on a direct Linux runner before spilling to hosted capacity.
    #[serde(skip_serializing)]
    pub spill_to_hosted: serde::de::IgnoredAny,
    /// Ignored; kept so existing configs still parse.
    #[serde(skip_serializing)]
    pub shadow_to_hosted: serde::de::IgnoredAny,
    #[serde(skip_serializing)]
    pub spill_after_s: serde::de::IgnoredAny,
    #[serde(skip_serializing)]
    pub spill_max_vcpus: serde::de::IgnoredAny,
    #[serde(skip_serializing)]
    pub spill_avoid_host: serde::de::IgnoredAny,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_url: Option<String>,
    #[serde(skip_serializing_if = "BrokerTokenSource::is_default")]
    pub broker_token_source: BrokerTokenSource,
    /// Storage namespace and endpoint for persisted pre-cutover direct jobs.
    /// New Linux jobs never select this instance.
    pub runner_instance: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_runner_instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_runner_state_root: Option<String>,
    /// Ordered Windows endpoints. An empty list keeps the legacy instance pair.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub windows_runners: Vec<WindowsRunner>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub macos_runner: Option<MacosRunner>,
    pub worktree_roots: Vec<PathBuf>,
    #[serde(skip_serializing)]
    pub queue_wait_limit_s: serde::de::IgnoredAny,
    pub ssh_config_override: Option<PathBuf>,
    pub inject_tree_hash_mismatch: bool,
    pub inject_snapshot_failure: bool,
    /// Relay outbound-network requests only when explicitly enabled. Omit the
    /// default so older ck-motor versions that reject unknown keys can load it.
    #[serde(skip_serializing_if = "is_false")]
    pub network_routing: bool,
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
    /// Enable only after every selectable runner advertises 128 MiB returns
    /// and has sufficient disk reservation budget.
    #[serde(skip_serializing_if = "is_false")]
    pub return_large: bool,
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
            hosted_runners: serde::de::IgnoredAny,
            hosted_fleet_routing: serde::de::IgnoredAny,
            hosted_repositories: Vec::new(),
            hosted_repositories_placement_hint: None,
            hosted_repositories_placement_hints: BTreeMap::new(),
            spill_to_hosted: serde::de::IgnoredAny,
            shadow_to_hosted: serde::de::IgnoredAny,
            spill_after_s: serde::de::IgnoredAny,
            spill_max_vcpus: serde::de::IgnoredAny,
            spill_avoid_host: serde::de::IgnoredAny,
            broker_url: None,
            broker_token_source: BrokerTokenSource::CkAccount,
            runner_instance: "main".into(),
            windows_runner_instance: None,
            windows_runner_state_root: None,
            windows_runners: Vec::new(),
            macos_runner: None,
            worktree_roots: data_home()
                .into_iter()
                .map(|data| data.join("cortexkit/alfonso/worktrees"))
                .collect(),
            queue_wait_limit_s: serde::de::IgnoredAny,
            ssh_config_override: None,
            inject_tree_hash_mismatch: false,
            inject_snapshot_failure: false,
            network_routing: false,
            admit_direct_exec: false,
            return_large: false,
            memory_sizes: false,
            allow_named_ignored_files: false,
            direct_exec_max_timeout_secs: DEFAULT_DIRECT_EXEC_MAX_TIMEOUT_SECS,
        }
    }
}

impl Config {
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
    pub fn validate(&self) -> io::Result<()> {
        if let Some(runner) = &self.macos_runner {
            runner.validate()?;
            if runner.instance == self.runner_instance
                || Some(&runner.instance) == self.windows_runner_instance.as_ref()
            {
                return Err(io::Error::other(
                    "macos_runner instance must differ from Linux and Windows instances",
                ));
            }
            if let Some((index, windows)) = self
                .windows_runners
                .iter()
                .enumerate()
                .find(|(_, windows)| windows.instance == runner.instance)
            {
                return Err(io::Error::other(format!(
                    "windows_runners[{index}] ({}): instance must differ from macos_runner.instance",
                    windows.name
                )));
            }
        }
        let mut names = std::collections::HashSet::new();
        for (index, runner) in self.windows_runners.iter().enumerate() {
            let error = |message| {
                io::Error::other(format!(
                    "windows_runners[{index}] ({}): {message}",
                    runner.name
                ))
            };
            runner.validate().map_err(|e| error(e.to_string()))?;
            if !names.insert(&runner.name) {
                return Err(error("name must be unique".into()));
            }
        }
        if self.runner_instance == "main" && self.broker_token_source == BrokerTokenSource::Fake {
            return Err(io::Error::other(
                "fake broker is forbidden for runner_instance main",
            ));
        }
        if let Some(url) = &self.broker_url {
            let url = reqwest::Url::parse(url).map_err(io::Error::other)?;
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || (url.scheme() != "https"
                    && !(self.broker_token_source == BrokerTokenSource::Fake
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
        if self.runner_instance.is_empty()
            || !self
                .runner_instance
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(io::Error::other(
                "runner_instance must be a plain instance name",
            ));
        }
        if self.runner_instance == "main"
            && (self.ssh_config_override.is_some()
                || self.inject_snapshot_failure
                || self.inject_tree_hash_mismatch)
        {
            return Err(io::Error::other(
                "test controls are forbidden for runner_instance main",
            ));
        }
        match (
            &self.windows_runner_instance,
            &self.windows_runner_state_root,
        ) {
            (None, None) => {}
            (Some(instance), Some(root)) => {
                if instance.is_empty()
                    || !instance
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err(io::Error::other(
                        "windows_runner_instance must be a plain instance name",
                    ));
                }
                if instance == &self.runner_instance {
                    return Err(io::Error::other(
                        "windows_runner_instance must differ from runner_instance",
                    ));
                }
                if !root.starts_with('/')
                    || !root
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
                {
                    return Err(io::Error::other("windows_runner_state_root must be absolute and contain only ASCII alphanumerics, /, ., _, -"));
                }
            }
            _ => return Err(io::Error::other(
                "windows_runner_instance and windows_runner_state_root must be configured together",
            )),
        }
        if self.worktree_roots.iter().any(|p| !p.is_absolute()) {
            return Err(io::Error::other("worktree_roots must be absolute"));
        }
        if self
            .hosted_repositories
            .iter()
            .any(|p| !Path::new(p).is_absolute())
        {
            return Err(io::Error::other(
                "hosted_repositories must be absolute repository roots",
            ));
        }
        if self
            .hosted_repositories_placement_hint
            .as_ref()
            .is_some_and(|hint| !crate::hosted::valid_hint(hint))
        {
            return Err(io::Error::other(
                "hosted_repositories_placement_hint requires a valid host and non-null vm in the broker name grammar",
            ));
        }
        for (root, hint) in &self.hosted_repositories_placement_hints {
            if !Path::new(root).is_absolute() || !self.hosted_repositories.contains(root) {
                return Err(io::Error::other(
                    "hosted_repositories_placement_hints keys must be absolute repository roots listed in hosted_repositories",
                ));
            }
            if !crate::hosted::valid_hint(hint) {
                return Err(io::Error::other(
                    "hosted_repositories_placement_hints requires a valid host and non-null vm in the broker name grammar",
                ));
            }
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
            Some(Platform::Windows) => match (
                &self.windows_runner_instance,
                &self.windows_runner_state_root,
            ) {
                (Some(instance), Some(root)) => Ok(RunnerTarget {
                    instance: instance.clone(),
                    state_root: Some(root.clone()),
                    windows: None,
                    macos: None,
                }),
                _ => Err(io::Error::other(
                    "requested platform windows is not configured",
                )),
            },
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
        if instance == self.windows_runner_instance.as_deref() {
            return Ok(RunnerTarget {
                instance: instance.unwrap().into(),
                state_root: self.windows_runner_state_root.clone(),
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
    fn legacy_shadow_config_loads_but_is_ignored_and_not_serialized() {
        let scratch = cortexkit_test_support::ScratchDir::new("ignored-config");
        let path = scratch.join("config.jsonc");
        for value in [
            serde_json::json!({"enabled": true, "sample_rate": 1.0, "max_concurrent": 2}),
            serde_json::json!({"enabled": false, "sample_rate": -1.0, "max_concurrent": 0}),
            serde_json::json!(false),
            serde_json::json!(true),
        ] {
            let legacy = serde_json::json!({"shadow_to_hosted": value});
            std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            let config = Config::load(&path).unwrap();
            assert_eq!(
                serde_json::to_value(config).unwrap(),
                serde_json::to_value(Config::default()).unwrap(),
            );
        }
        assert!(serde_json::from_str::<Config>(r#"{"unknown_config_key":true}"#).is_err());
    }

    #[test]
    fn legacy_direct_linux_config_keys_load_but_cannot_select_a_runner() {
        let scratch = cortexkit_test_support::ScratchDir::new("legacy-linux-config");
        let path = scratch.join("config.jsonc");
        std::fs::write(
            &path,
            r#"{
            // Former direct-Linux routing settings remain loadable.
            "runner_instance": "main",
            "hosted_runners": false,
            "hosted_fleet_routing": false,
            "spill_to_hosted": true,
            "spill_after_s": 45,
            "spill_max_vcpus": 8,
            "spill_avoid_host": "unused-host",
            "queue_wait_limit_s": 300
        }"#,
        )
        .unwrap();
        let old_config = Config::load(&path).unwrap();
        assert_eq!(
            serde_json::to_value(old_config).unwrap(),
            serde_json::to_value(Config::default()).unwrap()
        );
        for value in [
            serde_json::json!(false),
            serde_json::json!({"obsolete": true}),
        ] {
            let legacy = serde_json::json!({
                "hosted_runners": value,
                "hosted_fleet_routing": value,
                "spill_to_hosted": value,
                "spill_after_s": value,
                "spill_max_vcpus": value,
                "spill_avoid_host": value,
                "queue_wait_limit_s": value,
            });
            std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            let config = Config::load(&path).unwrap();
            assert_eq!(
                serde_json::to_value(&config).unwrap(),
                serde_json::to_value(Config::default()).unwrap()
            );
            assert!(config.target(None).is_err());
            assert!(config
                .target(Some(&motor_protocol::Platform::Linux))
                .is_err());
        }
        std::fs::write(&path, r#"{"hosted_runner_typo":true}"#).unwrap();
        assert!(Config::load(&path).is_err());
    }
}
