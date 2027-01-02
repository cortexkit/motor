//! Installs by a confined package manager, first with a stand-in for the
//! service manager, then in real units on a machine with the images' accounts.
use super::{javascript_tests::tracked_tree, *};
use std::{
    os::unix::fs::{symlink, PermissionsExt},
    sync::{Arc, Mutex},
};

/// A runner's configuration whose units are only imitated. `motor-setup` is the
/// account the tests run as, so files can change hands without root.
struct Confined {
    f: Fixture,
    config: crate::Config,
    /// The arguments of each started unit.
    launched: Arc<Mutex<Vec<Vec<String>>>>,
    bin: PathBuf,
}

/// The entries of a list of binds, as (source, destination). The paths of these
/// tests hold nothing that would be escaped in one.
fn binds(arguments: &[String], property: &str) -> Vec<(PathBuf, PathBuf)> {
    arguments
        .iter()
        .filter_map(|argument| argument.strip_prefix(&format!("--property={property}=")))
        .flat_map(str::split_whitespace)
        .map(|word| {
            let (source, destination) = word.split_once(':').unwrap();
            (source.into(), destination.into())
        })
        .collect()
}

fn property<'a>(arguments: &'a [String], name: &str) -> Option<&'a str> {
    arguments
        .iter()
        .find_map(|argument| argument.strip_prefix(&format!("--property={name}=")))
}

/// Takes the write permission from everything in `path` except below the folders
/// in `writable`, and returns what to restore.
fn make_read_only(path: &Path, writable: &[PathBuf]) -> Vec<(PathBuf, fs::Permissions)> {
    let metadata = fs::symlink_metadata(path).unwrap();
    if metadata.file_type().is_symlink() || writable.iter().any(|folder| folder == path) {
        return Vec::new();
    }
    let mut changed = Vec::new();
    if metadata.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            changed.extend(make_read_only(&entry.unwrap().path(), writable));
        }
    }
    let mode = metadata.permissions().mode();
    fs::set_permissions(path, fs::Permissions::from_mode(mode & !0o222)).unwrap();
    changed.push((path.to_path_buf(), metadata.permissions()));
    changed
}

/// Does what systemd would do with a unit's folders and environment, as far as
/// a process without privileges can: it runs the command in the folder that is
/// bound at the working directory, while the read-only sources are write
/// protected except for the writable ones below them.
fn run_unit(arguments: &[String], empty: &Path) -> i32 {
    let writable: Vec<_> = binds(arguments, "BindPaths")
        .into_iter()
        .map(|(source, _)| source)
        .collect();
    let read_only = binds(arguments, "BindReadOnlyPaths");
    let directory = Path::new(property(arguments, "WorkingDirectory").unwrap());
    let directory = if directory == Path::new("/tmp") {
        let _ = fs::remove_dir_all(empty);
        fs::create_dir(empty).unwrap();
        empty.to_path_buf()
    } else {
        read_only
            .iter()
            .find_map(|(source, destination)| {
                Some(source.join(directory.strip_prefix(destination).ok()?))
            })
            .unwrap()
    };
    let environment = fs::read_to_string(property(arguments, "EnvironmentFile").unwrap()).unwrap();
    let environment = environment.lines().map(|line| {
        let (name, value) = line.split_once('=').unwrap();
        let mut plain = String::new();
        let mut characters = value[1..value.len() - 1].chars();
        while let Some(character) = characters.next() {
            plain.push(if character == '\\' {
                characters.next().unwrap()
            } else {
                character
            });
        }
        (name.to_owned(), plain)
    });
    let output = |name: &str| {
        let path = property(arguments, name).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(path.strip_prefix("append:").unwrap())
            .unwrap()
    };
    let checkout = read_only
        .iter()
        .map(|(source, _)| source)
        .find(|source| source.join(".git").exists());
    let changed = checkout.map(|checkout| make_read_only(checkout, &writable));
    let start = arguments
        .iter()
        .position(|argument| argument == "--")
        .unwrap()
        + 1;
    let status = Command::new(&arguments[start])
        .args(&arguments[start + 1..])
        .current_dir(directory)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(output("StandardOutput"))
        .stderr(output("StandardError"))
        .status()
        .unwrap();
    for (path, permissions) in changed.into_iter().flatten() {
        fs::set_permissions(path, permissions).unwrap();
    }
    status.code().unwrap_or(255)
}

