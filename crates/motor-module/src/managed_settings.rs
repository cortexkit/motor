use std::{
    io,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;
use subc_client_rs::config::{
    ConfigDeclareRequest, ConfigLayerSnapshot, ConfigReviewRefusal, ConfigReviewReply,
    ConfigReviewRequest,
};
use subc_config::{
    ApplyKind, FieldChange, Layer, LayerValue, RecordedValue, ReviewedTuple, Schema,
    ValidationContext,
};

use crate::{config::SettingsError, Config, MacosRunner, WindowsRunner};

pub(crate) struct Declaration {
    user_file: String,
    document: Value,
    schema: Schema,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    admit_direct_exec: bool,
    direct_exec_max_timeout_secs: u64,
    network_routing: bool,
    linux_jobs_online_by_default: bool,
    cancel_other_checkout_requires_force: bool,
    memory_sizes: bool,
    allow_named_ignored_files: bool,
    worktree_roots: Vec<PathBuf>,
    windows_runners: Vec<WindowsRunner>,
    macos_runner: Option<MacosRunner>,
}

impl Declaration {
    pub(crate) fn new(user_file: PathBuf, default_worktree_roots: &[PathBuf]) -> io::Result<Self> {
        let user_file = user_file
            .into_os_string()
            .into_string()
            .map_err(|_| io::Error::other("the managed settings path must be valid UTF-8"))?;
        let mut document: Value =
            serde_json::from_str(include_str!("managed_settings.schema.json"))
                .expect("the embedded settings schema is JSON");
        document["properties"]["worktree_roots"]["default"] =
            serde_json::to_value(default_worktree_roots).map_err(io::Error::other)?;
        // The local subc-config version does not recognize x-ck-safety. The daemon
        // validates the marks on the declaration, which keeps them intact.
        let mut local_document = document.clone();
        if let Some(properties) = local_document["properties"].as_object_mut() {
            for property in properties.values_mut().filter_map(Value::as_object_mut) {
                property.remove("x-ck-safety");
            }
        }
        let schema = Schema::new(local_document).map_err(|error| {
            io::Error::other(format!(
                "invalid managed settings schema at {}: {:?}",
                error.path, error.code
            ))
        })?;
        Ok(Self {
            user_file,
            document,
            schema,
        })
    }

    pub(crate) fn request(&self) -> ConfigDeclareRequest {
        ConfigDeclareRequest::new(self.document.clone(), &self.user_file, vec![])
    }

    pub(crate) fn candidate(
        &self,
        module: &str,
        effective: Value,
        launch: &Config,
    ) -> Result<Config, Vec<String>> {
        let validated = self
            .tuple(module, &[LayerValue::new(Layer::User, effective)])
            .map_err(|error| error.reasons)?;
        config(validated.effective, launch).map_err(|error| vec![error.reason.to_string()])
    }

    pub(crate) fn review(
        &self,
        module: &str,
        request: &ConfigReviewRequest,
        launch: &Config,
    ) -> ConfigReviewReply {
        let result = (|| {
            let layers = request
                .layers
                .iter()
                .filter_map(|layer| layer.bytes.as_ref().map(|bytes| parse_layer(layer, bytes)))
                .collect::<Result<Vec<_>, _>>()?;
            let tuple = self.tuple(module, &layers)?;
            config(tuple.effective.clone(), launch).map_err(|error| {
                ConfigReviewRefusal::new(
                    "value_invalid",
                    error.paths.into_iter().map(str::to_owned).collect(),
                    vec![error.reason.to_string()],
                )
            })?;
            Ok(review_fields(module, request, &tuple))
        })();
        match result {
            Ok(fields) => ConfigReviewReply::new(fields, vec![]),
            Err(error) => ConfigReviewReply::new(vec![], vec![error]),
        }
    }

    fn tuple(
        &self,
        module: &str,
        layers: &[LayerValue],
    ) -> Result<ReviewedTuple, ConfigReviewRefusal> {
        self.schema
            .review_tuple(layers, &ValidationContext::new(module, None))
            .map_err(|error| {
                let reason = format!(
                    "settings do not match the schema at {}: {:?}",
                    error.path, error.code
                );
                ConfigReviewRefusal::new("value_invalid", vec![error.path], vec![reason])
            })
    }
}

/// Check a settings file with the same checks `config_apply` runs on the
/// settings the daemon sends: the schema first, then ck-motor's own
/// cross-field rules. Whoever
/// replaces the settings file runs this on the candidate first, because a
/// file the schema refuses leaves a restarted ck-motor waiting for settings
/// and serving nothing.
pub fn check_file(path: &Path) -> Result<(), Vec<String>> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| vec![format!("cannot read {}: {error}", path.display())])?;
    let json = subc_jsonc::jsonc_to_json(&text)
        .map_err(|error| vec![format!("{} is not valid JSONC: {error}", path.display())])?;
    let value = serde_json::from_str(&json)
        .map_err(|error| vec![format!("{} is not valid JSON: {error}", path.display())])?;
    let launch = Config::default();
    let declaration = Declaration::new(path.to_path_buf(), &launch.worktree_roots)
        .map_err(|error| vec![error.to_string()])?;
    declaration.candidate("motor", value, &launch).map(drop)
}

