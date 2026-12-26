use cortexkit_test_support::ScratchDir;

const EMPTY_LOCK: &str = r#"{"lockfileVersion":1,"workspaces":{"":{}},"packages":{}}"#;
const MEMBER_LOCK: &str =
    r#"{"lockfileVersion":1,"workspaces":{"":{},"workspace":{"name":"member"}},"packages":{}}"#;

#[test]
fn local_fixture_pipe_eof_before_exit_is_not_install_failure() {
    let project = Project {
        path: "m/local".into(),
        name: "runner-bun-fixture".into(),
        version: "1.0.0".into(),
        lock_sha256: String::new(),
        manifest_sha256: String::new(),
        skipped: None,
        packages: read_lock(
            "m/local",
            include_str!("../../../test-fixtures/javascript/bun/bun.lock"),
        )
        .unwrap()
        .into_iter()
        .map(|p| p.package)
        .collect(),
    };
    // Local rows are tracked inputs, not registry identities. This verifier
    // has no registry package to reject and cannot blame runner-bun-fixture
    // itself when a local install succeeds.
    assert!(project.packages.is_empty());
    let scratch = ScratchDir::new("bun-local-eof");
    std::fs::write(
        scratch.join("bun.lock"),
        include_str!("../../../test-fixtures/javascript/bun/bun.lock"),
    )
    .unwrap();
    verify_installed(&project, scratch.path()).unwrap();
    let mut polls = 0;
    let mut pipes = 0;
    wait_install(
        &project,
        || {
            polls += 1;
            Ok((polls == 4).then_some(0))
        },
        |code| {
            assert_eq!(code, 0);
            Ok(())
        },
        || {
            pipes += 1;
            if pipes <= 2 {
                Ok(Some(InstallEvent::PipeClosed))
            } else {
                Err(Check::PipesDisconnected)
            }
        },
        &mut DiagnosticTail::default(),
    )
    .unwrap();
    assert_eq!(pipes, 2);
    assert_eq!(polls, 4);
    #[cfg(unix)]
    {
        for (path, contents) in [
            (
                "package.json",
                include_str!("../../../test-fixtures/javascript/bun/package.json"),
            ),
            (
                "bun.lock",
                include_str!("../../../test-fixtures/javascript/bun/bun.lock"),
            ),
            (
                "vendor/fixture-dep/package.json",
                include_str!(
                    "../../../test-fixtures/javascript/bun/vendor/fixture-dep/package.json"
                ),
            ),
            (
                "vendor/fixture-dep/index.js",
                include_str!("../../../test-fixtures/javascript/bun/vendor/fixture-dep/index.js"),
            ),
            (
                "vendor/fixture-dep/cli.js",
                include_str!("../../../test-fixtures/javascript/bun/vendor/fixture-dep/cli.js"),
            ),
        ] {
            let path = scratch.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let output = std::process::Command::new("bun")
            .args([
                "install",
                "--offline",
                "--frozen-lockfile",
                "--ignore-scripts",
                "--backend=copyfile",
            ])
            .env("BUN_INSTALL_CACHE_DIR", scratch.join("cache"))
            .current_dir(scratch.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        verify_installed(&project, scratch.path()).unwrap();
        assert!(scratch
            .join("node_modules/fixture-dep/package.json")
            .is_file());
        assert!(!scratch.join("lifecycle-ran").exists());
    }
}

#[test]
fn install_failures_name_exit_pipe_and_deadline_checks() {
    let project = Project {
        path: "m/probe".into(),
        name: "windows-bun-probe".into(),
        version: String::new(),
        lock_sha256: String::new(),
        manifest_sha256: String::new(),
        packages: Vec::new(),
        skipped: None,
    };
    for check in [Check::InstallDeadline, Check::Cancelled, Check::ExitPoll] {
        let refusal = wait_install(
            &project,
            || Err(check),
            |_| panic!(),
            || panic!(),
            &mut DiagnosticTail::default(),
        )
        .unwrap_err();
        assert_eq!(refusal.check, Some(check));
        assert!(refusal.detail.contains(&format!("{check:?}")));
        assert!(refusal.detail.contains("at ."));
        assert!(!refusal.warning().contains("windows-bun-probe@"));
    }
    let mut tail = DiagnosticTail::default();
    let mut events = [
        InstallEvent::Stderr(b"error: --offline: gopd is not in the cache".to_vec()),
        InstallEvent::PipeClosed,
        InstallEvent::PipeClosed,
    ]
    .into_iter();
    let refusal = wait_install(
        &project,
        || Ok(Some(1)),
        |_| Ok(()),
        || Ok(events.next()),
        &mut tail,
    )
    .unwrap_err();
    assert_eq!(refusal.check, Some(Check::NonzeroExit));
    assert!(refusal.warning().contains("NonzeroExit failed at ."));
    assert!(tail.line().contains("gopd"));
    let refusal = wait_install(
        &project,
        || Ok(None),
        |_| panic!(),
        || Err(Check::PipesDisconnected),
        &mut tail,
    )
    .unwrap_err();
    assert_eq!(refusal.check, Some(Check::PipesDisconnected));
    assert!(refusal.detail.contains("PipesDisconnected failed at ."));
}

#[test]
fn refusal_diagnostics_are_bounded_and_validated() {
    let mut refusal = refuse(RefusalKind::BunCacheMissing, "m/probe", "gopd", "1.2.0")
        .detail("CacheRead failed at node_modules/gopd")
        .missing_packages((0..8).map(|i| MissingPackage {
            name: format!("p{i}"),
            version: "1.0.0".into(),
        }));
    assert_eq!(refusal.missing.len(), 5);
    refusal.validate().unwrap();
    let encoded = serde_json::to_vec(&refusal).unwrap();
    assert_eq!(
        serde_json::from_slice::<Refusal>(&encoded).unwrap(),
        refusal
    );
    refusal.missing[0].name = "bad\nname".into();
    assert!(refusal.validate().is_err());
    refusal.missing = Box::default();
    refusal.detail = "unsafe\npath".into();
    assert!(refusal.validate().is_err());
    refusal.detail = Box::default();
    refusal.check = None;
    let encoded = serde_json::to_value(&refusal).unwrap();
    assert!(encoded.get("missing").is_none());
    assert!(encoded.get("check").is_none());
    assert!(encoded.get("detail").is_none());
    assert!(encoded.get("version").is_some());
    assert!(encoded.get("registry_origin").is_some());
    assert!(serde_json::from_value::<Refusal>(encoded).is_ok());
}
use motor_winagent::bun::*;
use std::collections::BTreeMap;
use std::io::Write;

#[test]
fn parses_real_locks_without_host_platform_filtering() {
    let rows = read_lock(
        "m/project",
        include_str!("../../../../../script/runner/network-fixture/bun.lock"),
    )
    .unwrap();
    assert_eq!(rows.len(), 413);
    assert!(rows
        .iter()
        .any(|p| p.package.name == "@esbuild/linux-loong64" && !p.package.windows));
    assert!(rows
        .iter()
        .any(|p| p.package.name == "@esbuild/win32-x64" && p.package.windows));
    assert!(read_lock(
        "m/project",
        include_str!("../../../test-fixtures/javascript/bun/bun.lock")
    )
    .unwrap()
    .is_empty());
}

#[test]
fn workspace_optional_closure_uses_the_workspace_placement_not_only_the_root() {
    let sri = "sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=";
    let lock = serde_json::json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {"optionalDependencies": {"native": "1.0.0"}},
            "packages/plugin": {"name": "@app/plugin", "optionalDependencies": {"native": "2.0.0"}}
        },
        "packages": {
            "@app/plugin": ["@app/plugin@workspace:packages/plugin"],
            "native": ["native@1.0.0", "", {"os": "win32", "cpu": "x64"}, sri],
            "@app/plugin/native": ["native@2.0.0", "", {"os": "win32", "cpu": "x64"}, sri]
        }
    })
    .to_string();
    let packages = read_lock("m/project", &lock).unwrap();
    assert_eq!(packages.len(), 2);
    assert!(packages.iter().all(|row| row.package.windows));
}