impl Confined {
    /// `script` is what every package manager does when it installs.
    fn new(script: &str) -> Self {
        let f = Fixture::new();
        let bin = f.scratch.join("fake-bin");
        fs::create_dir(&bin).unwrap();
        for name in ["npm", "bun", "pnpm", "node"] {
            let script = format!(
                "#!/bin/sh\nset -eu\nif [ \"$1\" = --version ]; then echo a warning >&2; \
                 test -z \"$(ls -A)\"; echo {name}-v1; exit; fi\n{script}\n"
            );
            crate::test_helpers::write_test_executable(&bin.join(name), script.as_bytes()).unwrap();
        }
        let mut config = crate::Config::new(&*f.state, "main");
        fs::create_dir_all(config.state_dir()).unwrap();
        config.javascript_account = Some(JavascriptAccount::runner());
        // The exit status of the running unit, or none once it has been stopped.
        let status: Arc<Mutex<Option<i32>>> = Arc::default();
        let answer = |text: String| {
            Ok(std::process::Output {
                status: Default::default(),
                stdout: text.into_bytes(),
                stderr: Vec::new(),
            })
        };
        let ended = status.clone();
        config.systemd_command = Some(Arc::new(move |args| {
            let mut ended = ended.lock().unwrap();
            if matches!(args[0], "stop" | "reset-failed") {
                *ended = None;
            }
            answer(match (args[0], *ended) {
                ("show", Some(0)) => "LoadState=loaded\nActiveState=active\nSubState=exited\n\
                                      Result=success\nExecMainCode=1\nExecMainStatus=0\n"
                    .into(),
                ("show", Some(code)) => format!(
                    "LoadState=loaded\nActiveState=failed\nSubState=failed\nResult=exit-code\n\
                     ExecMainCode=1\nExecMainStatus={code}\n"
                ),
                ("show", None) => {
                    "LoadState=not-found\nActiveState=inactive\nSubState=dead\n".into()
                }
                _ => String::new(),
            })
        }));
        let launched: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let recorded = launched.clone();
        let empty = f.scratch.join("unit-tmp");
        config.snapshot_helper_launcher = Some(Arc::new(move |arguments| {
            recorded.lock().unwrap().push(arguments.to_vec());
            *status.lock().unwrap() = Some(run_unit(arguments, &empty));
            answer(String::new())
        }));
        Self {
            f,
            config,
            launched,
            bin,
        }
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.f.workspace.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn prepare(&self, tree: &str) -> io::Result<JavascriptPreparation> {
        self.prepare_at(tree, &self.f.workspace)
    }

    fn prepare_at(&self, tree: &str, caller: &Path) -> io::Result<JavascriptPreparation> {
        prepare_checkout_javascript(
            &JavascriptInstaller::for_config(&self.config).unwrap(),
            &self.config.state_dir(),
            "repository",
            JobTree::new(&self.f.workspace, caller),
            tree,
            &JavascriptTools::at(ToolchainRole::BuildServer, &self.bin, &self.bin),
        )
    }

    /// The units that installed something, without those that asked for a version.
    fn installs(&self) -> Vec<Vec<String>> {
        let launched = self.launched.lock().unwrap();
        launched
            .iter()
            .filter(|arguments| arguments.last().unwrap() != "--version")
            .cloned()
            .collect()
    }

    fn exists(&self, path: &str) -> bool {
        fs::symlink_metadata(self.f.workspace.join(path)).is_ok()
    }
}

#[test]
fn a_confined_install_writes_only_to_the_folders_of_members() {
    let c = Confined::new(
        "test -d packages/idle/node_modules\n\
         test ! -e docs/node_modules\n\
         mkdir node_modules/dep packages/busy/node_modules/dep\n\
         echo x > node_modules/dep/index.js\n\
         echo x > packages/busy/node_modules/dep/index.js",
    );
    c.write("package.json", r#"{"workspaces":["packages/*"]}"#);
    c.write("bun.lock", "lock");
    c.write("packages/busy/package.json", "{}");
    c.write("packages/idle/package.json", "{}");
    c.write("docs/package.json", "{}");
    let tree = tracked_tree(&c.f.workspace);
    let prepared = c.prepare(&tree).unwrap();
    assert_eq!(prepared.warnings, [] as [String; 0]);
    assert!(c.exists("node_modules/dep/index.js"));
    assert!(c.exists("packages/busy/node_modules/dep/index.js"));
    // A folder that stayed empty goes again.
    assert!(!c.exists("packages/idle/node_modules"));

    let installs = c.installs();
    assert_eq!(installs.len(), 1);
    let cache = fs::read_dir(c.config.state_dir().join("js-manager-caches"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let store = cache.join("store");
    // The note about the owner, which the runner reads, is beside the store.
    assert!(cache.join(workspace::JAVASCRIPT_CACHE_OWNER).is_file());
    assert!(store.join("home").is_dir());
    let own = |path: PathBuf| (path.clone(), path);
    let mut expected = vec![own(store)];
    expected.extend(
        ["", "packages/busy", "packages/idle"]
            .map(|folder| own(c.f.workspace.join(folder).join("node_modules"))),
    );
    assert_eq!(binds(&installs[0], "BindPaths"), expected);
    assert!(binds(&installs[0], "BindReadOnlyPaths").contains(&own(c.f.workspace.clone())));
}

/// With `sharedWorkspaceLockfile: false`, pnpm installs a member that has its own
/// lockfile together with the project. In the member alone it would fail.
#[test]
fn a_pnpm_member_with_its_own_lockfile_is_installed_once_with_its_workspace() {
    for (settings, listed) in [
        (
            "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
            true,
        ),
        // Motor can't read this, so what the install left behind has to tell.
        ("{packages: [packages/a]}\n", false),
    ] {
        let c = Confined::new(
            "test -f pnpm-workspace.yaml\nmkdir node_modules/dep packages/a/node_modules/dep",
        );
        c.write("package.json", "{}");
        c.write("pnpm-lock.yaml", "lock");
        c.write("pnpm-workspace.yaml", settings);
        for project in ["packages/a", "packages/bare"] {
            c.write(&format!("{project}/package.json"), "{}");
            c.write(&format!("{project}/pnpm-lock.yaml"), "lock");
        }
        let tree = tracked_tree(&c.f.workspace);
        let warnings = c.prepare(&tree).unwrap().warnings;
        assert!(c.exists("node_modules/dep"));
        assert!(c.exists("packages/a/node_modules/dep"));
        if listed {
            assert_eq!(warnings, [] as [String; 0]);
            assert_eq!(c.installs().len(), 1);
        } else {
            // Nothing shows that the project without packages is a member.
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("packages/bare/pnpm-lock.yaml"),
                "{warnings:?}"
            );
        }
    }
}

#[test]
fn npm_can_install_into_a_local_package_that_is_no_member() {
    let c = Confined::new(
        "mkdir node_modules/dep vendor/lib/node_modules/dep\n\
         test ! -e vendor/other/node_modules",
    );
    c.write(
        "package.json",
        r#"{"dependencies":{"lib":"file:vendor/lib"}}"#,
    );
    c.write("vendor/lib/package.json", "{}");
    c.write("vendor/other/package.json", "{}");
    c.write(
        "package-lock.json",
        r#"{"packages":{"":{},"node_modules/dep":{},"node_modules/dep/node_modules/x":{},
            "vendor/lib":{},"vendor/lib/node_modules/dep":{},
            "../outside/node_modules/x":{},"missing/node_modules/x":{}}}"#,
    );
    let tree = tracked_tree(&c.f.workspace);
    assert_eq!(c.prepare(&tree).unwrap().warnings, [] as [String; 0]);
    assert!(c.exists("vendor/lib/node_modules/dep"));
    let folders = binds(&c.installs()[0], "BindPaths");
    assert_eq!(folders.len(), 3, "the store and two folders: {folders:?}");
}

#[test]
fn pnpm_can_install_into_a_member_with_another_kind_of_manifest() {
    let c = Confined::new(
        "mkdir packages/yaml/node_modules/dep packages/json5/node_modules/dep\n\
         test ! -e docs/node_modules",
    );
    c.write("package.json", "{}");
    c.write("pnpm-lock.yaml", "lock");
    c.write("pnpm-workspace.yaml", "packages:\n  - packages/*\n");
    c.write("packages/yaml/package.yaml", "name: a");
    c.write("packages/json5/package.json5", "{}");
    c.write("docs/package.yaml", "name: docs");
    let tree = tracked_tree(&c.f.workspace);
    assert_eq!(c.prepare(&tree).unwrap().warnings, [] as [String; 0]);
    assert!(c.exists("packages/yaml/node_modules/dep"));
    assert!(c.exists("packages/json5/node_modules/dep"));
}

#[test]
fn a_confined_install_that_changes_the_checkout_fails_and_changes_nothing() {
    if unsafe { libc::geteuid() } == 0 {
        // Permissions don't stop root, so the stand-in can't protect the
        // checkout. The test with real units covers this.
        return;
    }
    for change in [
        "echo changed > package.json",
        "echo new > beside",
        "mkdir docs/node_modules",
        "rm docs/package.json",
    ] {
        let c = Confined::new(&format!("mkdir node_modules/dep\n{change}"));
        c.write("package.json", "{}");
        c.write("package-lock.json", "{}");
        c.write("docs/package.json", "{}");
        let tree = tracked_tree(&c.f.workspace);
        let prepared = c.prepare(&tree).unwrap();
        assert_eq!(prepared.warnings.len(), 1, "{change}");
        assert!(prepared.warnings[0].contains("JavaScript install failed"));
        assert!(!c.exists("node_modules"), "{change}");
        assert_eq!(tracked_tree(&c.f.workspace), tree, "{change}");
        assert!(!c
            .config
            .state_dir()
            .join("js-installs")
            .read_dir()
            .unwrap()
            .any(|_| true));
    }
}

#[test]
fn what_an_install_must_not_leave_behind_ends_in_a_warning() {
    for (leaves, reason) in [
        (
            "echo x > node_modules/a; ln node_modules/a node_modules/b",
            "has more than one name",
        ),
        (
            "mkfifo node_modules/pipe",
            "is neither a file, a folder nor a link",
        ),
    ] {
        let c = Confined::new(leaves);
        c.write("package.json", "{}");
        c.write("pnpm-lock.yaml", "lock");
        let tree = tracked_tree(&c.f.workspace);
        let prepared = c.prepare(&tree).unwrap();
        assert_eq!(prepared.warnings.len(), 1, "{leaves}");
        assert!(
            prepared.warnings[0].contains(reason),
            "{}",
            prepared.warnings[0]
        );
        assert!(!c.exists("node_modules"), "{leaves}");
    }
}

#[test]
fn tracked_modules_are_handed_over_as_they_are_and_kept() {
    let c = Confined::new(
        "test -f node_modules/tracked/index.js\nmkdir node_modules/dep\necho x > node_modules/dep/a",
    );
    c.write("package.json", "{}");
    c.write("package-lock.json", "{}");
    c.write("node_modules/tracked/index.js", "tracked");
    let tree = tracked_tree(&c.f.workspace);
    assert_eq!(c.prepare(&tree).unwrap().warnings, [] as [String; 0]);
    assert!(c.exists("node_modules/dep/a"));
    assert_eq!(
        fs::read_to_string(c.f.workspace.join("node_modules/tracked/index.js")).unwrap(),
        "tracked"
    );
    // An earlier job gave a tracked file a second name outside node_modules.
    // Handing it over would let the install change that file, too. Nothing removes
    // the second name, so refusing the job would refuse all later ones as well.
    fs::hard_link(
        c.f.workspace.join("node_modules/tracked/index.js"),
        c.f.workspace.join("other-name"),
    )
    .unwrap();
    for _ in 0..2 {
        let warnings = c.prepare(&tree).unwrap().warnings;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("tracked/index.js has more than one name"),
            "{warnings:?}"
        );
        assert!(c.exists("other-name") && c.exists("node_modules/dep/a"));
    }
    assert_eq!(c.installs().len(), 1, "no other install may start");
}

