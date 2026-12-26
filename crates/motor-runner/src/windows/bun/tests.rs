use super::*;
use cortexkit_test_support::ScratchDir;
#[cfg(unix)]
use std::sync::Arc;

fn integrity(bytes: &[u8]) -> Integrity {
    Integrity {
        algorithm: "sha256".into(),
        hex: hex_sha256(bytes),
    }
}
fn public_source() -> store::Provenance {
    store::Provenance {
        registry: "https://registry.npmjs.org/".into(),
        origin: "https://registry.npmjs.org".into(),
        scope: None,
        credentialed: false,
    }
}
fn blob(root: &Path, source: &store::Provenance, hash: &Integrity) -> PathBuf {
    source.partition(root).join(&hash.algorithm).join(&hash.hex)
}

#[test]
fn integrity_mismatch_is_refused_and_quarantined() {
    let scratch = ScratchDir::new("bun-cas-mismatch");
    let expected = integrity(b"verified compressed tarball");
    let error = verified_blob(
        scratch.path(),
        &expected,
        || Ok(b"corrupt tarball".to_vec()),
    )
    .unwrap_err();
    assert_eq!(error, RefusalKind::BunIntegrityMismatch);
    assert!(!blob(scratch.path(), &public_source(), &expected).exists());
    let quarantined = fs::read_dir(scratch.join("quarantine"))
        .unwrap()
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(quarantined.len(), 1);
    let diagnostic = fs::read(quarantined[0].path()).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&diagnostic).unwrap();
    assert_eq!(value["size"], 15);
    assert_eq!(value["expected"]["hex"], expected.hex);
    assert!(!diagnostic
        .windows(15)
        .any(|part| part == b"corrupt tarball"));
    verified_blob(scratch.path(), &expected, || {
        Ok(b"second rejected body".to_vec())
    })
    .unwrap_err();
    assert_eq!(fs::read_dir(scratch.join("quarantine")).unwrap().count(), 1);
}

#[test]
fn warm_blobs_are_reverified_and_do_not_need_a_registry() {
    let scratch = ScratchDir::new("bun-cas-reuse");
    let expected = integrity(b"good tarball");
    verified_blob(scratch.path(), &expected, || Ok(b"good tarball".to_vec())).unwrap();
    assert_eq!(
        verified_blob(scratch.path(), &expected, || panic!(
            "warm cache contacted registry"
        ))
        .unwrap(),
        b"good tarball"
    );
    fs::write(
        blob(scratch.path(), &public_source(), &expected),
        b"bit rot",
    )
    .unwrap();
    assert_eq!(
        verified_blob(scratch.path(), &expected, || panic!(
            "corruption must be refused"
        ))
        .unwrap_err(),
        RefusalKind::BunIntegrityMismatch
    );
}

fn row() -> bun::LockedPackage {
    bun::LockedPackage {
        package: Package {
            placement: "alias".into(),
            name: "@private/win".into(),
            version: "1.0.0".into(),
            integrity: integrity(b"tarball"),
            windows: true,
            bins: Vec::new(),
            bin_dir: None,
        },
        url: String::new(),
    }
}

#[test]
fn private_credentials_grants_and_locked_url_policy_are_checked_before_cache_access() {
    let mut config = RegistryConfig::default();
    config.scopes.insert(
        "@private".into(),
        Scope {
            registry: "https://npm.example.test/".into(),
            credential_file: None,
            repositories: vec!["/repo".into()],
        },
    );
    let refusal = resolve(&config, "/repo", "m/project", &row())
        .err()
        .unwrap();
    assert_eq!(refusal.kind, RefusalKind::BunCredentialsUnavailable);
    assert_eq!(refusal.package, "@private/win");
    config.scopes.get_mut("@private").unwrap().credential_file = Some("host-only-token".into());
    assert_eq!(
        resolve(&config, "/other-repo", "m/project", &row())
            .err()
            .unwrap()
            .kind,
        RefusalKind::BunRegistryUnauthorized
    );
    for url in [
        "http://npm.example.test/p.tgz",
        "https://secret@npm.example.test/p.tgz",
        "https://npm.example.test/p.tgz?token=secret",
        "https://other.test/p.tgz",
        "https://npm.example.test/%2e%2e/p.tgz",
        "https://npm.example.test/@other/win/-/win-1.0.0.tgz",
        "https://npm.example.test/@private/other/-/other-1.0.0.tgz",
        "https://npm.example.test/@private/win/-/win-2.0.0.tgz",
    ] {
        let mut row = row();
        row.url = url.into();
        let refusal = resolve(&config, "/repo", "m/project", &row).err().unwrap();
        assert_eq!(refusal.kind, RefusalKind::BunRegistryUnauthorized);
        assert!(!refusal.to_string().contains("secret"));
        assert_eq!(&*refusal.registry_origin, "https://npm.example.test");
    }
}