/// A dependency of a scoped package resolves one level up at the root, not
/// inside the scope: `@npmcli/run-script` -> `node-gyp` is the top-level
/// `node-gyp`, not the unrelated `@npmcli/node-gyp` (a large real bun.lock
/// lost node-gyp and its dependencies this way). Nested placements under a
/// scoped parent climb past both of its segments too.
#[test]
fn scoped_parents_climb_whole_package_names() {
    let sri = "sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=";
    let lock = serde_json::json!({
        "lockfileVersion": 1,
        "workspaces": {"": {"dependencies": {"@npmcli/run-script": "10.0.4", "a": "1.0.0"}}},
        "packages": {
            "@npmcli/run-script": ["@npmcli/run-script@10.0.4", "", {"dependencies": {"@npmcli/node-gyp": "5.0.0", "node-gyp": "12.4.0"}}, sri],
            "@npmcli/node-gyp": ["@npmcli/node-gyp@5.0.0", "", {}, sri],
            "node-gyp": ["node-gyp@12.4.0", "", {"dependencies": {"env-paths": "2.2.1"}}, sri],
            "env-paths": ["env-paths@2.2.1", "", {}, sri],
            "a": ["a@1.0.0", "", {"dependencies": {"@s/b": "1.0.0"}}, sri],
            "a/@s/b": ["@s/b@1.0.0", "", {"dependencies": {"c": "1.0.0"}}, sri],
            "a/c": ["c@1.0.0", "", {}, sri]
        }
    })
    .to_string();
    let packages = read_lock("m/project", &lock).unwrap();
    let windows = |placement: &str| {
        packages
            .iter()
            .find(|row| row.package.placement == placement)
            .unwrap()
            .package
            .windows
    };
    for placement in [
        "@npmcli/run-script",
        "@npmcli/node-gyp",
        "node-gyp",
        "env-paths",
        "a",
        "a/@s/b",
        "a/c",
    ] {
        assert!(windows(placement), "{placement} must be reachable");
    }
}

/// Operator check against a real bun.lock: every package named in
/// `MOTOR_BUN_EXPECT` (comma-separated) is staged for Windows.
#[test]
#[ignore = "needs MOTOR_BUN_LOCK and MOTOR_BUN_EXPECT"]
fn real_bun_lock_stages_expected_packages_for_windows() {
    let lock = std::fs::read_to_string(std::env::var("MOTOR_BUN_LOCK").unwrap()).unwrap();
    let packages = read_lock("m/project", &lock).unwrap();
    let missing: Vec<String> = std::env::var("MOTOR_BUN_EXPECT")
        .unwrap()
        .split(',')
        .filter(|name| {
            !packages
                .iter()
                .any(|row| row.package.name == *name && row.package.windows)
        })
        .map(str::to_owned)
        .collect();
    assert!(missing.is_empty(), "not staged for Windows: {missing:?}");
}

