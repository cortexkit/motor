//! Shared sandbox paths and Cargo inputs for compile-cache keys. Every job
//! builds with the same ones, otherwise identical sources produce unrelated
//! cache entries.
//!
//! [sccache 0.20.0's Rust key inputs](https://github.com/mozilla/sccache/blob/v0.20.0/src/compiler/rust.rs#L2155-L2280), in order:
//! 1. Cache format version.
//! 2. Compiler shared-library digests.
//! 3. Compiler arguments (cfgs sorted; extern, search paths, check-cfg, out-dir,
//!    diagnostic width and a JSON target's filename excluded), plus an incremental marker if enabled.
//! 4. Source-file digests from dep-info.
//! 5. Extern digests. Proc-macro dylibs use their `.rustc` metadata when available
//!    ([`hash_all_externs`](https://github.com/mozilla/sccache/blob/v0.20.0/src/util.rs#L469-L503)).
//! 6. Static-library digests.
//! 7. Target JSON contents.
//! 8. Dep-info environment dependencies (unset and empty differ) and Cargo variables.
//!    The blanket Cargo pass excludes `CARGO_MAKEFLAGS`, `CARGO_REGISTRIES_*`,
//!    `CARGO_TARGET_DIR`, `CARGO_BUILD_*` and `CARGO_ENCODED_RUSTFLAGS`; it does not
//!    exclude them from the dep-info pass.
//! 9. Compile cwd, which also winds up in the rlib.
//! 10. Compiler version.
//!
//! When configured, `SCCACHE_BASEDIRS` strips matching prefixes from key inputs
//! such as arguments, the cwd and environment values, except dep-info variables
//! named in `SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS`. Motor does not set these
//! options. Registry/git dependencies compile from their package
//! directory under the shared Cargo home, not from the workspace; every job
//! therefore sees the same working directory. The trusted shim strips CARGO_INCREMENTAL and
//! CARGO_BUILD_INCREMENTAL after Cargo has emitted per-crate incremental flags:
//! by default [sccache rejects a literal `1`](https://github.com/mozilla/sccache/blob/v0.20.0/src/commands.rs#L996-L1014)
//! in either variable even for cacheable dependencies.
//! `OUT_DIR` is hashed as environment input only when dep-info names it.
#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, path::Path};

#[cfg(target_os = "linux")]
pub(crate) const TARGET: &str = "/run/motor/target";
#[cfg(target_os = "linux")]
pub(crate) const CARGO_HOME: &str = "/motor-home/cargo";

/// Identifies the build-slot supervisor source embedded in this runner.
#[cfg(target_os = "linux")]
pub(crate) fn supervisor_digest() -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(include_bytes!("../../prefrontal-build-slot/src/main.rs"))
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn build_directory() -> String {
    format!("{TARGET}/bd/{{workspace-path-hash}}")
}

/// Set the output layout shared by isolated Linux jobs.
#[cfg(target_os = "linux")]
pub(crate) fn target_environment(env: &mut BTreeMap<String, String>) {
    env.insert("CARGO_TARGET_DIR".into(), TARGET.into());
    env.insert("CARGO_BUILD_BUILD_DIR".into(), build_directory());
}

/// Keep profile defaults identical for all jobs: they affect rustc's
/// arguments and sccache also hashes the Cargo profile environment values.
/// Explicit job or repository settings win over the space-saving Linux default.
#[cfg(target_os = "linux")]
pub(crate) fn profile_environment(
    env: &mut BTreeMap<String, String>,
    repository: &Path,
    tree: &str,
) {
    if !use_line_only_debug(env, repository, tree) {
        return;
    }
    for key in ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"] {
        env.insert(key.into(), "line-tables-only".into());
    }
}