fn config(effective: Value, launch: &Config) -> Result<Config, SettingsError> {
    let settings: Settings = serde_json::from_value(effective).map_err(|error| SettingsError {
        paths: vec![],
        reason: io::Error::other(error),
    })?;
    let config = Config {
        admit_direct_exec: settings.admit_direct_exec,
        direct_exec_max_timeout_secs: settings.direct_exec_max_timeout_secs,
        network_routing: settings.network_routing,
        linux_jobs_online_by_default: settings.linux_jobs_online_by_default,
        cancel_other_checkout_requires_force: settings.cancel_other_checkout_requires_force,
        memory_sizes: settings.memory_sizes,
        allow_named_ignored_files: settings.allow_named_ignored_files,
        worktree_roots: settings.worktree_roots,
        windows_runners: settings.windows_runners,
        macos_runner: settings.macos_runner,
        ..launch.clone()
    };
    config.validate_settings()?;
    Ok(config)
}

fn parse_layer(
    layer: &ConfigLayerSnapshot,
    bytes: &[u8],
) -> Result<LayerValue, ConfigReviewRefusal> {
    let invalid =
        |reason: &str| ConfigReviewRefusal::new("value_invalid", vec![], vec![reason.into()]);
    let layer = layer
        .layer
        .known_layer()
        .ok_or_else(|| invalid("unknown settings layer"))?;
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("settings must be valid UTF-8"))?;
    let json = subc_jsonc::jsonc_to_json(text).map_err(|_| invalid("invalid JSONC settings"))?;
    let value = serde_json::from_str(&json).map_err(|_| invalid("invalid JSON settings"))?;
    Ok(LayerValue::new(layer, value))
}