pub(super) fn package() -> Package {
    Package {
        placement: "@private/win".into(),
        name: "@private/win".into(),
        version: "1.0.0".into(),
        integrity: Integrity::parse("sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=").unwrap(),
        windows: true,
        bins: Vec::new(),
        bin_dir: None,
    }
}

#[test]
fn refuses_missing_integrity_and_remote_nonregistry_sources() {
    for (resolution, tail, kind) in [
        ("p@1.0.0", ",\"\",{}", RefusalKind::BunIntegrityMissing),
        (
            "p@git+https://example.org/p",
            "",
            RefusalKind::BunSourceUnsupported,
        ),
        (
            "p@https://example.org/p.tgz",
            ",{}",
            RefusalKind::BunSourceUnsupported,
        ),
        (
            "p@1.0.0",
            ",\"\",{},\"sha1-fake\"",
            RefusalKind::BunIntegrityMissing,
        ),
    ] {
        let lock = format!(
            "{{\"lockfileVersion\":1,\"packages\":{{\"alias\":[\"{resolution}\"{tail}]}}}}"
        );
        assert_eq!(read_lock("m/p", &lock).unwrap_err().kind, kind);
    }
    assert!(read_lock("m/p", "{\"lockfileVersion\":1,\"packages\":[],}").is_err());
    assert!(read_lock("m/p", "{\"lockfileVersion\":3,\"packages\":{},}").is_err());
    assert!(text_json(r#"{"packages":{"alias":[],"alias":[]}}"#).is_err());
    let json = text_json(r#"{"x":"a,}b\\\"", "y":[1,],}"#).unwrap();
    assert_eq!(json["y"][0], 1);
}

#[test]
fn integrity_rejects_corrupt_compressed_bytes() {
    let integrity = package().integrity;
    assert!(integrity.verify(b"hello"));
    assert!(!integrity.verify(b"tampered"));
    let sha512 = Integrity { algorithm: "sha512".into(), hex: "9b71d224bd62f3785d96d46ad3ea3d73319bfbc2890caadae2dff72519673ca72323c3d99ba5c11d7c7acc6e14b8c5da0c4663475c2e5c3adef46f73bcdec043".into() };
    assert!(sha512.verify(b"hello"));
    assert!(!sha512.verify(b"tampered"));
    assert!(Integrity::parse("sha512-AA==").is_none());
    assert!(Integrity::parse("sha256-../outside").is_none());
}

fn gzip_tar(entries: &[(&str, tar::EntryType)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, kind) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(*kind);
        header.set_mode(0o777);
        let bytes = if kind.is_file() {
            b"{}".as_slice()
        } else {
            b"".as_slice()
        };
        header.set_size(bytes.len() as u64);
        // Raw path bytes permit traversal fixtures that tar's safe builder rejects.
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        if kind.is_symlink() || kind.is_hard_link() {
            header.set_link_name("package.json").unwrap();
        }
        header.set_cksum();
        builder.append(&header, bytes).unwrap();
    }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(&builder.into_inner().unwrap()).unwrap();
    gzip.finish().unwrap()
}

#[cfg(unix)]
const LOCAL_PACKAGE: &str = "@cortexkit/fixture-archive";
#[cfg(unix)]
const LOCAL_PATH: &str = "inputs/fixture-archive-0.61.0.tgz";
#[cfg(unix)]
const LOCAL_BIN: &[u8] = b"#!/usr/bin/env bun\nconsole.log('from the checked-in archive');\n";

#[cfg(unix)]
fn local_archive() -> (Vec<u8>, String) {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use sha2::{Digest, Sha512};

    let metadata = serde_json::json!({
        "name": LOCAL_PACKAGE,
        "version": "0.61.0",
        "bin": {"fixture-archive": "cli.js"},
        "scripts": {"postinstall": "bun -e \"await Bun.write('lifecycle-ran', 'bad')\""}
    });
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    for (name, bytes) in [
        ("package/package.json", metadata.to_string().into_bytes()),
        ("package/cli.js", LOCAL_BIN.to_vec()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(bytes.len() as u64);
        tar.append_data(&mut header, name, bytes.as_slice())
            .unwrap();
    }
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    let sri = format!("sha512-{}", STANDARD.encode(Sha512::digest(&bytes)));
    (bytes, sri)
}

#[cfg(unix)]
struct LocalArchiveFixture {
    staging: std::path::PathBuf,
    checkout: std::path::PathBuf,
    project: std::path::PathBuf,
}

#[cfg(unix)]
impl LocalArchiveFixture {
    fn stage(
        root: &std::path::Path,
        archive: &[u8],
        path: &str,
        sri: Option<&str>,
        tracked: bool,
    ) -> Self {
        use std::fs;

        let staging = root.join("staging");
        let checkout = staging.join("m/repo");
        let project = checkout.join("tools/common-auth-build");
        let dependencies = serde_json::json!({LOCAL_PACKAGE: format!("file:{path}")});
        let manifest = serde_json::json!({
            "name": "fixture-project", "dependencies": dependencies,
            "trustedDependencies": [LOCAL_PACKAGE],
        });
        let mut row = vec![
            serde_json::json!(format!("{LOCAL_PACKAGE}@{path}")),
            serde_json::json!({"bin": {"fixture-archive": "cli.js"}}),
        ];
        row.extend(sri.map(serde_json::Value::from));
        let lock = serde_json::json!({
            "lockfileVersion": 2, "configVersion": 1,
            "workspaces": {"": {"name": "fixture-project", "dependencies": dependencies}},
            "trustedDependencies": [LOCAL_PACKAGE],
            "packages": {LOCAL_PACKAGE: row},
        });
        fs::create_dir_all(project.join("inputs")).unwrap();
        fs::write(project.join("package.json"), manifest.to_string()).unwrap();
        fs::write(project.join("bun.lock"), lock.to_string()).unwrap();
        let archive_path = project.join(path);
        fs::create_dir_all(archive_path.parent().unwrap()).unwrap();
        fs::write(&archive_path, archive).unwrap();
        let files = if tracked {
            vec![fs::canonicalize(archive_path)
                .unwrap()
                .strip_prefix(fs::canonicalize(&staging).unwrap())
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()]
        } else {
            Vec::new()
        };
        fs::write(
            staging.join("source-regular.json"),
            serde_json::to_vec(&files).unwrap(),
        )
        .unwrap();
        Self {
            staging,
            checkout,
            project,
        }
    }

    fn prepare(&self, root: &std::path::Path) -> std::io::Result<()> {
        super::prepare_with_fetch(
            &super::tests::config(root),
            &self.staging,
            "/repo",
            std::slice::from_ref(&self.checkout),
            |_| panic!("a tracked tarball must never contact a registry"),
        )?;
        Ok(())
    }
}

#[cfg(unix)]
#[test]
fn tracked_local_tarball_installs_from_verified_bun_cache_without_scripts() {
    use std::{fs, process::Command};

    let scratch = ScratchDir::new("bun-tracked-tarball");
    let (archive, sri) = local_archive();
    let fixture =
        LocalArchiveFixture::stage(scratch.path(), &archive, LOCAL_PATH, Some(&sri), true);
    fixture.prepare(scratch.path()).unwrap();
    let seed = fixture.staging.join("bun-seed");
    assert!(
        !seed.join("blobs").exists(),
        "archives already in the checkout need no seed copy"
    );
    let cache = scratch.join("cache");
    let manifest = prepare_cache(&seed, &fixture.staging.join("m"), &cache)
        .unwrap()
        .unwrap();
    let project = &manifest.projects[0];
    assert!(project.skipped.is_none());
    assert_eq!(project.packages[0].version, "0.61.0");

    let bun_version = Command::new("bun").arg("--version").output().unwrap();
    assert!(bun_version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&bun_version.stdout).trim(),
        BUN_VERSION
    );
    // Without the input archive, Bun can only succeed if it finds the cache
    // entry under the key its own installer derives from the lockfile.
    fs::remove_file(fixture.project.join(LOCAL_PATH)).unwrap();
    let output = Command::new("bun")
        .args([
            "install",
            "--offline",
            "--frozen-lockfile",
            "--ignore-scripts",
            "--backend=copyfile",
        ])
        .env("BUN_INSTALL_CACHE_DIR", &cache)
        .current_dir(&fixture.project)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(finish_install(project, &fixture.project, Ok(()))
        .unwrap()
        .is_none());
    let installed = fixture.project.join("node_modules").join(LOCAL_PACKAGE);
    assert_eq!(fs::read(installed.join("cli.js")).unwrap(), LOCAL_BIN);
    assert!(fixture
        .project
        .join("node_modules/.bin/fixture-archive")
        .is_file());
    assert!(!installed.join("lifecycle-ran").exists());
    assert!(!fixture.project.join("lifecycle-ran").exists());
    fs::write(
        installed.join("package.json"),
        serde_json::json!({"name": LOCAL_PACKAGE, "version": "0.0.0"}).to_string(),
    )
    .unwrap();
    assert_eq!(
        verify_installed(project, &fixture.project)
            .unwrap_err()
            .check,
        Some(Check::InstalledPackage)
    );
}

#[cfg(unix)]
#[test]
fn host_refuses_untracked_escaping_missing_integrity_and_corrupt_local_tarballs() {
    let (archive, sri) = local_archive();
    for (label, path, integrity, tracked, kind) in [
        (
            "escape",
            "../common-auth-build/inputs/escape.tgz",
            Some(sri.as_str()),
            true,
            RefusalKind::BunSourceUnsupported,
        ),
        (
            "untracked",
            LOCAL_PATH,
            Some(sri.as_str()),
            false,
            RefusalKind::BunSourceUnsupported,
        ),
        (
            "missing",
            LOCAL_PATH,
            None,
            true,
            RefusalKind::BunIntegrityMissing,
        ),
        (
            "tampered",
            LOCAL_PATH,
            Some(sri.as_str()),
            true,
            RefusalKind::BunIntegrityMismatch,
        ),
        (
            "directory",
            LOCAL_PATH,
            Some(sri.as_str()),
            true,
            RefusalKind::BunSourceUnsupported,
        ),
    ] {
        let scratch = ScratchDir::new(label);
        let fixture =
            LocalArchiveFixture::stage(scratch.path(), &archive, path, integrity, tracked);
        if label == "tampered" {
            std::fs::write(fixture.project.join(path), b"wrong archive").unwrap();
        } else if label == "directory" {
            std::fs::remove_file(fixture.project.join(path)).unwrap();
            std::fs::create_dir(fixture.project.join(path)).unwrap();
        }
        let error = fixture.prepare(scratch.path()).unwrap_err();
        let refusal = error.get_ref().unwrap().downcast_ref::<Refusal>().unwrap();
        assert_eq!(refusal.kind, kind, "{label}: {refusal}");
        assert_eq!(refusal.package, LOCAL_PACKAGE);
        assert!(!fixture.staging.join("bun-seed").exists(), "{label}");
    }
}

#[cfg(unix)]
#[test]
fn guest_rechecks_local_tarball_integrity_before_expansion() {
    let scratch = ScratchDir::new("bun-tampered-tarball");
    let (archive, sri) = local_archive();
    let fixture =
        LocalArchiveFixture::stage(scratch.path(), &archive, LOCAL_PATH, Some(&sri), true);
    fixture.prepare(scratch.path()).unwrap();
    std::fs::write(fixture.project.join(LOCAL_PATH), b"not the locked archive").unwrap();
    let cache = scratch.join("cache");
    let refusal = prepare_cache(
        &fixture.staging.join("bun-seed"),
        &fixture.staging.join("m"),
        &cache,
    )
    .unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::BunIntegrityMismatch);
    assert_eq!(refusal.package, LOCAL_PACKAGE);
    assert!(!cache.exists());
}

#[test]
fn expansion_refuses_traversal_links_reserved_names_and_case_collisions() {
    let scratch = ScratchDir::new("bun-expansion-hostile");
    for (i, entries) in [
        vec![
            ("package/package.json", tar::EntryType::Regular),
            ("package/../escape", tar::EntryType::Regular),
        ],
        vec![
            ("package/package.json", tar::EntryType::Regular),
            ("package/link", tar::EntryType::Symlink),
        ],
        vec![
            ("package/package.json", tar::EntryType::Regular),
            ("package/link", tar::EntryType::Link),
        ],
        vec![
            ("package/package.json", tar::EntryType::Regular),
            ("package/A/x", tar::EntryType::Regular),
            ("package/a/y", tar::EntryType::Regular),
        ],
        vec![
            ("package/package.json", tar::EntryType::Regular),
            ("package/NUL.txt", tar::EntryType::Regular),
        ],
        vec![
            ("package/package.json", tar::EntryType::Regular),
            ("package/a", tar::EntryType::Regular),
            ("package/a/x", tar::EntryType::Regular),
        ],
        vec![
            ("package/package.json", tar::EntryType::Regular),
            ("package/C:/escape", tar::EntryType::Regular),
        ],
    ]
    .iter()
    .enumerate()
    {
        let dest = scratch.join(format!("bad-{i}"));
        assert!(expand_tarball(&gzip_tar(entries), &dest).is_err());
        assert!(!dest.exists(), "preflight wrote files for {entries:?}");
    }
    let dest = scratch.join("good");
    expand_tarball(
        &gzip_tar(&[
            ("arbitrary-prefix/", tar::EntryType::Directory),
            ("arbitrary-prefix/package.json", tar::EntryType::Regular),
        ]),
        &dest,
    )
    .unwrap();
    assert_eq!(std::fs::read(dest.join("package.json")).unwrap(), b"{}");
}

#[test]
fn missing_optional_windows_package_and_bin_are_named_refusals() {
    let scratch = ScratchDir::new("bun-missing-optional");
    std::fs::write(scratch.join("bun.lock"), EMPTY_LOCK).unwrap();
    let project = Project {
        path: "m/project".into(),
        lock_sha256: String::new(),
        manifest_sha256: String::new(),
        name: "root".into(),
        version: "1.0.0".into(),
        packages: vec![package()],
        skipped: None,
    };
    let refusal = verify_installed(&project, scratch.path()).unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::BunOfflineInstallFailed);
    assert_eq!(refusal.package, "@private/win");
    assert_eq!(&*refusal.version, "1.0.0");
    assert_eq!(refusal.check, Some(Check::InstalledPackage));
    assert!(refusal.detail.contains("at node_modules"));
    let installed = scratch.join("node_modules/@private/win");
    std::fs::create_dir_all(&installed).unwrap();
    std::fs::write(
        installed.join("package.json"),
        r#"{"name":"@private/win","version":"1.0.0","bin":{"tool":"tool.exe"}}"#,
    )
    .unwrap();
    let refusal = verify_installed(&project, scratch.path()).unwrap_err();
    assert_eq!(refusal.package, "@private/win");
    assert_eq!(refusal.check, Some(Check::InstalledBin));
    assert!(refusal
        .detail
        .contains("at node_modules/@private/win/tool.exe"));
    assert!(!refusal.detail.contains(&*scratch.path().to_string_lossy()));
    std::fs::write(installed.join("tool.exe"), b"binary").unwrap();
    verify_installed(&project, scratch.path()).unwrap();
    let mut project = project;
    project.packages[0].bin_dir = Some("tools".into());
    let refusal = verify_installed(&project, scratch.path()).unwrap_err();
    assert_eq!(refusal.check, Some(Check::InstalledBinDirectory));
    assert!(refusal
        .detail
        .contains("at node_modules/@private/win/tools"));
    project.packages[0].bins.push("../escape".into());
    let refusal = verify_installed(&project, scratch.path()).unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::BunProjectionInvalid);
    assert_eq!(refusal.check, Some(Check::Projection));
    assert!(refusal
        .detail
        .contains("at node_modules/@private/win/../escape"));
}

