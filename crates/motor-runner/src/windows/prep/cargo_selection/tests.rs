use super::*;
use cortexkit_test_support::ScratchDir;

const PACKAGE: &str = "[package]\nname = 'fixture'\nversion = '0.1.0'\n";
const LOCK: &str = "version = 4\n[[package]]\nname = 'fixture'\nversion = '0.1.0'\n";
const MISSING_PATH: &str = "[dependencies]\nmissing = { path = 'untracked' }\n";
const SOURCE_OVERRIDE: &str = "[source.crates-io]\nreplace-with = 'vendored-sources'\n[source.vendored-sources]\ndirectory = 'vendor'\n";
const MISSING_CHECKSUM: &str = "[[package]]\nname = 'rustc-std-workspace-core'\nversion = '1.0.1'\nsource = 'registry+https://github.com/rust-lang/crates.io-index'\n";

struct Fixture {
    scratch: ScratchDir,
    plan: Plan,
    files: BTreeSet<String>,
}

impl Fixture {
    fn new() -> Self {
        let scratch = ScratchDir::new("windows-prep-cargo-selection");
        let plan = Plan {
            staging: scratch.path().join("staging"),
            snapshots: Vec::new(),
            routes: BTreeMap::new(),
            workspace: "/repository".into(),
            caller_cwd: None,
            tree_hash: String::new(),
            cargo: PathBuf::new(),
            rustup: PathBuf::new(),
            toolchain_bin: PathBuf::new(),
            toolchain_source: PathBuf::new(),
        };
        let mut fixture = Self {
            scratch,
            plan,
            files: BTreeSet::new(),
        };
        fixture.write("m/repository/Cargo.toml", "[workspace]\n");
        fixture.write("m/repository/Cargo.lock", LOCK);
        fixture
    }

    fn write(&mut self, name: &str, body: &str) {
        let path = self.plan.staging.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        self.files.insert(name.into());
    }

    fn select(&self, mut skip: impl FnMut(&Path, io::Error)) -> io::Result<Selection> {
        let roots = [
            self.plan.staging.join("m/repository"),
            self.plan.staging.join("m/sibling"),
        ];
        select_with_warning(
            &self.plan,
            &roots,
            &self.files,
            &self.files,
            false,
            |path, error| skip(path.strip_prefix(self.scratch.path()).unwrap(), error),
        )
    }
}

#[test]
fn optional_bad_path_warns_but_cwd_workspace_refuses() {
    check_workspace_tiers(
        "Cargo.toml",
        &format!("[workspace]\n{MISSING_PATH}"),
        "path dependency has no tracked Cargo.toml",
    );
}

#[test]
fn optional_bad_source_config_warns_but_cwd_workspace_refuses() {
    check_workspace_tiers(
        ".cargo/config.toml",
        SOURCE_OVERRIDE,
        "unsupported repository Cargo source configuration",
    );
}

#[test]
fn optional_missing_checksum_warns_but_cwd_workspace_refuses() {
    check_workspace_tiers(
        "Cargo.lock",
        &format!("{LOCK}{MISSING_CHECKSUM}"),
        "registry package rustc-std-workspace-core 1.0.1 has no checksum",
    );
}

#[test]
fn a_physical_root_lockfile_must_be_in_the_tracked_set() {
    let mut f = Fixture::new();
    assert!(f.files.remove("m/repository/Cargo.lock"));
    let error = f
        .select(|_, _| panic!("a root lockfile must not warn and continue"))
        .err()
        .expect("an untracked root lockfile must refuse");
    assert!(
        error
            .to_string()
            .contains("Cargo.lock is not a tracked regular file"),
        "{error}"
    );
}

fn check_workspace_tiers(name: &str, body: &str, reason: &str) {
    let mut f = Fixture::new();
    f.write("m/repository/tool/Cargo.toml", "[workspace]\n");
    f.write("m/repository/tool/Cargo.lock", LOCK);
    f.write(&format!("m/repository/tool/{name}"), body);
    f.write("m/repository/other/Cargo.toml", "[workspace]\n");
    f.write("m/repository/other/Cargo.lock", LOCK);
    f.write("m/sibling/doc-sample/Cargo.toml", PACKAGE);
    f.write(
        "m/sibling/doc-sample/Cargo.lock",
        &format!("{LOCK}{MISSING_CHECKSUM}"),
    );

    let mut skipped = Vec::new();
    let prepared = f
        .select(|path, error| skipped.push((path.to_owned(), error.to_string())))
        .unwrap();
    assert_eq!(
        prepared
            .strict
            .iter()
            .map(|lock| lock.manifest.as_str())
            .collect::<Vec<_>>(),
        ["m/repository/Cargo.toml"]
    );
    assert_eq!(
        prepared
            .optional
            .iter()
            .map(|lock| lock.manifest.as_str())
            .collect::<Vec<_>>(),
        ["m/repository/other/Cargo.toml"]
    );
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert_eq!(
        skipped[0].0,
        Path::new("staging/m/repository/tool/Cargo.lock")
    );
    assert!(skipped[0].1.contains(reason), "{skipped:?}");

    f.plan.caller_cwd = Some("/repository/tool/src".into());
    let error = f
        .select(|_, _| panic!("a strict workspace must not warn and continue"))
        .err()
        .expect("the cwd workspace must refuse")
        .to_string();
    assert!(error.contains(reason), "{error}");
}