#[cfg(target_os = "linux")]
fn use_line_only_debug(env: &BTreeMap<String, String>, repository: &Path, tree: &str) -> bool {
    if ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"]
        .iter()
        .any(|key| env.contains_key(*key))
    {
        return false;
    }
    for file in ["Cargo.toml", ".cargo/config.toml", ".cargo/config"] {
        let Some(text) = snapshot_profile(repository, tree, file) else {
            continue;
        };
        let config: toml::Value = match toml::from_str(&text) {
            Ok(config) => config,
            Err(error) => {
                profile_lookup_failed(file, "invalid_toml");
                tracing::warn!(file, tree, %error, "cannot parse Cargo profile settings; treating file as unset");
                continue;
            }
        };
        // Package-specific debug settings still apply on top of the profile default.
        if ["dev", "test"].iter().any(|profile| {
            config
                .get("profile")
                .and_then(|profiles| profiles.get(*profile))
                .and_then(|profile| profile.get("debug"))
                .is_some()
        }) {
            return false;
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn profile_lookup_failed(file: &str, reason: &'static str) {
    let source = match file {
        "Cargo.toml" => "manifest",
        ".cargo/config.toml" => "config_toml",
        _ => "legacy_config",
    };
    tracing::info!(source, reason, "Cargo profile lookup failed");
}

#[cfg(target_os = "linux")]
fn snapshot_profile(repository: &Path, tree: &str, file: &str) -> Option<String> {
    const MAX_BYTES: usize = 1024 * 1024;
    let entry = crate::workspace::git_bytes(repository, &["ls-tree", "-lz", tree, "--", file])
        .inspect_err(|_| profile_lookup_failed(file, "git_tree"))
        .ok()?;
    let entry = std::str::from_utf8(&entry)
        .inspect_err(|_| profile_lookup_failed(file, "invalid_utf8"))
        .ok()?;
    let metadata = entry.strip_suffix(&format!("\t{file}\0"))?;
    let mut fields = metadata.split_whitespace();
    let mode = fields.next()?;
    let kind = fields.next()?;
    let _object = fields.next()?;
    let size = fields.next()?.parse::<usize>().ok()?;
    if !matches!(mode, "100644" | "100755")
        || kind != "blob"
        || size > MAX_BYTES
        || fields.next().is_some()
    {
        return None;
    }
    // Immutable regular blobs cannot follow checkout symlinks or grow between the size check
    // and the read. Never open caller-controlled profile paths on the host filesystem.
    let blob = crate::workspace::git_bytes(repository, &["show", &format!("{tree}:{file}")])
        .inspect_err(|_| profile_lookup_failed(file, "git_blob"))
        .ok()?;
    String::from_utf8(blob)
        .inspect_err(|_| profile_lookup_failed(file, "invalid_utf8"))
        .ok()
}

#[cfg(all(test, target_os = "linux"))]
mod profile_tests;

#[cfg(all(test, unix))]
mod wrapper_tests {
    use cortexkit_test_support::ScratchDir;
    use std::{fs, process::Command};

    fn run(
        available: bool,
        compiler_exit: i32,
        administrative: bool,
        already_running: bool,
    ) -> (i32, String) {
        run_with_cargo_offline(
            available,
            compiler_exit,
            administrative,
            already_running,
            None,
        )
    }

    fn run_with_cargo_offline(
        available: bool,
        compiler_exit: i32,
        administrative: bool,
        already_running: bool,
        cargo_offline: Option<&str>,
    ) -> (i32, String) {
        let scratch = ScratchDir::new("sccache-startup-fallback");
        let wrapper = scratch.join("sccache");
        let backend = scratch.join("backend");
        let compiler = scratch.join("rustc");
        let events = scratch.join("events");
        crate::test_helpers::write_test_executable(
            &wrapper,
            include_str!("sccache-wrapper.sh").as_bytes(),
        )
        .unwrap();
        fs::write(
            wrapper.with_extension("backend"),
            backend.to_string_lossy().as_bytes(),
        )
        .unwrap();
        let ready = wrapper.with_extension("ready");
        let state = scratch.join("running");
        if already_running {
            fs::write(&state, "").unwrap();
        }
        crate::test_helpers::write_test_executable(&ready, b"#!/bin/bash\ntest -f \"$STATE\"\n")
            .unwrap();
        crate::test_helpers::write_test_executable(
            &backend,
            format!(
                "#!/bin/bash\n\
                 case \"$1\" in\n\
                 --start-server) echo startup >> \"$EVENTS\"; {}; exit {};;\n\
                 --show-stats) echo stats >> \"$EVENTS\"; exit 0;;\n\
                 *) if [[ -n ${{CARGO_INCREMENTAL+x}} || -n ${{CARGO_BUILD_INCREMENTAL+x}} ]]; then exit 77; fi\n\
                    if [[ -n ${{CARGO_NET_OFFLINE+x}} ]]; then echo offline-variable-leaked >> \"$EVENTS\"; exit 78; fi\n\
                    echo cached >> \"$EVENTS\"; exec \"$@\";;\n\
                 esac\n",
                if available { "touch \"$STATE\"" } else { ":" },
                if available { 0 } else { 2 }
            )
            .as_bytes(),
        )
        .unwrap();
        crate::test_helpers::write_test_executable(
            &compiler,
            format!("#!/bin/bash\necho compiler >> \"$EVENTS\"\nexit {compiler_exit}\n").as_bytes(),
        )
        .unwrap();
        let mut command = Command::new(&wrapper);
        command
            .env("EVENTS", &events)
            .env("STATE", &state)
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO_BUILD_INCREMENTAL", "1");
        if let Some(value) = cargo_offline {
            command.env("CARGO_NET_OFFLINE", value);
        } else {
            command.env_remove("CARGO_NET_OFFLINE");
        }
        if administrative {
            command.arg("--show-stats");
        } else {
            command.arg(&compiler);
        }
        let output = command.output().unwrap();
        (
            output.status.code().unwrap(),
            fs::read_to_string(events).unwrap(),
        )
    }

    #[test]
    fn unavailable_cache_server_runs_compiler_once() {
        assert_eq!(
            run(false, 0, false, false),
            (0, "startup\ncompiler\n".into())
        );
    }

    #[test]
    fn genuine_cached_compiler_failure_is_not_retried() {
        assert_eq!(
            run(true, 1, false, false),
            (1, "startup\ncached\ncompiler\n".into())
        );
    }

    #[test]
    fn genuine_uncached_compiler_failure_is_not_retried() {
        assert_eq!(
            run(false, 1, false, false),
            (1, "startup\ncompiler\n".into())
        );
    }

    #[test]
    fn running_server_is_reused_without_restarting() {
        assert_eq!(run(true, 0, false, true), (0, "cached\ncompiler\n".into()));
    }

    #[test]
    fn incremental_variables_are_stripped_for_cached_compiles_only() {
        assert_eq!(run(true, 0, false, true), (0, "cached\ncompiler\n".into()));
        assert_eq!(
            run(true, 0, false, false),
            (0, "startup\ncached\ncompiler\n".into())
        );
    }

    #[test]
    fn cached_compiler_exec_never_receives_cargo_net_offline() {
        for cargo_offline in [None, Some("true"), Some("false")] {
            assert_eq!(
                run_with_cargo_offline(true, 0, false, true, cargo_offline),
                (0, "cached\ncompiler\n".into()),
                "running server, CARGO_NET_OFFLINE={cargo_offline:?}"
            );
            assert_eq!(
                run_with_cargo_offline(true, 0, false, false, cargo_offline),
                (0, "startup\ncached\ncompiler\n".into()),
                "started server, CARGO_NET_OFFLINE={cargo_offline:?}"
            );
        }
    }

    #[test]
    fn cache_administration_is_forwarded_without_compiler_or_startup() {
        assert_eq!(run(true, 0, true, false), (0, "stats\n".into()));
    }
}