#[test]
fn operational_install_and_verification_failures_skip_and_remove_partial_modules() {
    let scratch = ScratchDir::new("bun-install-skips");
    std::fs::write(scratch.join("bun.lock"), MEMBER_LOCK).unwrap();
    let project = Project {
        path: "m/project".into(),
        lock_sha256: String::new(),
        manifest_sha256: String::new(),
        name: "root".into(),
        version: "1.0.0".into(),
        packages: vec![package()],
        skipped: None,
    };
    let nested = scratch.join("workspace/node_modules/partial");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("unverified"), "partial install").unwrap();
    let failure = refuse(
        RefusalKind::BunOfflineInstallFailed,
        "m/project",
        "root",
        "1.0.0",
    );
    let warning = finish_install(&project, scratch.path(), Err(failure))
        .unwrap()
        .unwrap();
    assert_eq!(
        warning.warning(),
        "bun install skipped for m/project: BunOfflineInstallFailed package=root@1.0.0 check=InstalledTree\n"
    );
    assert!(!scratch.join("workspace/node_modules").exists());

    let modules = scratch.join("node_modules/partial");
    std::fs::create_dir_all(&modules).unwrap();
    let warning = finish_install(&project, scratch.path(), Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(warning.package, "@private/win");
    assert!(!scratch.join("node_modules").exists());

    for kind in [
        RefusalKind::BunLockInvalid,
        RefusalKind::BunSourceUnsupported,
        RefusalKind::BunIntegrityMissing,
        RefusalKind::BunIntegrityMismatch,
        RefusalKind::BunRegistryUnauthorized,
        RefusalKind::BunProjectionInvalid,
    ] {
        assert!(kind.is_security());
        let failure = refuse(kind, "m/project", "root", "1.0.0");
        assert_eq!(
            finish_install(&project, scratch.path(), Err(failure))
                .unwrap_err()
                .kind,
            kind
        );
    }
}