#[test]
fn publication_provenance_prevents_public_sri_alias_hits() {
    let scratch = ScratchDir::new("bun-provenance-alias");
    let body = b"private compressed payload";
    let expected = integrity(body);
    let mut private = public_source();
    private.scope = Some("@private".into());
    private.credentialed = true;
    let mut lease = Lease::default();
    store::get(
        scratch.path(),
        &private,
        &expected,
        1024,
        &mut lease,
        || Ok(body.to_vec()),
    )
    .unwrap();
    for source in [
        public_source(),
        store::Provenance {
            scope: Some("@private".into()),
            ..public_source()
        },
    ] {
        let error = store::get(
            scratch.path(),
            &source,
            &expected,
            1024,
            &mut Lease::default(),
            || Err(RefusalKind::BunRegistryUnauthorized),
        )
        .unwrap_err();
        assert_eq!(error, RefusalKind::BunRegistryUnauthorized);
        assert!(!blob(scratch.path(), &source, &expected).exists());
    }
    let record: serde_json::Value = serde_json::from_slice(
        &fs::read(private.partition(scratch.path()).join("provenance.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["scope"], "@private");
    assert_eq!(record["credentialed"], true);
}

#[test]
fn quota_refuses_before_write_while_all_objects_are_leased() {
    let scratch = ScratchDir::new("bun-quota-active");
    let source = public_source();
    let a = integrity(b"aaaa");
    let b = integrity(b"bbbb");
    let mut running = Lease::default();
    store::get(scratch.path(), &source, &a, 4, &mut running, || {
        Ok(b"aaaa".to_vec())
    })
    .unwrap();
    assert_eq!(
        store::get(
            scratch.path(),
            &source,
            &b,
            4,
            &mut Lease::default(),
            || Ok(b"bbbb".to_vec())
        )
        .unwrap_err(),
        RefusalKind::BunCacheMissing
    );
    assert!(blob(scratch.path(), &source, &a).exists());
    assert!(!blob(scratch.path(), &source, &b).exists());
    drop(running);
    store::get(
        scratch.path(),
        &source,
        &b,
        4,
        &mut Lease::default(),
        || Ok(b"bbbb".to_vec()),
    )
    .unwrap();
    assert!(!blob(scratch.path(), &source, &a).exists());
}

#[test]
fn interleaved_preparations_cannot_overfill_store_or_evict_each_others_pins() {
    let scratch = ScratchDir::new("bun-quota-interleaved");
    let root = scratch.path();
    let source = public_source();
    let a = integrity(b"a");
    let b = integrity(b"bbb");
    let c = integrity(b"c");
    let mut first = Lease::default();
    let mut second = Lease::default();
    store::SCANS.set(0);
    store::get(root, &source, &a, 4, &mut first, || Ok(b"a".to_vec())).unwrap();
    store::get(root, &source, &b, 4, &mut second, || Ok(b"bbb".to_vec())).unwrap();
    assert_eq!(
        store::get(root, &source, &c, 4, &mut first, || Ok(b"c".to_vec())).unwrap_err(),
        RefusalKind::BunCacheMissing
    );
    assert_eq!(store::SCANS.get(), 2);
    assert!(blob(root, &source, &a).exists());
    assert!(blob(root, &source, &b).exists());
    assert!(!blob(root, &source, &c).exists());

    drop(second);
    store::get(root, &source, &c, 4, &mut first, || Ok(b"c".to_vec())).unwrap();
    assert!(blob(root, &source, &a).exists());
    assert!(!blob(root, &source, &b).exists());
    assert!(blob(root, &source, &c).exists());
}

#[test]
fn repeated_workspace_packages_share_one_pin_per_blob() {
    let scratch = ScratchDir::new("bun-deduplicated-pins");
    let source = public_source();
    let hash = integrity(b"shared");
    let mut lease = Lease::default();
    for _ in 0..12 {
        store::get(scratch.path(), &source, &hash, 6, &mut lease, || {
            Ok(b"shared".to_vec())
        })
        .unwrap();
        assert_eq!(lease.pin_count(), 1);
    }
    let probe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(blob(scratch.path(), &source, &hash).with_extension("pin"))
        .unwrap();
    assert!(fs2::FileExt::try_lock_exclusive(&probe).is_err());
    drop(lease);
    fs2::FileExt::try_lock_exclusive(&probe).unwrap();
}

#[cfg(unix)]
#[test]
fn pin_diagnostics_follow_job_acquisition_and_error_unwind() {
    #[derive(Clone, Default)]
    struct LogBytes(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogBytes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let scratch = ScratchDir::new("bun-pin-diagnostics");
    let source = public_source();
    let job_id = uuid::Uuid::now_v7();
    let logs = LogBytes::default();
    let result: Result<(), RefusalKind> = tracing::subscriber::with_default(
        motor_protocol::logging::LineSubscriber::new("[runner]", logs.clone()),
        || {
            let mut lease = Lease::for_job(job_id);
            store::get(
                scratch.path(),
                &source,
                &integrity(b"first"),
                64,
                &mut lease,
                || Ok(b"first".to_vec()),
            )?;
            log_pin_usage();
            store::get(
                scratch.path(),
                &source,
                &integrity(b"second"),
                64,
                &mut lease,
                || Ok(b"wrong digest".to_vec()),
            )?;
            Ok(())
        },
    );
    assert_eq!(result.unwrap_err(), RefusalKind::BunIntegrityMismatch);
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains(&job_id.to_string()), "{text}");
    for expected in [
        "Bun package pin acquired",
        "lease_pins=1",
        "Bun package pin usage",
        "Bun package lease dropped",
        "released_pins=1",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    let probe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(blob(scratch.path(), &source, &integrity(b"first")).with_extension("pin"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&probe).unwrap();
}

#[test]
fn quota_evicts_lru_not_recent_verified_hit() {
    let scratch = ScratchDir::new("bun-quota-lru");
    let source = public_source();
    for body in [b"aaaa", b"bbbb"] {
        store::get(
            scratch.path(),
            &source,
            &integrity(body),
            8,
            &mut Lease::default(),
            || Ok(body.to_vec()),
        )
        .unwrap();
    }
    store::get(
        scratch.path(),
        &source,
        &integrity(b"aaaa"),
        8,
        &mut Lease::default(),
        || panic!("warm hit fetched"),
    )
    .unwrap();
    store::get(
        scratch.path(),
        &source,
        &integrity(b"cccc"),
        8,
        &mut Lease::default(),
        || Ok(b"cccc".to_vec()),
    )
    .unwrap();
    assert!(blob(scratch.path(), &source, &integrity(b"aaaa")).exists());
    assert!(!blob(scratch.path(), &source, &integrity(b"bbbb")).exists());
    assert!(blob(scratch.path(), &source, &integrity(b"cccc")).exists());
}

#[test]
fn lost_access_counter_recovers_without_fetching_or_losing_lru_order() {
    let source = public_source();
    for contents in [Some(b"".as_slice()), Some(b"\xff".as_slice()), None] {
        let scratch = ScratchDir::new("bun-lost-access-counter");
        let root = scratch.path();
        for body in [b"aaaa", b"bbbb", b"cccc"] {
            store::get(
                root,
                &source,
                &integrity(body),
                12,
                &mut Lease::default(),
                || Ok(body.to_vec()),
            )
            .unwrap();
        }
        let counter = root.join("access-counter");
        match contents {
            Some(contents) => fs::write(&counter, contents).unwrap(),
            None => fs::remove_file(&counter).unwrap(),
        }

        let a = integrity(b"aaaa");
        let a_path = blob(root, &source, &a);
        assert_eq!(
            store::get(root, &source, &a, 12, &mut Lease::default(), || panic!(
                "warm hit fetched after counter loss"
            ))
            .unwrap(),
            b"aaaa"
        );
        assert_eq!(fs::read_to_string(counter).unwrap(), "4");
        assert_eq!(
            fs::read_to_string(a_path.with_extension("used")).unwrap(),
            "4"
        );
        store::get(
            root,
            &source,
            &integrity(b"dddd"),
            12,
            &mut Lease::default(),
            || Ok(b"dddd".to_vec()),
        )
        .unwrap();
        assert!(a_path.exists());
        assert!(!blob(root, &source, &integrity(b"bbbb")).exists());
        assert!(blob(root, &source, &integrity(b"cccc")).exists());
    }
}

#[test]
fn one_lease_reuses_store_scan_until_quota_pressure() {
    let scratch = ScratchDir::new("bun-quota-scans");
    let root = scratch.path();
    let source = public_source();
    let quota = 16;
    let old = integrity(b"old!");
    store::get(root, &source, &old, quota, &mut Lease::default(), || {
        Ok(b"old!".to_vec())
    })
    .unwrap();
    store::SCANS.set(0);
    let mut lease = Lease::default();
    for byte in 0..12 {
        let hash = integrity(&[byte]);
        store::get(root, &source, &hash, quota, &mut lease, || Ok(vec![byte])).unwrap();
        store::get(root, &source, &hash, quota, &mut lease, || {
            panic!("a verified hit must not fetch")
        })
        .unwrap();
    }
    assert_eq!(store::SCANS.get(), 1);
    assert!(blob(root, &source, &old).exists());
    let new = integrity(b"new!");
    store::get(root, &source, &new, quota, &mut lease, || {
        Ok(b"new!".to_vec())
    })
    .unwrap();
    assert_eq!(store::SCANS.get(), 2);
    assert!(!blob(root, &source, &old).exists());
    assert!(blob(root, &source, &new).exists());
}

#[cfg(unix)]
#[test]
fn stopped_bun_preparation_does_not_fetch_next_package_or_write_skips() {
    let scratch = ScratchDir::new("bun-stop");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let checkout = staging.join("m/project");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(checkout.join("package.json"), "{}").unwrap();
    fs::write(checkout.join("bun.lock"), r#"{"lockfileVersion":1,"workspaces":{"":{"dependencies":{"a":"1.0.0","b":"1.0.0"}}},"packages":{"a":["a@1.0.0","",{},"sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ="],"b":["b@1.0.0","",{},"sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="]}}"#).unwrap();
    let control = Arc::new(crate::setup_control::SetupControl::new());
    let mut fetched = 0;
    let result = crate::setup_control::scope(control.clone(), || {
        prepare_with_fetch(&config, &staging, "/repo", &[checkout], |_| {
            fetched += 1;
            if fetched == 1 {
                control.stop(crate::setup_control::StopReason::JobEnded);
                Ok(b"hello".to_vec())
            } else {
                Err(RefusalKind::BunFetchUnavailable)
            }
        })
    });
    assert_eq!(fetched, 1);
    let error = result.unwrap_err();
    assert!(error
        .get_ref()
        .unwrap()
        .is::<crate::setup_control::Stopped>());
    assert!(!staging.join("bun-seed/manifest.json").exists());
}

#[test]
fn registry_missing_and_unauthorized_are_indistinguishable() {
    assert_eq!(fetch_status(401), Err(RefusalKind::BunRegistryUnauthorized));
    assert_eq!(fetch_status(403), fetch_status(401));
    assert_eq!(fetch_status(404), fetch_status(401));
}

#[test]
fn uppercase_node_modules_is_not_a_host_project_input() {
    let scratch = ScratchDir::new("bun-case-project");
    for (index, name) in ["NODE_MODULES", "node_moduleſ"].iter().enumerate() {
        let root = scratch.join(index.to_string());
        let modules = root.join(name).join("hostile");
        fs::create_dir_all(&modules).unwrap();
        fs::write(modules.join("bun.lock"), "invalid").unwrap();
        let mut files = Vec::new();
        discover(&root, &mut files).unwrap();
        assert!(files.is_empty());
    }
}

#[test]
fn malformed_digest_is_refused_without_any_store_access() {
    let scratch = ScratchDir::new("bun-malformed-digest");
    let root = scratch.join("absent-store");
    let bad = Integrity {
        algorithm: "../outside".into(),
        hex: "digest".into(),
    };
    assert_eq!(
        store::get(
            &root,
            &public_source(),
            &bad,
            1024,
            &mut Lease::default(),
            || panic!("invalid digest reached fetch")
        )
        .unwrap_err(),
        RefusalKind::BunLockInvalid
    );
    assert!(!root.exists());
}

#[test]
fn local_inputs_are_lexical_and_require_discovered_manifests() {
    let checkout = PathBuf::from("unmaterialized-checkout");
    let project = checkout.join("project");
    let files = vec![checkout.join("vendor/package.json")];
    validate_local(
        "m/project",
        &project,
        &checkout,
        &["../vendor".into()],
        &files,
    )
    .unwrap();
    assert!(validate_local(
        "m/project",
        &project,
        &checkout,
        &["../absent".into()],
        &files
    )
    .is_err());
    for local in [
        r"\\evil\share",
        "C:/host",
        "",
        "/host",
        r"foo\bar",
        "../../outside",
    ] {
        assert!(validate_local("m/project", &project, &checkout, &[local.into()], &files).is_err());
    }
}

#[cfg(unix)]
pub(super) fn config(root: &Path) -> crate::engine::Config {
    let mut config = crate::engine::Config::new(root.join("state"), "bun");
    config.windows = Some(Arc::new(serde_json::from_value(serde_json::json!({
        "layout_root": root, "baseline": "base", "memory_mib": 4096, "cpu_set": [0], "toolchain_version": "test"
    })).unwrap()));
    config
}

/// Preserve a real lock's graph and platform metadata, substituting small,
/// integrity-checked archives so cache/projection failures need no registry.
#[cfg(unix)]
fn real_lock_registry(lock: &str) -> (String, BTreeMap<String, Vec<u8>>) {
    use base64::Engine;
    let mut lock = bun::text_json(lock).unwrap();
    let mut archives = BTreeMap::new();
    for row in lock["packages"].as_object_mut().unwrap().values_mut() {
        let resolution = row[0].as_str().unwrap();
        let at = resolution.rfind('@').unwrap();
        let (name, version) = (&resolution[..at], &resolution[at + 1..]);
        let mut metadata = row[2].clone();
        metadata["name"] = name.into();
        metadata["version"] = version.into();
        metadata["scripts"] = serde_json::json!({"preinstall":"echo ran > lifecycle-ran"});
        let mut tar = tar::Builder::new(Vec::new());
        let bytes = serde_json::to_vec(&metadata).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(bytes.len() as u64);
        header.set_cksum();
        tar.append_data(&mut header, "package/package.json", bytes.as_slice())
            .unwrap();
        let bins: Vec<_> = match &metadata["bin"] {
            serde_json::Value::String(bin) => vec![bin.as_str()],
            serde_json::Value::Object(bins) => bins
                .values()
                .filter_map(serde_json::Value::as_str)
                .collect(),
            _ => Vec::new(),
        };
        for bin in bins {
            let bytes = b"#!/usr/bin/env node\n";
            header.set_mode(0o755);
            header.set_size(bytes.len() as u64);
            header.set_cksum();
            tar.append_data(
                &mut header,
                format!("package/{}", bin.trim_start_matches("./")),
                &bytes[..],
            )
            .unwrap();
        }
        let mut compressed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        compressed.write_all(&tar.into_inner().unwrap()).unwrap();
        let bytes = compressed.finish().unwrap();
        let path = format!(
            "/{name}/-/{}-{version}.tgz",
            name.rsplit('/').next().unwrap()
        );
        row[3] = format!(
            "sha256-{}",
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&bytes))
        )
        .into();
        archives.insert(path, bytes);
    }
    (lock.to_string(), archives)
}

#[cfg(unix)]
fn stage_real_project(staging: &Path, name: &str, manifest: &str, lock: &str) -> PathBuf {
    let checkout = staging.join("m").join(name);
    fs::create_dir_all(&checkout).unwrap();
    fs::write(checkout.join("package.json"), manifest).unwrap();
    fs::write(checkout.join("bun.lock"), lock).unwrap();
    checkout
}

#[cfg(unix)]
#[test]
fn nameless_project_with_tracked_node_modules_fixture_prepares() {
    let scratch = ScratchDir::new("bun-nameless-project");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let (lock, archives) = real_lock_registry(
        r#"{
          "lockfileVersion": 1,
          "workspaces": {"": {"name": "@cortexkit/alfonso", "dependencies": {"gopd": "1.2.0"}}},
          "packages": {"gopd": ["gopd@1.2.0", "", {}, ""]}
        }"#,
    );
    let relative = "Users/test/Work/Projects/CortexKit-scratch/prefrontal-batch-1127b";
    let checkout = stage_real_project(
        &staging,
        relative,
        r#"{"private":true,"version":"3.17.4","dependencies":{"gopd":"1.2.0"}}"#,
        &lock,
    );
    for target in [
        "darwin-arm64",
        "darwin-x64",
        "darwin-x64-baseline",
        "linux-arm64",
        "linux-arm64-musl",
        "linux-x64",
        "linux-x64-baseline",
        "linux-x64-musl",
        "linux-x64-musl-baseline",
        "windows-arm64",
        "windows-x64",
    ] {
        let directory = checkout.join("platform-packages").join(target);
        fs::create_dir_all(&directory).unwrap();
        let stub =
            serde_json::json!({"name": format!("@cortexkit/alfonso-{target}"), "version": "0.1.0"});
        fs::write(directory.join("package.json"), stub.to_string()).unwrap();
    }
    let fixture = checkout.join(
        "crates/prefrontal-core-module/tests/fixtures/gather/roots/repoA/node_modules/pkg/lib/x.js",
    );
    fs::create_dir_all(fixture.parent().unwrap()).unwrap();
    fs::write(&fixture, b"fixture source").unwrap();
    prepare_with_fetch(
        &config,
        &staging,
        "/repo",
        std::slice::from_ref(&checkout),
        |target| Ok(archives[target.url.path()].clone()),
    )
    .unwrap();
    let cache = scratch.join("guest-cache");
    let manifest = bun::prepare_cache(&staging.join("bun-seed"), &staging.join("m"), &cache)
        .unwrap()
        .unwrap();
    let [project] = manifest.projects.as_slice() else {
        panic!(
            "expected only the root project, got {:?}",
            manifest.projects
        );
    };
    assert_eq!(project.path, format!("m/{relative}"));
    assert_eq!(project.name, "");
    assert_eq!(project.version, "3.17.4");
    assert!(project.skipped.is_none());

    let output = std::process::Command::new("bun")
        .args([
            "install",
            "--offline",
            "--frozen-lockfile",
            "--ignore-scripts",
        ])
        .env("BUN_INSTALL_CACHE_DIR", &cache)
        .current_dir(&checkout)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    bun::verify_installed(project, &checkout).unwrap();
    assert_eq!(fs::read(fixture).unwrap(), b"fixture source");
}

#[cfg(unix)]
#[test]
fn probe_missing_transitives_do_not_publish_a_partial_seed() {
    let scratch = ScratchDir::new("bun-probe-partial");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let original = include_str!("../../../test-fixtures/javascript/bunprobe/bun.lock");
    let parsed = bun::read_lock("m/probe", original).unwrap();
    for name in [
        "@biomejs/biome",
        "onnxruntime-node",
        "gopd",
        "escape-string-regexp",
        "type-fest",
        "define-data-property",
        "has-property-descriptors",
        "object-keys",
        "es-define-property",
        "es-errors",
    ] {
        assert!(
            parsed
                .iter()
                .any(|row| row.package.name == name && row.package.windows),
            "{name} was dropped from the Windows graph"
        );
    }
    let (lock, archives) = real_lock_registry(original);
    let checkout = stage_real_project(
        &staging,
        "probe",
        include_str!("../../../test-fixtures/javascript/bunprobe/package.json"),
        &lock,
    );
    let mut fetched = Vec::new();
    prepare_with_fetch(
        &config,
        &staging,
        "/repo",
        std::slice::from_ref(&checkout),
        |target| {
            fetched.push(target.url.path().to_owned());
            if target.url.path().starts_with("/gopd/") {
                Err(RefusalKind::BunFetchUnavailable)
            } else {
                Ok(archives[target.url.path()].clone())
            }
        },
    )
    .unwrap();
    assert!(fetched.iter().any(|p| p.starts_with("/@biomejs/biome/")));
    let seed = staging.join("bun-seed");
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(seed.join("manifest.json")).unwrap()).unwrap();
    let refusal = manifest.projects[0].skipped.as_ref().unwrap();
    assert_eq!(refusal.package, "gopd");
    assert_eq!(refusal.check, Some(bun::Check::Download));
    assert!(refusal.missing.iter().any(|p| p.name == "gopd"));
    assert!(refusal.missing.len() <= 5);
    for row in &manifest.projects[0].packages {
        assert!(
            !seed.join(row.integrity.blob_path()).exists(),
            "incomplete project published {}",
            row.name
        );
    }
    let cache = scratch.join("guest-cache");
    let prepared = bun::prepare_cache(&seed, &staging.join("m"), &cache).expect("prepare_cache");
    let prepared = prepared.expect("manifest");
    assert!(prepared.projects[0].skipped.is_some());
    assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn probe_complete_windows_graph_installs_offline_without_scripts() {
    let scratch = ScratchDir::new("bun-probe-complete");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let (lock, archives) = real_lock_registry(include_str!(
        "../../../test-fixtures/javascript/bunprobe/bun.lock"
    ));
    let checkout = stage_real_project(
        &staging,
        "probe",
        include_str!("../../../test-fixtures/javascript/bunprobe/package.json"),
        &lock,
    );
    let mut fetched = std::collections::BTreeSet::new();
    prepare_with_fetch(
        &config,
        &staging,
        "/repo",
        std::slice::from_ref(&checkout),
        |target| {
            fetched.insert(target.url.path().to_owned());
            Ok(archives[target.url.path()].clone())
        },
    )
    .unwrap();
    let cache = scratch.join("cache");
    let manifest = bun::prepare_cache(&staging.join("bun-seed"), &staging.join("m"), &cache)
        .unwrap()
        .unwrap();
    let project = &manifest.projects[0];
    assert!(project.skipped.is_none());
    assert_eq!(
        fetched.len(),
        project.packages.iter().filter(|p| p.windows).count()
    );
    for package in project.packages.iter().filter(|p| p.windows) {
        assert!(
            cache
                .join(bun::cache_key(package, &manifest.registries).unwrap())
                .join("package.json")
                .is_file(),
            "{} was not projected",
            package.name
        );
    }
    let output = std::process::Command::new("bun")
        .args([
            "install",
            "--offline",
            "--frozen-lockfile",
            "--ignore-scripts",
            "--backend=copyfile",
            "--os=win32",
            "--cpu=x64",
        ])
        .env("BUN_INSTALL_CACHE_DIR", &cache)
        .current_dir(&checkout)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    bun::verify_installed(project, &checkout).unwrap();
    assert!(!checkout.join("lifecycle-ran").exists());
}

#[cfg(unix)]
#[test]
fn network_foreign_optional_archives_are_not_required_but_windows_is() {
    let scratch = ScratchDir::new("bun-network-platform");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let original = include_str!("../../../../../script/runner/network-fixture/bun.lock");
    let (lock, archives) = real_lock_registry(original);
    let rows = bun::read_lock("m/network", &lock).unwrap();
    let checkout = stage_real_project(
        &staging,
        "network",
        include_str!("../../../../../script/runner/network-fixture/package.json"),
        &lock,
    );
    let allowed: std::collections::BTreeSet<_> = rows
        .iter()
        .filter(|r| r.package.windows)
        .map(|r| {
            resolve(&RegistryConfig::default(), "/repo", "m/network", r)
                .unwrap()
                .url
                .path()
                .to_owned()
        })
        .collect();
    prepare_with_fetch(
        &config,
        &staging,
        "/repo",
        std::slice::from_ref(&checkout),
        |target| {
            if allowed.contains(target.url.path()) {
                Ok(archives[target.url.path()].clone())
            } else {
                Err(RefusalKind::BunCacheMissing)
            }
        },
    )
    .unwrap();
    let seed = staging.join("bun-seed");
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(seed.join("manifest.json")).unwrap()).unwrap();
    assert!(
        manifest.projects[0].skipped.is_none(),
        "{:?}",
        manifest.projects[0].skipped
    );
    let foreign = rows
        .iter()
        .find(|r| r.package.name == "@esbuild/aix-ppc64")
        .unwrap();
    let windows = rows
        .iter()
        .find(|r| r.package.name == "@esbuild/win32-x64")
        .unwrap();
    assert!(!seed.join(foreign.package.integrity.blob_path()).exists());
    let prepared = bun::prepare_cache(&seed, &staging.join("m"), &scratch.join("complete-cache"))
        .unwrap()
        .unwrap();
    assert!(prepared.projects[0].skipped.is_none());
    fs::remove_file(seed.join(windows.package.integrity.blob_path())).unwrap();
    let prepared = bun::prepare_cache(&seed, &staging.join("m"), &scratch.join("missing-cache"))
        .unwrap()
        .unwrap();
    let refusal = prepared.projects[0].skipped.as_ref().unwrap();
    assert_eq!(refusal.kind, RefusalKind::BunCacheMissing);
    assert_eq!(refusal.package, "@esbuild/win32-x64");
    assert_eq!(refusal.missing[0].name, "@esbuild/win32-x64");
    assert_eq!(
        fs::read_dir(scratch.join("missing-cache")).unwrap().count(),
        0
    );
}

#[cfg(unix)]
#[test]
fn probe_guest_missing_transitives_and_late_reads_leave_no_cache_prefix() {
    let scratch = ScratchDir::new("bun-probe-guest-partial");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let (lock, archives) = real_lock_registry(include_str!(
        "../../../test-fixtures/javascript/bunprobe/bun.lock"
    ));
    let checkout = stage_real_project(
        &staging,
        "probe",
        include_str!("../../../test-fixtures/javascript/bunprobe/package.json"),
        &lock,
    );
    prepare_with_fetch(&config, &staging, "/repo", &[checkout], |target| {
        Ok(archives[target.url.path()].clone())
    })
    .unwrap();
    let seed = staging.join("bun-seed");
    let rows = bun::read_lock("m/probe", &lock).unwrap();
    let mut removed = Vec::new();
    for name in ["gopd", "escape-string-regexp", "type-fest"] {
        let package = &rows
            .iter()
            .find(|r| r.package.name == name)
            .unwrap()
            .package;
        let path = seed.join(package.integrity.blob_path());
        removed.push((path.clone(), fs::read(&path).unwrap()));
        fs::remove_file(path).unwrap();
    }
    let cache = scratch.join("missing-cache");
    let manifest = bun::prepare_cache(&seed, &staging.join("m"), &cache)
        .unwrap()
        .unwrap();
    let refusal = manifest.projects[0].skipped.as_ref().unwrap();
    assert_eq!(refusal.check, Some(bun::Check::SeedBlobs));
    assert_eq!(
        refusal
            .missing
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        ["escape-string-regexp", "gopd", "type-fest"]
    );
    assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
    for (path, bytes) in removed {
        fs::write(path, bytes).unwrap();
    }
    let late = rows.iter().find(|r| r.package.name == "type-fest").unwrap();
    // A sparse oversized blob passes existence preflight but fails bounded read.
    fs::File::create(seed.join(late.package.integrity.blob_path()))
        .unwrap()
        .set_len(bun::MAX_BLOB_BYTES + 1)
        .unwrap();
    let cache = scratch.join("late-read-cache");
    let manifest = bun::prepare_cache(&seed, &staging.join("m"), &cache)
        .unwrap()
        .unwrap();
    assert_eq!(
        manifest.projects[0].skipped.as_ref().unwrap().check,
        Some(bun::Check::CacheRead)
    );
    assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn host_operational_failures_skip_guest_install_but_security_failures_refuse() {
    let scratch = ScratchDir::new("bun-host-skips");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let checkout = staging.join("m/project");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(
        checkout.join("package.json"),
        r#"{"name":"project","version":"1.0.0"}"#,
    )
    .unwrap();
    let lock = r#"{"lockfileVersion":1,"workspaces":{"":{"dependencies":{"p":"1.0.0"}}},"packages":{"p":["p@1.0.0","",{},"sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ="]}}"#;
    fs::write(checkout.join("bun.lock"), lock).unwrap();
    for (index, kind) in [
        RefusalKind::BunFetchUnavailable,
        RefusalKind::BunCredentialsUnavailable,
    ]
    .into_iter()
    .enumerate()
    {
        prepare_with_fetch(
            &config,
            &staging,
            "/repo",
            std::slice::from_ref(&checkout),
            |_| Err(kind),
        )
        .unwrap();
        let seed = staging.join("bun-seed");
        let mut manifest: Manifest =
            serde_json::from_slice(&fs::read(seed.join("manifest.json")).unwrap()).unwrap();
        let failure = manifest.projects[0].skipped.as_ref().unwrap();
        assert_eq!(failure.kind, kind);
        assert_eq!(failure.package, "p");
        let prepared = bun::prepare_cache(
            &seed,
            &staging.join("m"),
            &scratch.join(format!("cache-{index}")),
        )
        .unwrap()
        .unwrap();
        assert_eq!(prepared.projects[0].skipped.as_ref().unwrap().kind, kind);

        manifest.projects[0].skipped = None;
        fs::write(
            seed.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let prepared = bun::prepare_cache(
            &seed,
            &staging.join("m"),
            &scratch.join(format!("missing-{index}")),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            prepared.projects[0].skipped.as_ref().unwrap().kind,
            RefusalKind::BunCacheMissing
        );
    }
    let error = prepare_with_fetch(
        &config,
        &staging,
        "/repo",
        std::slice::from_ref(&checkout),
        |_| Ok(b"corrupt".to_vec()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("BunIntegrityMismatch"));
    fs::write(
        checkout.join("bun.lock"),
        lock.replace(
            "\"p@1.0.0\",\"\"",
            "\"p@1.0.0\",\"https://unauthorized.test/p.tgz\"",
        ),
    )
    .unwrap();
    let error = prepare_with_fetch(&config, &staging, "/repo", &[checkout], |_| {
        panic!("unauthorized registry was fetched")
    })
    .unwrap_err();
    assert!(error.to_string().contains("BunRegistryUnauthorized"));
}

#[cfg(unix)]
#[test]
fn fake_registry_roundtrip_keeps_credentials_off_the_archive_and_guest_manifest() {
    use base64::Engine;
    use std::{io::Cursor, net::TcpListener, os::unix::fs::PermissionsExt};
    let scratch = ScratchDir::new("bun-fake-registry");
    let mut archives = BTreeMap::new();
    for platform in ["win", "linux"] {
        let mut tar = tar::Builder::new(Vec::new());
        let json = format!(r#"{{"name":"@private/{platform}","version":"1.0.0"}}"#);
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(json.len() as u64);
        header.set_cksum();
        tar.append_data(&mut header, "package/package.json", json.as_bytes())
            .unwrap();
        let path = scratch.join(format!("{platform}.tar"));
        fs::write(&path, tar.into_inner().unwrap()).unwrap();
        let compressed = std::process::Command::new("gzip")
            .args(["-c"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(compressed.status.success());
        archives.insert(platform, compressed.stdout);
    }
    let lock = serde_json::json!({"lockfileVersion": 1, "workspaces": {"": {"optionalDependencies": {"@private/win": "1.0.0", "@private/linux": "1.0.0"}}}, "packages": {
        "@private/win": ["@private/win@1.0.0", "", {"os": "win32", "cpu": "x64"}, format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&archives["win"])))],
        "@private/linux": ["@private/linux@1.0.0", "", {"os": "linux"}, format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&archives["linux"])))],
    }}).to_string();
    let mut config = config(scratch.path());
    let secrets = config.state_dir().join("bun-credentials");
    fs::create_dir_all(&secrets).unwrap();
    fs::set_permissions(&secrets, fs::Permissions::from_mode(0o700)).unwrap();
    let credential_path = secrets.join("read-packages-token");
    let secret = "host-only-test-bearer-never-in-guest";
    fs::write(&credential_path, secret).unwrap();
    fs::set_permissions(&credential_path, fs::Permissions::from_mode(0o600)).unwrap();
    Arc::make_mut(config.windows.as_mut().unwrap())
        .bun
        .scopes
        .insert(
            "@private".into(),
            Scope {
                registry: "https://npm.example.test/".into(),
                credential_file: Some(credential_path.clone()),
                repositories: vec!["/repo".into()],
            },
        );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..1 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap();
            assert!(request
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {secret}")));
            let platform = if request.starts_with("GET /@private/win/") {
                "win"
            } else {
                "linux"
            };
            let body = &archives[platform];
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
        }
    });
    let staging = scratch.join("staging");
    let checkout = staging.join("m/project");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(checkout.join("package.json"), "{}").unwrap();
    fs::write(checkout.join("bun.lock"), &lock).unwrap();
    prepare_with_fetch(
        &config,
        &staging,
        "/repo",
        std::slice::from_ref(&checkout),
        |target| {
            assert_eq!(target.url.host_str(), Some("npm.example.test"));
            let token = credential(target.credential_file.unwrap()).unwrap();
            let response = crate::http_client_builder()
                .build()
                .unwrap()
                .get(format!("http://{address}{}", target.url.path()))
                .bearer_auth(token)
                .send()
                .unwrap();
            Ok(response.bytes().unwrap().to_vec())
        },
    )
    .unwrap();
    server.join().unwrap();
    super::super::prep::build_tar(&staging).unwrap();
    let archive = fs::read(staging.join("tree.tar")).unwrap();
    assert!(!archive
        .windows(secret.len())
        .any(|part| part == secret.as_bytes()));
    assert!(!archive
        .windows(credential_path.to_string_lossy().len())
        .any(|part| part == credential_path.to_string_lossy().as_bytes()));
    let manifest_bytes = fs::read(staging.join("bun-seed/manifest.json")).unwrap();
    assert!(!manifest_bytes
        .windows(secret.len())
        .any(|part| part == secret.as_bytes()));
    let guest = scratch.join("guest");
    fs::create_dir(&guest).unwrap();
    let seed = guest.join("seed");
    fs::create_dir(&seed).unwrap();
    bun::unpack_seed(&mut Cursor::new(&archive), &seed).unwrap();
    motor_winagent::unpack_tree(
        &mut Cursor::new(&archive),
        &guest.join("source"),
        &guest.join("cargo-home"),
    )
    .unwrap();
    let manifest = bun::prepare_cache(&seed, &guest.join("source"), &guest.join("bun-cache"))
        .unwrap()
        .unwrap();
    assert_eq!(manifest.projects[0].packages.len(), 2);
    let linux = manifest.projects[0]
        .packages
        .iter()
        .find(|p| p.name == "@private/linux")
        .unwrap();
    assert!(
        !seed.join(linux.integrity.blob_path()).exists(),
        "foreign-platform bytes crossed into the guest"
    );
    assert!(guest
        .join("bun-cache/@private/win@1.0.0@@npm.example.test@@@1/package.json")
        .is_file());
    assert!(!guest
        .join("bun-cache/@private/linux@1.0.0@@npm.example.test@@@1")
        .exists());
    for (index, name) in ["NODE_MODULES", "node_moduleſ"].iter().enumerate() {
        let modules = guest.join("source/project").join(name);
        let unverified = modules.join("@private/win");
        fs::create_dir_all(&unverified).unwrap();
        fs::write(
            unverified.join("package.json"),
            r#"{"name":"@private/win","version":"1.0.0"}"#,
        )
        .unwrap();
        assert_eq!(
            bun::prepare_cache(
                &seed,
                &guest.join("source"),
                &guest.join(format!("stale-cache-{index}"))
            )
            .unwrap_err()
            .kind,
            RefusalKind::BunProjectionInvalid
        );
        fs::remove_dir_all(modules).unwrap();
    }
    let win = manifest.projects[0]
        .packages
        .iter()
        .find(|p| p.name == "@private/win")
        .unwrap();
    fs::write(seed.join(win.integrity.blob_path()), b"changed in transit").unwrap();
    let refusal =
        bun::prepare_cache(&seed, &guest.join("source"), &guest.join("corrupt-cache")).unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::BunIntegrityMismatch);
    assert_eq!(refusal.package, "@private/win");
    assert_eq!(&*refusal.registry_origin, "https://npm.example.test");
    let warm = scratch.join("warm");
    let warm_checkout = warm.join("m/project");
    fs::create_dir_all(&warm_checkout).unwrap();
    fs::write(warm_checkout.join("package.json"), "{}").unwrap();
    fs::write(warm_checkout.join("bun.lock"), lock).unwrap();
    prepare_with_fetch(&config, &warm, "/repo", &[warm_checkout], |_| {
        panic!("verified warm cache must not fetch")
    })
    .unwrap();
}