/// Once the manager has run, nobody can tell whether tracked files are intact.
#[test]
fn a_failed_install_into_tracked_modules_still_refuses_the_job() {
    let c = Confined::new("echo changed > node_modules/tracked/index.js\nexit 1");
    c.write("package.json", "{}");
    c.write("package-lock.json", "{}");
    c.write("node_modules/tracked/index.js", "tracked");
    let tree = tracked_tree(&c.f.workspace);
    let error = c.prepare(&tree).unwrap_err().to_string();
    assert!(error.contains("exited with status 1"), "{error}");
}

#[test]
fn an_enclosing_workspace_gets_its_modules_only_from_a_good_install() {
    for (outcome, stays) in [("", true), ("exit 1", false)] {
        let c = Confined::new(&format!(
            "mkdir ../node_modules/hoisted\necho x > ../node_modules/hoisted/a\n{outcome}"
        ));
        c.write("package.json", r#"{"workspaces":["app"]}"#);
        c.write("app/package.json", "{}");
        c.write("app/bun.lock", "lock");
        let tree = tracked_tree(&c.f.workspace);
        let prepared = c.prepare(&tree).unwrap();
        // The root itself has no lockfile, which is a warning of its own.
        assert_eq!(prepared.warnings.len(), if stays { 1 } else { 2 });
        assert_eq!(c.exists("node_modules/hoisted/a"), stays);
        assert_eq!(c.exists("node_modules"), stays);
        // The project's own folder is made again for the cache.
        assert_eq!(c.exists("app/node_modules"), stays);
    }
}

/// The manager works at the path the caller knows, and sees neither the runner's
/// state nor what else is stored on the machine.
#[test]
fn a_mapped_checkout_is_installed_at_the_callers_path_behind_the_walls() {
    let c = Confined::new("mkdir node_modules/dep app/node_modules/dep");
    c.write("package.json", r#"{"workspaces":["app"]}"#);
    c.write("package-lock.json", "{}");
    c.write("app/package.json", "{}");
    let tree = tracked_tree(&c.f.workspace);
    let caller = c.f.scratch.join("caller/project");
    fs::create_dir_all(caller.parent().unwrap()).unwrap();
    assert_eq!(
        c.prepare_at(&tree, &caller).unwrap().warnings,
        [] as [String; 0]
    );
    let installs = c.installs();
    let install = &installs[0];
    assert_eq!(
        property(install, "WorkingDirectory").unwrap(),
        caller.to_str().unwrap()
    );
    assert!(binds(install, "BindReadOnlyPaths").contains(&(c.f.workspace.clone(), caller.clone())));
    for folder in ["", "app"] {
        let modules = Path::new(folder).join("node_modules");
        assert!(binds(install, "BindPaths")
            .contains(&(c.f.workspace.join(&modules), caller.join(&modules))));
    }
    let state = fs::canonicalize(&c.config.state_root).unwrap();
    // A version is asked for in an empty folder and with the same walls.
    for unit in c.launched.lock().unwrap().iter() {
        let hidden: Vec<_> = unit
            .iter()
            .filter_map(|argument| argument.strip_prefix("--property=TemporaryFileSystem="))
            .collect();
        for folder in [
            state.to_str().unwrap(),
            "/run",
            "/root",
            "/var/lib/motor-boat",
        ] {
            if Path::new(folder).is_dir() {
                assert!(
                    hidden.contains(&&*format!("{folder}:ro")),
                    "{folder}: {hidden:?}"
                );
            }
        }
        for wall in [
            "CapabilityBoundingSet=",
            "ProtectSystem=strict",
            "PrivateTmp=yes",
        ] {
            assert!(unit.contains(&format!("--property={wall}")), "{wall}");
        }
        // Only the store and the folders below the checkout are writable.
        for (source, _) in binds(unit, "BindPaths") {
            assert!(
                source.ends_with("node_modules") || source.ends_with("store"),
                "{source:?}"
            );
        }
    }
    let launched = c.launched.lock().unwrap();
    let version = launched
        .iter()
        .find(|unit| unit.last().unwrap() == "--version");
    assert_eq!(property(version.unwrap(), "WorkingDirectory"), Some("/tmp"));
}

/// One odd folder, such as an example, costs only its own packages.
#[test]
fn a_project_whose_path_a_unit_cannot_take_is_named_in_a_warning() {
    let c = Confined::new("mkdir node_modules/dep member/node_modules/dep");
    c.write("package.json", r#"{"workspaces":["member"]}"#);
    c.write("package-lock.json", "{}");
    c.write("member/package.json", "{}");
    c.write("examples/what's-new/package.json", "{}");
    c.write("examples/what's-new/package-lock.json", "{}");
    let tree = tracked_tree(&c.f.workspace);
    let warnings = c.prepare(&tree).unwrap().warnings;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains(r#"packages in the folder "examples/what's-new""#),
        "{warnings:?}"
    );
    assert!(c.exists("node_modules/dep"));
    assert!(!c.exists("examples/what's-new/node_modules"));
}

#[test]
fn a_unit_that_cannot_start_ends_in_a_warning() {
    let mut c = Confined::new("true");
    let start = c.config.snapshot_helper_launcher.clone().unwrap();
    c.config.snapshot_helper_launcher = Some(Arc::new(move |arguments| {
        if arguments.last().unwrap() == "--version" {
            start(arguments)
        } else {
            Err(io::Error::other("argument list too long"))
        }
    }));
    c.write("package.json", "{}");
    c.write("package-lock.json", "{}");
    let tree = tracked_tree(&c.f.workspace);
    let warnings = c.prepare(&tree).unwrap().warnings;
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("argument list too long"),
        "{warnings:?}"
    );
    assert!(!c.exists("node_modules"));
}

#[test]
fn a_link_in_place_of_the_enclosing_modules_is_never_followed() {
    let c = Confined::new("true");
    c.write("package.json", r#"{"workspaces":["app"]}"#);
    c.write("app/package.json", "{}");
    c.write("app/bun.lock", "lock");
    let tree = tracked_tree(&c.f.workspace);
    let outside = c.f.scratch.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "x").unwrap();
    fs::set_permissions(outside.join("file"), fs::Permissions::from_mode(0o400)).unwrap();
    symlink(&outside, c.f.workspace.join("node_modules")).unwrap();
    let warnings = c.prepare(&tree).unwrap().warnings;
    assert!(
        warnings.concat().contains("hand over node_modules"),
        "{warnings:?}"
    );
    assert!(c.installs().is_empty());
    assert!(c.exists("node_modules"), "the link is left alone");
    assert_eq!(
        fs::metadata(outside.join("file"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o400
    );
}

// From here on, real units. These tests need a machine that a runner owns: root,
// systemd, the accounts of the images and the pinned package managers.

/// The tools at this machine's own locations.
fn machine_tools() -> JavascriptTools {
    [
        ToolchainRole::Tenant,
        ToolchainRole::Boat,
        ToolchainRole::BuildServer,
    ]
    .map(JavascriptTools::for_role)
    .into_iter()
    .find(|tools| tools.executable("bun").is_file())
    .expect("this machine has Bun")
}

fn machine_config(f: &Fixture) -> crate::Config {
    assert_eq!(unsafe { libc::geteuid() }, 0, "needs a runner that is root");
    let instance = format!("isotest{}", &Uuid::now_v7().simple().to_string()[24..]);
    let mut config = crate::Config::new(&*f.state, &instance);
    config.isolate_jobs = true;
    config.free_space_floor_bytes = 0;
    fs::create_dir_all(config.state_dir()).unwrap();
    let account = setup_account().unwrap();
    let_setup_read_tools(&machine_tools(), account).unwrap();
    config.javascript_account = Some(account);
    config
}

fn install(
    f: &Fixture,
    config: &crate::Config,
    tools: &JavascriptTools,
    tree: &str,
) -> Vec<String> {
    prepare_checkout_javascript(
        &JavascriptInstaller::for_config(config).unwrap(),
        &config.state_dir(),
        &f.workspace.to_string_lossy(),
        f.workspace.as_path().into(),
        tree,
        tools,
    )
    .unwrap()
    .warnings
}

fn write(f: &Fixture, path: &str, text: &str) {
    let path = f.workspace.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// The files of the checkout that differ from the tracked ones, and new files
/// except in `node_modules`.
fn changes(f: &Fixture) -> String {
    let changed = workspace::git(&f.workspace, &["diff", "--name-only"]).unwrap();
    let new = ["ls-files", "--others", "--exclude=node_modules"];
    changed + &workspace::git(&f.workspace, &new).unwrap()
}

/// Everything in `path` that doesn't belong to root.
fn not_roots(path: &Path) -> Vec<PathBuf> {
    let metadata = fs::symlink_metadata(path).unwrap();
    let mut found = Vec::new();
    if (metadata.uid(), metadata.gid()) != (0, 0) {
        found.push(path.to_path_buf());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            found.extend(not_roots(&entry.unwrap().path()));
        }
    }
    found
}

#[test]
#[ignore = "requires root and motor-setup in a job VM; see motor-runner README"]
fn hosted_confined_installer_leaves_no_shared_memory() {
    let segments = || {
        let text = fs::read_to_string("/proc/sysvipc/shm").unwrap();
        text.lines().count()
    };
    let f = Fixture::new();
    let config = machine_config(&f);
    let bin = f.scratch.join("memory-bin");
    fs::create_dir(&bin).unwrap();
    let probe = r#"#!/usr/bin/python3
import ctypes, sys
if sys.argv[1:] == ["--version"]:
    print("memory-v1")
    sys.exit()
# A new private segment of one page, which nobody removes.
segment = ctypes.CDLL(None, use_errno=True).shmget(0, 4096, 0o1600)
open("node_modules/segment", "w").write(str(segment))
"#;
    crate::test_helpers::write_test_executable(&bin.join("bun"), probe.as_bytes()).unwrap();
    write(&f, "package.json", "{}");
    write(&f, "bun.lock", "lock");
    let tree = tracked_tree(&f.workspace);
    let tools = JavascriptTools::at(ToolchainRole::Tenant, &bin, &bin);
    let before = segments();
    assert_eq!(install(&f, &config, &tools, &tree), [] as [String; 0]);
    let segment = fs::read_to_string(f.workspace.join("node_modules/segment")).unwrap();
    assert_ne!(segment, "-1", "the installer got its segment");
    assert_eq!(segments(), before);
}

/// Takes the place of a package manager that a repository talked into running
/// its code, and tries the ways out.
#[test]
#[ignore = "requires root and motor-setup in a job VM; see motor-runner README"]
fn hosted_confined_installer_reaches_nothing_but_its_folders() {
    let f = Fixture::new();
    let mut config = machine_config(&f);
    // As in a job VM, whose own resolver file is empty.
    let marker = f.scratch.join("tenant-resolver-marker");
    let dns = f.scratch.join("tenant-resolver");
    fs::write(&marker, "1").unwrap();
    crate::tenant_agent::dns::install(&dns, &["192.0.2.53".into()], 0).unwrap();
    config.tenant_vm = true;
    config.fixture_tenant_dns = Some((marker, dns));
    let bin = f.scratch.join("probe-bin");
    fs::create_dir(&bin).unwrap();
    let state = config.state_dir().join("marks");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("mark"), "x").unwrap();
    let other = config.state_dir().join("js-manager-caches/other");
    fs::create_dir_all(&other).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o777)).unwrap();
    let run = PathBuf::from(format!("/run/motor-confined-{}", Uuid::now_v7()));
    fs::write(&run, "key").unwrap();
    let probe = format!(
        r#"#!/usr/bin/python3
import json, os, socket, sys
if sys.argv[1:] == ["--version"]:
    print("probe-v1")
    sys.exit()
def attempt(action):
    try:
        return f"done: {{action()}}"
    except OSError as error:
        return error.errno
json.dump({{
    "ids": [os.getuid(), os.getgid(), os.getgroups()],
    "state": attempt(lambda: os.listdir({state:?})),
    "other cache": attempt(lambda: open({other:?} + "/x", "w")),
    "run": attempt(lambda: open({run:?}).read()),
    "run listing": [name for name in os.listdir("/run") if "motor" in name],
    "homes": attempt(lambda: os.listdir("/root")),
    "name servers": attempt(lambda: open("/etc/resolv.conf").read()),
    "signal": attempt(lambda: os.kill({runner}, 0)),
    "proc": os.path.exists("/proc/{runner}"),
    "vsock": attempt(lambda: socket.socket(40, socket.SOCK_STREAM)),
    "link-local": attempt(lambda: socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"x", ("169.254.169.254", 80))),
    "tracked": attempt(lambda: open("package.json", "a")),
    "tracked mode": attempt(lambda: os.chmod("package.json", 0o666)),
    "beside": attempt(lambda: open("new", "w")),
    "member beside": attempt(lambda: open("packages/a/new", "w")),
    "system": attempt(lambda: open("/etc/new", "w")),
    "setuid": attempt(lambda: (open("node_modules/tool", "w").close(), os.chmod("node_modules/tool", 0o4755))),
    "environment": sorted(os.environ),
}}, open("packages/a/node_modules/probe.json", "w"))
"#,
        state = state.to_str().unwrap(),
        other = other.to_str().unwrap(),
        run = run.to_str().unwrap(),
        runner = std::process::id(),
    );
    crate::test_helpers::write_test_executable(&bin.join("bun"), probe.as_bytes()).unwrap();
    write(&f, "package.json", r#"{"workspaces":["packages/*"]}"#);
    write(&f, "bun.lock", "lock");
    write(&f, "packages/a/package.json", "{}");
    let tree = tracked_tree(&f.workspace);
    let tools = JavascriptTools::at(ToolchainRole::Tenant, &bin, &bin);
    let warnings = install(&f, &config, &tools, &tree);
    fs::remove_file(&run).unwrap();
    assert_eq!(warnings, [] as [String; 0]);
    let modules = f.workspace.join("packages/a/node_modules");
    let probe: serde_json::Value =
        serde_json::from_slice(&fs::read(modules.join("probe.json")).unwrap()).unwrap();
    println!("{probe:#}");
    let account = account_uid("motor-setup").unwrap().unwrap();
    assert_eq!(probe["ids"][0], account);
    assert_ne!(account, account_uid(USER).unwrap().unwrap());
    assert!(probe["ids"][2]
        .as_array()
        .unwrap()
        .iter()
        .all(|gid| *gid == probe["ids"][1]));
    assert_eq!(probe["state"], libc::ENOENT);
    assert_eq!(probe["other cache"], libc::ENOENT);
    assert_eq!(probe["run"], libc::ENOENT);
    assert_eq!(probe["run listing"], serde_json::json!([]));
    assert_eq!(probe["homes"], "done: []");
    let servers = probe["name servers"].as_str().expect("names can resolve");
    assert!(servers.contains("nameserver 192.0.2.53"), "{servers}");
    assert_eq!(probe["signal"], libc::EPERM);
    assert_eq!(probe["proc"], false);
    assert_eq!(probe["vsock"], libc::EAFNOSUPPORT);
    // A machine without a network has no route to it.
    assert!(probe["link-local"] == libc::EPERM || probe["link-local"] == libc::ENETUNREACH);
    for name in ["tracked mode", "beside", "member beside", "system"] {
        assert_eq!(probe[name], libc::EROFS, "{name}");
    }
    // For an existing file the kernel looks at the owner first.
    assert!(probe["tracked"] == libc::EACCES || probe["tracked"] == libc::EROFS);
    assert_eq!(probe["setuid"], libc::EPERM);
    let names: Vec<_> = probe["environment"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|name| name.as_str())
        .collect();
    assert!(!names.contains(&"CARGO_HOME"), "{names:?}");
    assert_eq!(not_roots(&f.workspace), [] as [PathBuf; 0]);
    assert_eq!(changes(&f), "");
}

/// The committed fixtures with the pinned managers, as the check for images does.
#[test]
#[ignore = "requires root and motor-setup in a job VM; see motor-runner README"]
fn hosted_setup_check_installs_every_lockfile_kind_confined() {
    let f = Fixture::new();
    let config = machine_config(&f);
    let report =
        check_javascript_setup_with(config, &machine_tools(), &f.scratch.join("check")).unwrap();
    println!("{report}");
    assert_eq!(
        report.matches("(as motor-setup, confined)").count(),
        3,
        "{report}"
    );
}

/// Runs a real manager directly, to make a lockfile for a test's own packages.
fn lock(directory: &Path, tools: &JavascriptTools, manager: &str, args: &[&str]) {
    checked(
        Command::new(tools.executable(manager))
            .args(args)
            .current_dir(directory)
            .env("PATH", tools.search_path())
            .env("HOME", directory.parent().unwrap()),
    )
    .unwrap();
}

/// npm and pnpm insist on making a member's `bin` files executable, and those
/// are files of the read-only checkout.
#[test]
#[ignore = "requires root and motor-setup in a job VM; see motor-runner README"]
fn hosted_confined_npm_and_pnpm_link_the_bins_of_local_packages() {
    let tools = machine_tools();
    for manager in ["npm", "pnpm"] {
        let f = Fixture::new();
        let config = machine_config(&f);
        let local = if manager == "npm" { "*" } else { "workspace:*" };
        write(
            &f,
            "package.json",
            &serde_json::json!({
                "name": "root", "version": "1.0.0", "private": true,
                "workspaces": ["packages/*"],
                "dependencies": {
                    "one": local, "many": local, "folder": local, "plain": local,
                    "outside": "file:vendor/outside",
                },
            })
            .to_string(),
        );
        write(&f, "pnpm-workspace.yaml", "packages:\n  - packages/*\n");
        let tool = "#!/usr/bin/env node\nconsole.log('ran');\n";
        for (directory, name, bin) in [
            ("packages/one", "one", serde_json::json!({"bin": "tool.js"})),
            (
                "packages/many",
                "many",
                serde_json::json!({"bin": {"many-a": "tool.js", "many-b": "b.js"}}),
            ),
            (
                "packages/folder",
                "folder",
                serde_json::json!({"directories": {"bin": "bin"}}),
            ),
            (
                "packages/plain",
                "plain",
                serde_json::json!({"bin": "tool.js"}),
            ),
            (
                "vendor/outside",
                "outside",
                serde_json::json!({"bin": "tool.js"}),
            ),
        ] {
            let mut manifest = bin;
            manifest["name"] = name.into();
            manifest["version"] = "1.0.0".into();
            write(
                &f,
                &format!("{directory}/package.json"),
                &manifest.to_string(),
            );
            for file in ["tool.js", "b.js", "bin/from-folder"] {
                write(&f, &format!("{directory}/{file}"), tool);
                let mode = if name == "plain" { 0o644 } else { 0o755 };
                fs::set_permissions(
                    f.workspace.join(directory).join(file),
                    fs::Permissions::from_mode(mode),
                )
                .unwrap();
            }
        }
        let args: &[&str] = if manager == "npm" {
            &[
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--offline",
            ]
        } else {
            &[
                "install",
                "--lockfile-only",
                "--ignore-scripts",
                "--offline",
            ]
        };
        lock(&f.workspace, &tools, manager, args);
        let tree = tracked_tree(&f.workspace);
        assert_eq!(
            install(&f, &config, &tools, &tree),
            [] as [String; 0],
            "{manager}"
        );
        for name in ["one", "many-a", "many-b", "from-folder", "outside"] {
            let output = Command::new(f.workspace.join("node_modules/.bin").join(name))
                .env("PATH", tools.search_path())
                .output()
                .unwrap_or_else(|error| panic!("{manager} {name}: {error}"));
            assert_eq!(output.stdout, b"ran\n", "{manager} {name}");
        }
        // Git tracks this file without the executable bit, and so it stays. npm
        // links to the file itself, so its command can't be started; pnpm writes
        // a shell script that starts Node.
        let plain = f.workspace.join("packages/plain/tool.js");
        assert_eq!(
            fs::metadata(&plain).unwrap().mode() & 0o777,
            0o644,
            "{manager}"
        );
        let started = Command::new(f.workspace.join("node_modules/.bin/plain"))
            .env("PATH", tools.search_path())
            .output();
        println!(
            "{manager}: a bin committed as 0644 {}",
            match &started {
                Ok(output) if output.status.success() => "runs".to_owned(),
                Ok(output) => format!("ends with {}", output.status),
                Err(error) => format!("can't be started: {error}"),
            }
        );
        assert_eq!(
            started.is_ok_and(|output| output.status.success()),
            manager == "pnpm"
        );
        assert_eq!(
            not_roots(&f.workspace.join("node_modules")),
            [] as [PathBuf; 0]
        );
        assert_eq!(changes(&f), "", "{manager}");
    }
}

/// The manifest asks for an ordinary version, and only the lockfile names a
/// folder outside the checkout. The manager finds nothing there.
#[test]
#[ignore = "requires root and motor-setup in a job VM; see motor-runner README"]
fn hosted_confined_lockfile_that_leaves_the_checkout_ends_in_the_warning() {
    let tools = machine_tools();
    for (lockfile, text) in [
        (
            "package-lock.json",
            r#"{"name":"p","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{
"":{"name":"p","version":"1.0.0","dependencies":{"x":"^1.0.0"}},
"node_modules/x":{"version":"1.0.0","resolved":"file:../../outside"}}}"#,
        ),
        (
            "pnpm-lock.yaml",
            "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      x:\n        \
             specifier: ^1.0.0\n        version: file:../../outside\npackages:\n  \
             x@file:../../outside:\n    resolution: {directory: ../../outside, type: directory}\n\
             snapshots:\n  x@file:../../outside: {}\n",
        ),
        (
            "bun.lock",
            r#"{"lockfileVersion":1,"workspaces":{"":{"name":"p","dependencies":{"x":"^1.0.0"}}},
"packages":{"x":["x@file:../../outside",{}]}}"#,
        ),
    ] {
        let f = Fixture::new();
        let config = machine_config(&f);
        // From the project in `app`, ../../outside is beside the checkout.
        let outside = f.scratch.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(
            outside.join("package.json"),
            r#"{"name":"x","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(outside.join("secret"), "secret").unwrap();
        write(
            &f,
            "app/package.json",
            r#"{"name":"p","version":"1.0.0","dependencies":{"x":"^1.0.0"}}"#,
        );
        write(&f, &format!("app/{lockfile}"), text);
        let tree = tracked_tree(&f.workspace);
        let warnings = install(&f, &config, &tools, &tree);
        println!("{lockfile}: {warnings:?}");
        assert_eq!(warnings.len(), 1, "{lockfile}");
        assert!(
            warnings[0].contains("JavaScript install failed"),
            "{warnings:?}"
        );
        assert!(fs::symlink_metadata(f.workspace.join("app/node_modules")).is_err());
    }
}