#[test]
fn fixture_package_cannot_satisfy_a_missing_installed_package() {
    let scratch = ScratchDir::new("bun-fixture-not-installed");
    let package = package();
    let project = Project {
        path: "m/project".into(),
        lock_sha256: String::new(),
        manifest_sha256: String::new(),
        name: String::new(),
        version: String::new(),
        packages: vec![package.clone()],
        skipped: None,
    };
    std::fs::write(scratch.join("bun.lock"), EMPTY_LOCK).unwrap();
    let fixture = scratch
        .join("tests/fixtures/repo/node_modules")
        .join(&package.name);
    std::fs::create_dir_all(&fixture).unwrap();
    std::fs::write(
        fixture.join("package.json"),
        serde_json::json!({"name": package.name, "version": package.version}).to_string(),
    )
    .unwrap();
    let refusal = verify_installed(&project, scratch.path()).unwrap_err();
    assert_eq!(refusal.check, Some(Check::InstalledPackage));
    assert_eq!(refusal.package, "@private/win");
}

#[test]
fn failed_install_preserves_fixture_but_removes_install_root_modules() {
    let scratch = ScratchDir::new("bun-failed-install-with-fixture");
    std::fs::write(scratch.join("bun.lock"), MEMBER_LOCK).unwrap();
    let project = Project {
        path: "m/project".into(),
        lock_sha256: String::new(),
        manifest_sha256: String::new(),
        name: String::new(),
        version: String::new(),
        packages: Vec::new(),
        skipped: None,
    };
    let fixture = scratch.join("workspace/tests/fixtures/repo/node_modules/pkg/x.js");
    std::fs::create_dir_all(fixture.parent().unwrap()).unwrap();
    std::fs::write(&fixture, b"fixture source").unwrap();
    for modules in ["node_modules", "workspace/node_modules"] {
        std::fs::create_dir_all(scratch.join(modules).join("partial")).unwrap();
    }
    let failure = refuse(RefusalKind::BunOfflineInstallFailed, &project.path, "", "");
    assert_eq!(
        finish_install(&project, scratch.path(), Err(failure.clone())).unwrap(),
        Some(failure)
    );
    assert!(!scratch.join("node_modules").exists());
    assert!(!scratch.join("workspace/node_modules").exists());
    assert_eq!(std::fs::read(fixture).unwrap(), b"fixture source");
}