/// Copy the reduced workspace whose member carries its own lockfile, laid out
/// as one job checkout.
#[cfg(unix)]
fn stage_workspace(staging: &Path) -> PathBuf {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("test-fixtures/javascript/bunworkspace");
    for relative in [
        "package.json",
        "bun.lock",
        "vendor/rootdep/package.json",
        "vendor/rootdep/index.js",
        "packages/member/package.json",
        "packages/member/bun.lock",
        "packages/member/vendor/memberdep/package.json",
        "packages/member/vendor/memberdep/index.js",
    ] {
        let destination = staging.join("m/repo").join(relative);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::copy(fixture.join(relative), destination).unwrap();
    }
    staging.join("m/repo")
}

#[cfg(unix)]
#[test]
fn preexisting_modules_in_install_roots_and_local_targets_name_the_path() {
    let scratch = ScratchDir::new("bun-protected-modules");
    let config = config(scratch.path());
    for (i, relative) in [
        "node_modules",
        "packages/member/NoDe_MoDuLeS",
        "packages/member/vendor/memberdep/tests/fixtures/node_modules",
    ]
    .into_iter()
    .enumerate()
    {
        let staging = scratch.join(format!("staging-{i}"));
        let checkout = stage_workspace(&staging);
        let modules = checkout.join(relative);
        fs::create_dir_all(&modules).unwrap();
        fs::write(modules.join("tracked.js"), "tracked source").unwrap();
        prepare_with_fetch(&config, &staging, "/repo", &[checkout], |_| {
            panic!("file: and workspace: dependencies need no registry")
        })
        .unwrap();
        let cache = staging.join("cache");
        let refusal =
            bun::prepare_cache(&staging.join("bun-seed"), &staging.join("m"), &cache).unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::BunProjectionInvalid);
        assert_eq!(refusal.check, Some(bun::Check::Projection));
        assert_eq!(
            &*refusal.detail,
            format!("pre-existing node_modules at {relative}")
        );
        refusal.validate().unwrap();
        assert!(!cache.exists());
        assert!(modules.join("tracked.js").exists());
    }
}