fn review_fields(
    module: &str,
    request: &ConfigReviewRequest,
    tuple: &ReviewedTuple,
) -> Vec<FieldChange> {
    use ApplyKind::{Live, ModuleRestart};
    // Arrays are replaced as one field; the optional Mac's members are separate leaves.
    let paths = [
        ("/admit_direct_exec", Live),
        ("/direct_exec_max_timeout_secs", Live),
        ("/network_routing", Live),
        ("/memory_sizes", Live),
        ("/allow_named_ignored_files", Live),
        ("/worktree_roots", Live),
        ("/windows_runners", ModuleRestart),
        ("/macos_runner/host", ModuleRestart),
        ("/macos_runner/port", ModuleRestart),
        ("/macos_runner/user", ModuleRestart),
        ("/macos_runner/host_key", ModuleRestart),
        ("/macos_runner/instance", ModuleRestart),
        ("/macos_runner/state_root", ModuleRestart),
    ];
    paths
        .into_iter()
        .filter_map(|(path, apply)| {
            let base = request.base.as_ref();
            let old = base.and_then(|base| base.effective.pointer(path));
            let new = tuple.effective.pointer(path);
            let old_source = base
                .and_then(|base| base.sources.get(path))
                .copied()
                .unwrap_or(Layer::Default);
            let new_source = tuple.sources.get(path).copied().unwrap_or(Layer::Default);
            if old == new && old_source == new_source {
                return None;
            }
            let mut field = FieldChange::new(
                module,
                path,
                RecordedValue::new(old.cloned().unwrap_or(Value::Null)),
                RecordedValue::new(new.cloned().unwrap_or(Value::Null)),
                apply,
            );
            field.old_source = old_source;
            field.new_source = new_source;
            Some(field)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use subc_client_rs::config::{ConfigLayer, ConfigStatus, ConfigView};

    const HOST_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOQbca4geGC+qIj32MrwVGGuBxvSCm8EsEMRT41+YEW8";

    fn declaration() -> Declaration {
        Declaration::new(
            "/config/cortexkit/motor.jsonc".into(),
            &["/data/agent/worktrees".into()],
        )
        .unwrap()
    }

    fn review(
        declaration: &Declaration,
        user: Value,
        base: Option<ConfigView>,
    ) -> ConfigReviewReply {
        declaration.review(
            "motor",
            &ConfigReviewRequest::new(
                0,
                vec![ConfigLayerSnapshot::file(
                    "motor",
                    ConfigLayer::User,
                    &declaration.user_file,
                    Some(serde_json::to_vec(&user).unwrap()),
                )],
                base,
            ),
            &Config::default(),
        )
    }

    fn windows_runner() -> Value {
        json!({"name":"desk","host":"desk.example","user":"runner","host_key":HOST_KEY,"instance":"win","state_root":"C:/runner/state"})
    }

    #[test]
    fn schema_accepts_ordered_safety_bounds_on_boolean_settings() {
        let declaration = declaration();
        for (setting, bound) in [
            ("network_routing", "lower_only"),
            ("linux_jobs_online_by_default", "lower_only"),
            ("cancel_other_checkout_requires_force", "raise_only"),
            ("allow_named_ignored_files", "lower_only"),
        ] {
            let property = &declaration.document["properties"][setting];
            assert_eq!(property["type"], "boolean", "{setting}");
            assert_eq!(property["x-ck-bound"], bound, "{setting}");
            assert_eq!(property["x-ck-ordering"], json!([false, true]), "{setting}");
        }
        let defaults = declaration
            .candidate("motor", json!({}), &Config::default())
            .unwrap();
        assert!(!defaults.linux_jobs_online_by_default);
        assert!(defaults.cancel_other_checkout_requires_force);
        let changed = declaration
            .candidate(
                "motor",
                json!({
                    "linux_jobs_online_by_default": true,
                    "cancel_other_checkout_requires_force": false,
                }),
                &defaults,
            )
            .unwrap();
        assert!(changed.linux_jobs_online_by_default);
        assert!(!changed.cancel_other_checkout_requires_force);
    }

    #[test]
    fn declaration_advertises_safety_levels_without_changing_defaults() {
        let request = declaration().request();
        let settings = request.schema["properties"].as_object().unwrap();
        let network =
            json!({"value": true, "line": "Linux build jobs may ask for internet access"});
        let online = json!({"value": true, "line": "Linux build jobs can reach the internet"});
        let opt_in = json!({"value": false, "line": "Linux build jobs reach the internet only when they ask"});
        let force =
            json!({"value": true, "line": "Cancelling another checkout's job needs --force"});
        let send_ignored = json!({"value": true, "line": "Agents may send named Git-ignored files to build machines"});
        let keep_ignored =
            json!({"value": false, "line": "Files Git ignores never leave this computer"});
        let expected = json!({
            "network_routing": {
                "open": network, "balanced": network, "careful": network, "locked": network
            },
            "linux_jobs_online_by_default": {
                "open": online, "balanced": online, "careful": opt_in, "locked": opt_in
            },
            "cancel_other_checkout_requires_force": {
                "open": {"value": false, "line": "Any checkout can cancel any job"},
                "balanced": force, "careful": force, "locked": force
            },
            "allow_named_ignored_files": {
                "open": send_ignored, "balanced": send_ignored,
                "careful": keep_ignored, "locked": keep_ignored
            }
        });
        let marks: serde_json::Map<String, Value> = settings
            .iter()
            .filter_map(|(name, setting)| Some((name.clone(), setting.get("x-ck-safety")?.clone())))
            .collect();
        assert_eq!(Value::Object(marks), expected);

        assert_eq!(settings["network_routing"]["default"], false);
        assert_eq!(settings["linux_jobs_online_by_default"]["default"], false);
        assert_eq!(
            settings["cancel_other_checkout_requires_force"]["default"],
            true
        );
        assert_eq!(settings["allow_named_ignored_files"]["default"], false);
    }

    #[test]
    fn review_distinguishes_live_settings_from_restart_fields_and_reports_sources() {
        let declaration = declaration();
        let default = declaration.tuple("motor", &[]).unwrap();
        assert_eq!(
            default.effective["worktree_roots"],
            json!(["/data/agent/worktrees"])
        );
        assert!(default.effective.get("macos_runner").is_none());
        let base = ConfigView::new(
            0,
            default.effective,
            default.sources,
            vec![],
            ConfigStatus::Unstamped,
        );
        let response = review(
            &declaration,
            json!({
                "allow_named_ignored_files":false,
                "windows_runners":[windows_runner()],
                "macos_runner":{"host":"mac.example","user":"motor","host_key":HOST_KEY,"instance":"mac","state_root":"/runner/state"},
            }),
            Some(base),
        );
        assert!(response.refusals.is_empty(), "{:?}", response.refusals);
        let these: Vec<_> = response
            .fields
            .iter()
            .map(|field| (field.path.as_str(), field.apply, field.new_source))
            .collect();
        assert_eq!(
            these,
            [
                ("/allow_named_ignored_files", ApplyKind::Live, Layer::User),
                ("/windows_runners", ApplyKind::ModuleRestart, Layer::User),
                ("/macos_runner/host", ApplyKind::ModuleRestart, Layer::User),
                (
                    "/macos_runner/port",
                    ApplyKind::ModuleRestart,
                    Layer::Default
                ),
                ("/macos_runner/user", ApplyKind::ModuleRestart, Layer::User),
                (
                    "/macos_runner/host_key",
                    ApplyKind::ModuleRestart,
                    Layer::User
                ),
                (
                    "/macos_runner/instance",
                    ApplyKind::ModuleRestart,
                    Layer::User
                ),
                (
                    "/macos_runner/state_root",
                    ApplyKind::ModuleRestart,
                    Layer::User
                ),
            ]
        );
    }

    #[test]
    fn check_file_accepts_managed_keys_and_refuses_a_left_over_key() {
        let scratch = cortexkit_test_support::ScratchDir::new("motor-check-settings");
        let file = scratch.join("motor.jsonc");
        std::fs::write(
            &file,
            format!(
                "// comments are allowed\n{{\"admit_direct_exec\": true, \"windows_runners\": [{}],}}",
                windows_runner()
            ),
        )
        .unwrap();
        check_file(&file).unwrap();
        std::fs::write(&file, r#"{"memory_sizes": true, "return_large": true}"#).unwrap();
        let reasons = check_file(&file).unwrap_err();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("/return_large")),
            "{reasons:?}"
        );
    }

    #[test]
    fn review_and_apply_reject_the_same_cross_field_violation_and_unknown_keys() {
        let declaration = declaration();
        let collision = json!({
            "windows_runners":[windows_runner()],
            "macos_runner":{"host":"mac.example","user":"motor","host_key":HOST_KEY,"instance":"win","state_root":"/runner/state"},
        });
        for (settings, paths) in [
            (
                collision,
                &["/windows_runners", "/macos_runner/instance"][..],
            ),
            (
                json!({"broker_url":"https://example.invalid"}),
                &["/broker_url"][..],
            ),
        ] {
            let response = review(&declaration, settings.clone(), None);
            assert!(response.fields.is_empty());
            assert_eq!(response.refusals.len(), 1);
            assert_eq!(response.refusals[0].paths, paths);
            assert!(declaration
                .candidate("motor", settings, &Config::default())
                .is_err());
        }
    }
}