#[test]
fn bun_stderr_tail_is_bounded_and_has_no_control_characters() {
    let mut tail = DiagnosticTail::default();
    tail.push(&vec![b'a'; 4096]);
    tail.push(b"\nerror: frozen lockfile\r\n\x1b\x00\t");
    let line = tail.line();
    assert!(line.len() <= 2048);
    assert!(line.contains("error: frozen lockfile"));
    assert!(!line.chars().any(char::is_control));
    assert!(line.starts_with('a'));
    tail.push(&vec![0xff; 4096]);
    assert!(tail.line().len() <= 2048);
}

#[cfg(unix)]
#[test]
fn installed_package_path_escape_is_a_security_refusal() {
    let scratch = ScratchDir::new("bun-installed-escape");
    let directory = scratch.join("project");
    let outside = scratch.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(directory.join("node_modules/@private")).unwrap();
    std::fs::write(directory.join("bun.lock"), EMPTY_LOCK).unwrap();
    std::os::unix::fs::symlink(&outside, directory.join("node_modules/@private/win")).unwrap();
    let project = Project {
        path: "m/project".into(),
        lock_sha256: String::new(),
        manifest_sha256: String::new(),
        name: "root".into(),
        version: "1.0.0".into(),
        packages: vec![package()],
        skipped: None,
    };
    assert_eq!(
        finish_install(&project, &directory, Ok(()))
            .unwrap_err()
            .kind,
        RefusalKind::BunProjectionInvalid
    );
}