/// Bun invoked in a workspace member reads the root lockfile, not the member's
/// stale standalone lockfile. The isolated linker can link member dependencies
/// into the enclosing store, so the whole workspace must be verified
/// against that enclosing directory, not against the member alone.
#[cfg(unix)]
#[test]
fn workspace_member_lockfile_is_left_to_the_enclosing_install() {
    let scratch = ScratchDir::new("bun-workspace-member");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let checkout = stage_workspace(&staging);
    prepare_with_fetch(
        &config,
        &staging,
        "/repo",
        std::slice::from_ref(&checkout),
        |_| panic!("file: and workspace: dependencies need no registry"),
    )
    .unwrap();
    let cache = scratch.join("cache");
    let prepared = bun::prepare_cache(&staging.join("bun-seed"), &staging.join("m"), &cache)
        .unwrap()
        .unwrap();
    let member = checkout.join("packages/member");
    let member_lock = fs::read(member.join("bun.lock")).unwrap();
    let install = |directory: &Path| {
        let output = std::process::Command::new("bun")
            .args([
                "install",
                "--offline",
                "--frozen-lockfile",
                "--ignore-scripts",
                "--backend=copyfile",
            ])
            .env("BUN_INSTALL_CACHE_DIR", &cache)
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // Start in the member with no installed tree. Its standalone lock lacks
    // rootdep, yet Bun installs rootdep and writes the enclosing .bun store.
    install(&member);
    assert_eq!(fs::read(member.join("bun.lock")).unwrap(), member_lock);
    assert!(member.join("node_modules/rootdep/package.json").is_file());
    let stored = checkout.join(
        "node_modules/.bun/memberdep@file+packages+member+vendor+memberdep/node_modules/memberdep",
    );
    assert!(stored.join("package.json").is_file());
    for project in &prepared.projects {
        assert!(project.skipped.is_none(), "{:?}", project.skipped);
        let directory = staging.join(&project.path);
        install(&directory);
        // Bun may copy these local fixture dependencies. Represent its
        // Windows directory-link topology with a Unix symlink so Linux exercises
        // the guest's canonical containment check on the same link shape.
        let linked = member.join("node_modules/memberdep");
        if fs::symlink_metadata(&linked)
            .unwrap()
            .file_type()
            .is_symlink()
        {
            fs::remove_file(&linked).unwrap();
        } else {
            fs::remove_dir_all(&linked).unwrap();
        }
        std::os::unix::fs::symlink(&stored, &linked).unwrap();
        assert!(fs::symlink_metadata(&linked)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(linked
            .canonicalize()
            .unwrap()
            .starts_with(checkout.canonicalize().unwrap()));
        assert!(!linked
            .canonicalize()
            .unwrap()
            .starts_with(member.canonicalize().unwrap()));
        bun::verify_installed(project, &directory).unwrap();
    }
    let paths: Vec<_> = prepared.projects.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(paths, ["m/repo"]);
}

/// Both root and member modules must stay in the checkout. Checking containers
/// before enumerating them also catches empty scope and isolated-store escapes.
#[cfg(unix)]
#[test]
fn installed_tree_leaving_the_checkout_is_refused_with_the_offending_path() {
    let scratch = ScratchDir::new("bun-workspace-escape");
    let outside = scratch.join("outside");
    fs::create_dir_all(&outside).unwrap();
    for (index, relative) in [
        "node_modules/escaped",
        "packages/member/node_modules/escaped",
        "node_modules/@empty",
        "node_modules/.bun/escaped",
        "node_modules/.bun/node_modules/escaped",
        "node_modules",
    ]
    .iter()
    .enumerate()
    {
        let checkout = stage_workspace(&scratch.join(format!("staging-{index}")));
        let link = checkout.join(relative);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let project = Project {
            path: "m/repo".into(),
            name: String::new(),
            version: String::new(),
            lock_sha256: String::new(),
            manifest_sha256: String::new(),
            packages: Vec::new(),
            skipped: None,
        };
        let refusal = bun::verify_installed(&project, &checkout).unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::BunProjectionInvalid);
        assert_eq!(refusal.project, "m/repo");
        assert_eq!(refusal.check, Some(bun::Check::Projection));
        assert_eq!(
            &*refusal.detail,
            format!("Projection: installed tree leaves the checkout at {relative}")
        );
        assert!(refusal.to_string().contains(&*refusal.detail));
        assert!(!refusal.detail.contains(&*scratch.path().to_string_lossy()));
    }
}

/// Resolved lockfile keys support Bun's full glob grammar without a second
/// matcher. Root discovery stops at an intervening workspace declaration, not
/// at a standalone lockfile, and only named members are covered.
#[cfg(unix)]
#[test]
fn workspace_ownership_uses_resolved_keys_and_the_nearest_workspace_manifest() {
    let scratch = ScratchDir::new("bun-workspace-ownership");
    let staging = scratch.join("staging");
    let checkout = stage_workspace(&staging);
    let root_lock = checkout.join("bun.lock");
    let mut lock = bun::text_json(&fs::read_to_string(&root_lock).unwrap()).unwrap();
    for (path, name) in [
        ("packages/member/nested", "nested"),
        ("apps/blocked", "blocked"),
        ("packages/unnamed", "unnamed"),
    ] {
        lock["workspaces"][path] = serde_json::json!({"name": name});
    }
    fs::write(&root_lock, serde_json::to_vec(&lock).unwrap()).unwrap();
    fs::write(
        checkout.join("package.json"),
        r#"{"name":"root","workspaces":{"packages":["./packages/{member,unnamed}/**","apps/*"]}}"#,
    )
    .unwrap();
    for (path, manifest) in [
        ("packages/member/nested", r#"{"name":"nested"}"#),
        ("apps/blocked", r#"{"name":"blocked"}"#),
        ("packages/unnamed", "{}"),
        ("packages/unlisted", r#"{"name":"unlisted"}"#),
    ] {
        let directory = checkout.join(path);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("package.json"), manifest).unwrap();
        fs::write(
            directory.join("bun.lock"),
            r#"{"lockfileVersion":1,"workspaces":{"":{}},"packages":{}}"#,
        )
        .unwrap();
    }
    fs::write(
        checkout.join("apps/package.json"),
        r#"{"name":"apps","workspaces":[]}"#,
    )
    .unwrap();
    let budget =
        bun::ExpansionBudget::new(1_000_000, 1000, Instant::now() + Duration::from_secs(60));
    let projects = bun::source_projects(&staging.join("m"), &budget).unwrap();
    assert_eq!(
        projects["m/repo/packages/member"].as_deref(),
        Some("m/repo")
    );
    assert_eq!(
        projects["m/repo/packages/member/nested"].as_deref(),
        Some("m/repo")
    );
    for independent in [
        "m/repo",
        "m/repo/apps/blocked",
        "m/repo/packages/unnamed",
        "m/repo/packages/unlisted",
    ] {
        assert_eq!(projects[independent], None, "{independent}");
    }
}

/// A member's unused standalone lockfile must not be parsed while staging
/// dependencies, validating the guest cache, or reporting a skipped install.
#[cfg(unix)]
#[test]
fn unused_workspace_member_lockfile_is_not_parsed_in_any_preparation_path() {
    let scratch = ScratchDir::new("bun-unused-member-lock");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let checkout = stage_workspace(&staging);
    fs::write(checkout.join("packages/member/bun.lock"), "not a lockfile").unwrap();
    prepare_with_fetch(&config, &staging, "/repo", &[checkout], |_| panic!()).unwrap();
    let manifest = bun::prepare_cache(
        &staging.join("bun-seed"),
        &staging.join("m"),
        &scratch.join("cache"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(manifest.projects.len(), 1);
    let warnings = bun::skip_unprepared(
        &staging.join("m"),
        bun::refuse(RefusalKind::BunCacheMissing, "", "", ""),
    )
    .unwrap();
    assert_eq!(warnings.len(), 2);
    assert!(warnings.iter().any(|warning| warning == "bun.lock unused at repo/packages/member/bun.lock: inside workspace member of repo; Bun installs it from there\n"));
}

/// Projects that no `bun.lock` can install neither refuse the job on the host
/// nor in the guest, which looks for lockfiles itself.
#[cfg(unix)]
#[test]
fn projects_without_a_usable_bun_lock_warn_and_the_rest_still_installs() {
    let scratch = ScratchDir::new("bun-unusable-projects");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let project = stage_workspace(&staging);
    for (path, text) in [
        ("m/tools/package.json", "{}"),
        ("m/tools/tests/orphan/bun.lock", "not a lockfile"),
        ("m/tools/tests/binary/bun.lockb", "binary"),
        ("m/tools/tests/binary/package.json", "{}"),
        // A disk that ignores case, as Windows and the Mac have, would also
        // open this manifest as `package.json`.
        ("m/tools/tests/spelling/bun.lock", "not a lockfile"),
        ("m/tools/tests/spelling/Package.json", "{}"),
    ] {
        let path = staging.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let mut warnings = String::new();
    prepare_impl(
        &config,
        None,
        &staging,
        "/repo",
        &[project, staging.join("m/tools")],
        &mut warnings,
        |_| panic!("nothing to download"),
    )
    .unwrap();
    let lines: Vec<_> = warnings.lines().collect();
    assert_eq!(lines.len(), 4, "{warnings}");
    for file in [
        "\"package.json\"",
        "\"tests/orphan/bun.lock\"",
        "\"tests/binary/bun.lockb\"",
        "\"tests/spelling/bun.lock\"",
    ] {
        assert!(
            lines.iter().any(|line| line.starts_with(&format!(
                "warning: JavaScript install skipped for \"/tools\" at {file}; "
            ))),
            "{file}: {warnings}"
        );
    }
    let manifest = bun::prepare_cache(
        &staging.join("bun-seed"),
        &staging.join("m"),
        &scratch.join("cache"),
    )
    .unwrap()
    .unwrap();
    let paths: Vec<_> = manifest.projects.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(paths, ["m/repo"]);
}

#[cfg(unix)]
#[test]
fn unreadable_project_manifest_skips_only_that_install() {
    let scratch = ScratchDir::new("bun-unreadable-manifest");
    let config = config(scratch.path());
    let staging = scratch.join("staging");
    let checkout = staging.join("m/repo");
    for (path, text) in [
        ("package.json", "{{template}}"),
        ("web/package.json", "{ not json"),
        (
            "web/bun.lock",
            r#"{"lockfileVersion":1,"workspaces":{"":{}},"packages":{}}"#,
        ),
    ] {
        let path = checkout.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    prepare_with_fetch(&config, &staging, "/repo", &[checkout], |_| panic!()).unwrap();
    let manifest = bun::prepare_cache(
        &staging.join("bun-seed"),
        &staging.join("m"),
        &scratch.join("cache"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(manifest.projects.len(), 1);
    let warning = manifest.projects[0].skipped.as_ref().unwrap().warning();
    assert!(
        warning.starts_with("bun install skipped for m/repo/web: ")
            && warning.contains("package.json is not valid JSON"),
        "{warning}"
    );
}