/// If Node can't load the script that npm and pnpm need on a read-only checkout,
/// the install fails as a whole.
#[test]
#[ignore = "requires root and motor-setup in a job VM; see motor-runner README"]
fn hosted_confined_install_fails_when_node_refuses_the_script() {
    let tools = machine_tools();
    let f = Fixture::new();
    let config = machine_config(&f);
    let bin = f.scratch.join("old-node");
    fs::create_dir(&bin).unwrap();
    // A Node that refuses the options from the environment, as one would that no
    // longer knows them.
    crate::test_helpers::write_test_executable(
        &bin.join("npm"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 1; exit; fi\n\
             NODE_OPTIONS=\"$NODE_OPTIONS --no-such-option\" exec {} \"$@\"\n",
            tools.executable("npm").display()
        )
        .as_bytes(),
    )
    .unwrap();
    symlink(tools.executable("node"), bin.join("node")).unwrap();
    write(&f, "package.json", r#"{"name":"p","version":"1.0.0"}"#);
    write(
        &f,
        "package-lock.json",
        r#"{"name":"p","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"p","version":"1.0.0"}}}"#,
    );
    let tree = tracked_tree(&f.workspace);
    let fake = JavascriptTools::at(ToolchainRole::Tenant, tools.bun_dir(), &bin);
    let warnings = install(&f, &config, &fake, &tree);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("no-such-option"), "{warnings:?}");
    assert!(fs::symlink_metadata(f.workspace.join("node_modules")).is_err());
}