#[test]
fn keys_follow_bun_144_registry_and_prerelease_formats() {
    let mut package = package();
    assert_eq!(
        cache_key(&package, &BTreeMap::new()).unwrap(),
        "@private/win@1.0.0@@@1"
    );
    let registries = BTreeMap::from([("@private".into(), "https://registry.npmjs.org/".into())]);
    assert_eq!(
        cache_key(&package, &registries).unwrap(),
        "@private/win@1.0.0@@registry.npmjs.org@@@1"
    );
    package.version = "1.0.0-rc.1+build".into();
    assert_eq!(
        cache_key(&package, &BTreeMap::new()).unwrap(),
        "@private/win@1.0.0-6b6f27d79dec3201+AE29F05561765D46@@@1"
    );
    package.version = "1.0.0rc.1+build".into();
    assert_eq!(
        cache_key(&package, &BTreeMap::new()).unwrap(),
        "@private/win@1.0.0-6b6f27d79dec3201+AE29F05561765D46@@@1"
    );
}

#[test]
fn bun_failure_is_only_legal_before_tree_received_and_version_four_is_named() {
    use motor_winagent::{Command, Frame, Peer, Protocol, State};
    let mut protocol = Protocol::new("nonce").unwrap();
    let error = protocol
        .accept(
            Peer::Agent,
            &Frame::Hello {
                version: 4,
                nonce: "nonce".into(),
            },
        )
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("unsupported agent protocol version 4"));
    let mut protocol = Protocol::new("nonce").unwrap();
    protocol
        .accept(
            Peer::Agent,
            &Frame::Hello {
                version: motor_winagent::PROTOCOL_VERSION,
                nonce: "nonce".into(),
            },
        )
        .unwrap();
    protocol
        .accept(
            Peer::Host,
            &Frame::SyncClock {
                unix_ms: 1_800_000_000_000,
            },
        )
        .unwrap();
    protocol
        .accept(Peer::Agent, &Frame::ClockSynchronized { correction_ms: 0 })
        .unwrap();
    protocol
        .accept(
            Peer::Host,
            &Frame::TreeEnd {
                command: Command {
                    command: "echo should-not-run".into(),
                    cwd: "/project".into(),
                    workspace: "/project".into(),
                    env: BTreeMap::new(),
                    source_commit: "commit".into(),
                },
            },
        )
        .unwrap();
    protocol
        .accept(
            Peer::Agent,
            &Frame::BunPreparationFailed {
                refusal: refuse(
                    RefusalKind::BunOfflineInstallFailed,
                    "m/project",
                    "@private/win",
                    "1.0.0",
                ),
            },
        )
        .unwrap();
    assert_eq!(protocol.state(), State::Failed);
    assert!(protocol.accept(Peer::Host, &Frame::Start {}).is_err());
}

#[test]
fn archive_allows_only_the_versioned_bun_seed_members_and_requires_a_manifest() {
    use std::io::Cursor;
    for name in [
        "another-seed/file",
        "bun-seed/token",
        "bun-seed/blobs/md5/deadbeef",
        "bun-seed/blobs/sha256/../escape",
        "bun-seed/manifest.json",
    ] {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o644);
        header.set_cksum();
        if name.contains("..") {
            assert!(motor_winagent::validate_archive_path(name).is_err());
            continue;
        }
        builder
            .append_data(&mut header, name, b"{}".as_slice())
            .unwrap();
        let archive = builder.into_inner().unwrap();
        if name == "bun-seed/manifest.json" {
            motor_winagent::validate_tree(&mut Cursor::new(archive)).unwrap();
        } else {
            assert!(
                motor_winagent::validate_tree(&mut Cursor::new(archive)).is_err(),
                "accepted {name}"
            );
        }
    }
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(2);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(
            &mut header,
            format!("bun-seed/blobs/sha256/{}", "a".repeat(64)),
            b"{}".as_slice(),
        )
        .unwrap();
    assert!(
        motor_winagent::validate_tree(&mut Cursor::new(builder.into_inner().unwrap())).is_err()
    );
}

/// The guest installs only what the host's list names. A project the host said
/// nothing about is refused, and a lockfile alone is no project: it names
/// nothing to install, so nothing is prepared for it either.
#[test]
fn missing_seed_is_refused_even_when_a_host_omits_the_bun_namespace() {
    let scratch = ScratchDir::new("bun-seed-missing");
    let source = scratch.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("bun.lock"), "{}").unwrap();
    assert!(
        prepare_cache(&scratch.join("seed"), &source, &scratch.join("cache"))
            .unwrap()
            .is_none()
    );
    assert!(!scratch.join("cache").exists());
    std::fs::write(source.join("package.json"), "{}").unwrap();
    assert_eq!(
        prepare_cache(&scratch.join("seed"), &source, &scratch.join("cache"))
            .unwrap_err()
            .kind,
        RefusalKind::BunCacheMissing
    );
}