#[test]
fn ignores_unrelated_files_but_follows_glob_members_and_transitive_sibling_paths() {
    let mut f = Fixture::new();
    f.write(
        "m/repository/Cargo.toml",
        "[workspace]\nmembers = ['crates/[ab]']\nexclude = ['crates/b']\n",
    );
    f.write(
        "m/repository/crates/a/Cargo.toml",
        &format!("{PACKAGE}[dependencies]\nsibling = {{ path = '../../../sibling' }}\n"),
    );
    f.write(
        "m/repository/crates/b/Cargo.toml",
        &format!("{PACKAGE}{MISSING_PATH}"),
    );
    f.write("m/repository/unrelated/.cargo/config.toml", SOURCE_OVERRIDE);
    f.write(
        "m/sibling/Cargo.toml",
        &format!("{PACKAGE}[build-dependencies]\nhelper = {{ path = 'helper' }}\n"),
    );
    f.write("m/sibling/Cargo.lock", &format!("{LOCK}{MISSING_CHECKSUM}"));
    f.write("m/sibling/helper/Cargo.toml", PACKAGE);

    let selected = f.select(|_, _| panic!("no optional workspace")).unwrap();
    assert_eq!(selected.strict.len(), 1);
    assert!(selected.optional.is_empty());

    f.write(
        "m/sibling/helper/Cargo.toml",
        &format!("{PACKAGE}{MISSING_PATH}"),
    );
    let error = f
        .select(|_, _| panic!("transitive path dependencies are strict"))
        .err()
        .expect("transitive path dependencies must be checked");
    assert!(
        error
            .to_string()
            .contains("path dependency has no tracked Cargo.toml"),
        "{error}"
    );
}

#[test]
fn optional_registry_population_failure_does_not_stage_that_workspace() {
    let mut f = Fixture::new();
    let lock = |name| {
        format!("{LOCK}[[package]]\nname = '{name}'\nversion = '1.0.0'\nsource = 'sparse+https://index.crates.io/'\nchecksum = '{}'\n", "a".repeat(64))
    };
    f.write("m/repository/Cargo.lock", &lock("required"));
    f.write("m/repository/tools/Cargo.toml", "[workspace]\n");
    f.write("m/repository/tools/Cargo.lock", &lock("optional"));
    let selection = f
        .select(|_, _| panic!("both locks pass validation"))
        .unwrap();

    let mut attempts = Vec::new();
    let mut warnings = Vec::new();
    let (packages, accepted) = prepare_packages(
        &selection.strict,
        &selection.optional,
        |packages| {
            attempts.extend(packages.keys().cloned());
            if packages.contains_key("optional") {
                return Err(invalid("archive checksum mismatch"));
            }
            Ok(())
        },
        |manifest, error| warnings.push((manifest.to_owned(), error.to_string())),
    )
    .unwrap();
    assert_eq!(attempts, ["required", "optional"]);
    assert_eq!(packages.keys().collect::<Vec<_>>(), ["required"]);
    assert!(accepted.is_empty());
    assert_eq!(
        warnings,
        [(
            "m/repository/tools/Cargo.toml".into(),
            "archive checksum mismatch".into()
        )]
    );

    let result = prepare_packages(
        &selection.optional,
        &[],
        |_| Err(invalid("archive checksum mismatch")),
        |_, _| panic!("strict failure must refuse"),
    );
    assert_eq!(result.unwrap_err().to_string(), "archive checksum mismatch");
}

#[test]
fn stopped_optional_registry_population_is_not_a_skip() {
    let optional = ["first", "second"].map(|name| Lock {
        manifest: format!("m/repository/{name}/Cargo.toml"),
        packages: vec![RegistryPackage {
            name: name.into(),
            version: "1.0.0".into(),
            checksum: "a".repeat(64),
        }],
    });
    let control = std::sync::Arc::new(crate::setup_control::SetupControl::new());
    let mut attempted = Vec::new();
    let mut skipped = Vec::new();
    let result = crate::setup_control::scope(control.clone(), || {
        prepare_packages(
            &[],
            &optional,
            |packages| {
                attempted.extend(packages.keys().cloned());
                if packages.contains_key("first") {
                    control.stop(crate::setup_control::StopReason::JobEnded);
                }
                crate::setup_control::check()
            },
            |manifest, _| skipped.push(manifest.to_owned()),
        )
    });
    assert_eq!(attempted, ["first"]);
    assert!(skipped.is_empty());
    assert!(result
        .unwrap_err()
        .get_ref()
        .unwrap()
        .is::<crate::setup_control::Stopped>());
}