#[test]
fn cache_preparation_distinguishes_invalid_steps_and_fields() {
    use super::hex_sha256;
    use serde_json::json;
    use std::fs;

    let scratch = ScratchDir::new("bun-cache-preparation-details");
    let source = scratch.join("source");
    let seed = scratch.join("seed");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&seed).unwrap();
    fs::write(source.join("bun.lock"), EMPTY_LOCK).unwrap();
    fs::write(source.join("package.json"), b"{}").unwrap();
    let valid = json!({
        "format": 1,
        "bun_version": BUN_VERSION,
        "registries": {},
        "projects": [{
            "path": "m", "name": "", "version": "3.17.4", "packages": [],
            "lock_sha256": hex_sha256(EMPTY_LOCK.as_bytes()),
            "manifest_sha256": hex_sha256(b"{}"),
        }],
    });
    let manifest = seed.join("manifest.json");
    let cache = scratch.join("cache");
    let check = |expected_check, detail: &str, project| {
        let refusal = prepare_cache(&seed, &source, &cache).unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::BunProjectionInvalid);
        assert_eq!(&*refusal.detail, detail);
        assert_eq!(refusal.check, Some(expected_check));
        assert_eq!(refusal.project, project);
        assert!(refusal.to_string().contains(detail));
        refusal.validate().unwrap();
    };

    fs::create_dir(&manifest).unwrap();
    check(Check::SeedManifest, "read bun-seed/manifest.json", "");
    fs::remove_dir(&manifest).unwrap();
    for (text, step) in [
        (&[0xff][..], "decode bun-seed/manifest.json as UTF-8"),
        (b"{", "parse bun-seed/manifest.json as JSON"),
        (b"{}", "decode bun-seed/manifest.json fields"),
    ] {
        fs::write(&manifest, text).unwrap();
        check(Check::SeedManifest, step, "");
    }
    for (field, value, detail) in [
        (
            "format",
            json!(42),
            "unsupported bun-seed/manifest.json format",
        ),
        (
            "bun_version",
            json!("0.0.0"),
            "unsupported bun-seed/manifest.json bun_version",
        ),
        (
            "projects",
            json!([]),
            "bun-seed/manifest.json projects count outside 1..=1000",
        ),
    ] {
        let mut input = valid.clone();
        input[field] = value;
        fs::write(&manifest, input.to_string()).unwrap();
        check(Check::SeedManifest, detail, "");
    }
    let mut input = valid.clone();
    input["projects"][0]["path"] = json!("m/another-project");
    fs::write(&manifest, input.to_string()).unwrap();
    check(
        Check::SeedManifest,
        "bun-seed/manifest.json projects[].path does not match source lockfiles",
        "",
    );
    for (field, value, detail) in [
        (
            "lock_sha256",
            json!("wrong"),
            "bun.lock digest does not match projects[].lock_sha256",
        ),
        (
            "manifest_sha256",
            json!("wrong"),
            "package.json digest does not match projects[].manifest_sha256",
        ),
        (
            "packages",
            json!([package()]),
            "bun-seed/manifest.json projects[].packages does not match bun.lock",
        ),
        (
            "skipped",
            json!(refuse(RefusalKind::BunProjectionInvalid, "m", "", "")),
            "security refusal in bun-seed/manifest.json projects[].skipped.kind",
        ),
        (
            "skipped",
            json!(refuse(RefusalKind::BunFetchUnavailable, "m/other", "", "")),
            "bun-seed/manifest.json projects[].skipped.project does not match projects[].path",
        ),
    ] {
        let mut input = valid.clone();
        input["projects"][0][field] = value;
        fs::write(&manifest, input.to_string()).unwrap();
        check(Check::Projection, detail, "m");
        assert!(!cache.exists());
    }
    fs::write(&manifest, valid.to_string()).unwrap();
    fs::create_dir(&cache).unwrap();
    check(Check::CachePublish, "create fresh bun-cache directory", "");
    fs::remove_dir(&cache).unwrap();
    fs::create_dir_all(seed.join("blobs/sha256")).unwrap();
    fs::write(seed.join("blobs/sha256/extra"), b"").unwrap();
    check(
        Check::SeedBlobs,
        "blob is not listed in the manifest at bun-seed/blobs/sha256/extra",
        "",
    );
}

/// Missing link targets and failed cleanup need distinct checks and lexical
/// checkout paths, not opaque guest filesystem errors.
#[cfg(unix)]
#[test]
fn post_install_unreadable_tree_and_cleanup_failures_name_their_paths() {
    let scratch = ScratchDir::new("bun-post-install-paths");
    let directory = scratch.join("project");
    let modules = directory.join("node_modules");
    std::fs::create_dir_all(&modules).unwrap();
    std::fs::write(directory.join("bun.lock"), EMPTY_LOCK).unwrap();
    std::os::unix::fs::symlink(scratch.join("missing"), modules.join("broken")).unwrap();
    let project = Project {
        path: "m/project".into(),
        name: String::new(),
        version: String::new(),
        lock_sha256: String::new(),
        manifest_sha256: String::new(),
        packages: Vec::new(),
        skipped: None,
    };
    let refusal = verify_installed(&project, &directory).unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::BunOfflineInstallFailed);
    assert_eq!(refusal.check, Some(Check::InstalledTree));
    assert_eq!(
        &*refusal.detail,
        "InstalledTree: installed tree is unreadable at node_modules/broken"
    );
    let file = scratch.join("not-a-directory");
    std::fs::write(&file, "file").unwrap();
    let refusal = finish_install(
        &project,
        &file,
        Err(refuse(
            RefusalKind::BunOfflineInstallFailed,
            &project.path,
            "",
            "",
        )),
    )
    .unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::BunProjectionInvalid);
    assert_eq!(refusal.check, Some(Check::InstallCleanup));
    assert_eq!(&*refusal.detail, "InstallCleanup failed at .");
}
