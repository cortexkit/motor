//! Linux jobs are transient system services, not children with the daemon's UID.
//! The existing administrative sudo grant is used only by the trusted daemon;
//! no setuid helper, job sudo grant, or new privileged service is installed.
use crate::caller_path::JobTree;
use crate::remote_cache::transport::{self, Transport};
use crate::systemd::{path_bind as bind, path_word as word, plain_path};
use crate::{platform, workspace};
use motor_protocol::SiblingSnapshot;
use motor_winagent::pipestatus;
use sha2::Digest;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::{FromRawFd, IntoRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt},
            process::CommandExt,
        },
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;

mod cargo_fetch;
#[cfg(test)]
pub(crate) use cargo_fetch::cargo_prefetch_admission;
pub(crate) use cargo_fetch::cargo_prefetch_admission_with_warning;
mod cargo_lock;
pub(crate) mod cargo_overlay;
pub(crate) mod cargo_sources;
pub(crate) mod cross_compilers;
mod go_proxy;
pub(crate) use go_proxy::{set_go_proxy, GoSnapshot};
mod host_inputs;
mod hosts;
mod javascript_inputs;
mod javascript_install;
mod javascript_tools;
pub(crate) use javascript_install::{
    is_package_cache, let_setup_read_tools, remove_store, setup_account,
    Account as JavascriptAccount, JavascriptInstaller, CACHES, TRASHED_CACHE,
};
#[cfg(test)]
pub(crate) use javascript_tools::ToolchainRole;
pub(crate) use javascript_tools::{JavascriptTools, JOB_BUN_DIR};
pub(crate) mod pid_init;
mod pipeline;
pub(crate) mod readable;
mod target;

const USER: &str = "motor-job";
/// The job's /etc/hosts. `localhost` maps to IPv4 only, as on the build server
/// and Ubuntu: a client that tried ::1 first would be refused by servers that
/// listen on 127.0.0.1 alone.
const JOB_HOSTS: &str = "127.0.0.1\tlocalhost\n::1\tip6-localhost\tip6-loopback\n";

const CARGO_NET_OFFLINE: &str = "CARGO_NET_OFFLINE";

pub(crate) fn cargo_offline_environment(env: &mut BTreeMap<String, String>, network: bool) {
    if network {
        // Leave offline mode to the project's Cargo configuration.
        env.remove(CARGO_NET_OFFLINE);
    } else {
        env.insert(CARGO_NET_OFFLINE.into(), "true".into());
    }
}

fn checked(command: &mut Command) -> io::Result<()> {
    let output = crate::systemd::output(command)?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

/// The job account's numeric identity, which the Boat PID namespace init
/// applies in place of systemd's `User=` and `Group=`.
pub(crate) fn job_identity() -> io::Result<pid_init::JobIdentity> {
    pid_init::JobIdentity::resolve(USER)
}

pub(crate) fn validate_account() -> io::Result<()> {
    validate_identity(USER, account_uid(USER)?, account_groups(USER)?.as_deref())
}

fn account_uid(user: &str) -> io::Result<Option<u32>> {
    let output = crate::systemd::output(Command::new("/usr/bin/id").args(["-u", user]))?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().parse().ok())
        .flatten())
}

fn account_groups(user: &str) -> io::Result<Option<String>> {
    let output = crate::systemd::output(Command::new("/usr/bin/id").args(["-nG", user]))?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
}

fn validate_identity(user: &str, uid: Option<u32>, groups: Option<&str>) -> io::Result<()> {
    let uid = uid
        .ok_or_else(|| io::Error::other(format!("provision {user} before starting the runner")))?;
    if uid == 0 || uid == unsafe { libc::geteuid() } {
        return Err(io::Error::other(format!(
            "{user} must differ from root and the runner"
        )));
    }
    if groups.is_none_or(|groups| {
        groups.trim().is_empty()
            || groups
                .split_whitespace()
                .any(|g| ["sudo", "admin", "adm", "lxd", "docker"].contains(&g))
    }) {
        return Err(io::Error::other(format!(
            "{user} has an administrative or unknown group"
        )));
    }
    Ok(())
}

pub(crate) fn prepare_private_state(state: &Path) -> io::Result<()> {
    // chmod on an extended ACL only closes its mask. Remove latent group grants
    // before another named-user grant can recompute that mask and reopen them.
    // Default ACLs must not leak access to newly created private runner files.
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args([
                "-b",
                "-k",
                "-m",
                &format!("u:{USER}:--x,g::---,o::---,m::--x"),
                "--",
            ])
            .arg(state),
    )
}

/// Prepare the immutable host trees mounted into jobs. Existing entries get
/// access ACLs once at daemon startup; recursive default ACLs on every Cargo
/// cache directory let trusted Cargo fetches add readable content between jobs
/// without rescanning the shared trees before each launch.
pub(crate) fn prepare_shared_read_access(
    javascript: &JavascriptTools,
    cargo_home: Option<&Path>,
) -> io::Result<()> {
    let cargo_home = shared_cargo_home(cargo_home)?;
    let rustup_home = PathBuf::from(
        std::env::var_os("RUSTUP_HOME").ok_or_else(|| io::Error::other("RUSTUP_HOME unset"))?,
    );
    prepare_shared_read_access_from(&cargo_home, &rustup_home, Some(javascript.bun_dir()))
}

pub(crate) fn shared_cargo_home(configured: Option<&Path>) -> io::Result<PathBuf> {
    configured.map(Path::to_path_buf).map_or_else(
        || {
            host_inputs::environment("CARGO_HOME")
                .map(PathBuf::from)
                .ok_or_else(|| io::Error::other("CARGO_HOME unset"))
        },
        Ok,
    )
}

/// Image access control lists (ACLs) need `u:motor-job:rX,m::rX` on entries and
/// `d:u:motor-job:r-x,d:m::r-x` on directories. Masks may grant more, but must allow effective
/// read/search. Without an extended access ACL, group/other rX also suffices.
/// Source entries must not be owned by motor-job. Missing image ACLs are refused,
/// never rewritten through the overlay, which would copy all source files up.
pub(crate) fn prepare_job_vm_read_access(
    javascript: &JavascriptTools,
    home: &Path,
    image: &Path,
) -> io::Result<()> {
    let uid = account_uid(USER)?.ok_or_else(|| io::Error::other("motor-job account missing"))?;
    for layer in cargo_sources::layers(home, image) {
        // Image publication must provision its ACLs. Recursively granting them
        // through the merged mount would copy every crate onto each workspace.
        if !readable::already_readable(&layer.lower, uid, true) {
            return Err(io::Error::other(format!(
                "immutable Cargo source ACL check failed: {}; require u:motor-job:rX,m::rX (or group/other rX without an extended access ACL), and directory d:u:motor-job:r-x,d:m::r-x; masks must allow effective read/search and entries must not be owned by motor-job",
                layer.lower.display()
            )));
        }
        grant_read_only_tree(&layer.upper, true)?;
    }
    let rustup = PathBuf::from(
        std::env::var_os("RUSTUP_HOME").ok_or_else(|| io::Error::other("RUSTUP_HOME unset"))?,
    );
    grant_read_only_tree(&rustup, false)?;
    grant_read_only_tree(&home.join("bin"), false)?;
    grant_read_only_tree(javascript.bun_dir(), false)
}

pub(crate) fn prepare_shared_read_access_from(
    cargo_home: &Path,
    rustup_home: &Path,
    bun_bin: Option<&Path>,
) -> io::Result<()> {
    for name in ["registry", "git"] {
        let path = cargo_home.join(name);
        fs::create_dir_all(&path)?;
        grant_read_only_tree(&path, true)?;
    }
    grant_read_only_tree(rustup_home, false)?;
    grant_read_only_tree(&cargo_home.join("bin"), false)?;

    if let Some(bun) = bun_bin {
        if path_is_directory_without_following(bun)? {
            grant_read_only_tree(bun, false)?;
        }
    }
    Ok(())
}

fn path_is_directory_without_following(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::other(format!(
            "refusing shared read-only symlink: {}",
            path.display()
        ))),
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn grant_read_only_tree(path: &Path, inherit: bool) -> io::Result<()> {
    let _access = crate::tree_access::lock_for_setup(crate::caller_path::host(path))?;
    if !path_is_directory_without_following(path)? {
        return Err(io::Error::other(format!(
            "shared read-only directory is missing: {}",
            path.display()
        )));
    }
    let acl = format!("u:{USER}:rX");
    // Rewriting every ACL is the slow part of runner startup on a large tree,
    // and on a tenant VM's overlay it copies the whole toolchain into memory.
    // Skip it when the tree already gives this account read access.
    if let Some(uid) = account_uid(USER)? {
        if readable::already_readable(path, uid, inherit) {
            tracing::info!(path = %path.display(), user = USER, inherit, "shared tree already readable; ACL grant skipped");
            return Ok(());
        }
    }
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-R", "-P", "-m", &acl, "--"])
            .arg(path),
    )?;
    if inherit {
        // Every existing directory receives a read-only default ACL. `-P` on
        // find is essential: registry trees may contain untrusted symlinks.
        checked(
            Command::new("/usr/bin/find")
                .arg("-P")
                .arg(path)
                .args(["-type", "d", "-exec"])
                .args(crate::privilege::exec_words("/usr/bin/setfacl"))
                .args(["-P", "-d", "-m", &acl, "--", "{}", "+"]),
        )?;
    }
    Ok(())
}

/// Leaves the job account read and search access to a sibling snapshot tree,
/// and no write access through any ACL entry or mode bit. Unlike
/// `grant_read_only_tree`, this always rewrites the ACLs: that function
/// only adds a read grant, keeps any write grant already present, and skips
/// the grant entirely when mode bits allow reading, even on a 0666 entry.
/// Every extended entry, including default ACLs, is removed first, since
/// nothing adds content to a published snapshot. Group and other write bits
/// are then cleared: with no ACL left, the group bits are the owning group's
/// real permissions rather than an ACL mask. Last, the job account gets `rX`
/// and the mask caps every named and group entry at `rX`.
pub(crate) fn restrict_sibling_snapshot_access(path: &Path) -> io::Result<()> {
    if !path_is_directory_without_following(path)? {
        return Err(io::Error::other(format!(
            "sibling snapshot directory is missing: {}",
            path.display()
        )));
    }
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-R", "-P", "-b", "-k", "--"])
            .arg(path),
    )?;
    crate::sibling_snapshots::store::remove_group_and_other_write(path)?;
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-R", "-P", "-m", &format!("u:{USER}:rX,m::rX"), "--"])
            .arg(path),
    )
}

fn optional_regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::other(format!(
            "refusing JavaScript manifest or lockfile symlink: {}",
            path.display()
        ))),
        Ok(metadata) if !metadata.is_file() => Err(io::Error::other(format!(
            "JavaScript manifest or lockfile is not a regular file: {}",
            path.display()
        ))),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

use crate::javascript::{
    discover_javascript_installs, install_failure_warning, install_skipped_warning,
    is_workspace_member, leads_to_workspace_member, package_workspaces, pnpm_workspaces,
    JavascriptInstall,
};

fn javascript_git(workspace: &Path, args: &[&std::ffi::OsStr]) -> io::Result<Vec<u8>> {
    let output = crate::setup_control::output(
        Command::new("git")
            .arg("--no-optional-locks")
            .arg("-C")
            .arg(workspace)
            .args(args)
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_KEY_0")
            .env_remove("GIT_CONFIG_VALUE_0"),
    )?;
    if !output.status.success() {
        return Err(io::Error::other(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(output.stdout)
}

struct JavascriptObject {
    mode: String,
    kind: String,
    id: String,
}

struct JavascriptTree {
    paths: Vec<PathBuf>,
    /// Outermost tracked node_modules roots: excluded from discovery, but
    /// retained here so dependency cleanup cannot delete tracked content.
    tracked_node_modules: std::collections::BTreeSet<PathBuf>,
    objects: BTreeMap<PathBuf, JavascriptObject>,
    /// A manifest that can't be read or parsed holds an install failure, so an
    /// install that needs it is skipped. Any other error refuses the job.
    manifests: BTreeMap<PathBuf, io::Result<serde_json::Value>>,
    /// The text of each tracked `pnpm-workspace.yaml`, by its directory.
    pnpm_workspaces: BTreeMap<PathBuf, io::Result<String>>,
    /// The path at which the install sees this checkout, when that is not
    /// the checkout's own path: a sibling snapshot built in a temporary
    /// directory is installed as it will be seen, at the sibling's path.
    /// Local dependencies are then resolved against that path, and their
    /// symbolic links inside the snapshot, never on the host at that path.
    logical_root: Option<PathBuf>,
}

fn javascript_tracked_tree(workspace: &Path, tree: &str) -> io::Result<JavascriptTree> {
    use std::os::unix::ffi::OsStringExt;
    // The listing includes directory object IDs as well as blobs, so local
    // dependency subtrees need neither another Git traversal nor a process per
    // file.
    let entries = workspace::tree_entries(workspace, tree).map_err(|error| {
        // Git's "not a tree object" names no object, so say which tree and
        // which command; the checkout's host path stays out of the message.
        io::Error::new(
            error.kind(),
            format!(
                "list the tracked files of tree {tree}: `git ls-tree -r -t -z {tree}`: {}",
                error.to_string().trim_end()
            ),
        )
    })?;
    let mut objects = BTreeMap::new();
    // ls-tree lists children, not the root whose verified ID the caller supplied.
    objects.insert(
        PathBuf::new(),
        JavascriptObject {
            mode: "040000".into(),
            kind: "tree".into(),
            id: tree.into(),
        },
    );
    let mut paths = Vec::new();
    let mut manifests = BTreeMap::new();
    let mut pnpm_workspaces = BTreeMap::new();
    let mut tracked_node_modules = std::collections::BTreeSet::new();
    'entries: for entry in entries.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
        let tab = entry
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(|| io::Error::other("malformed JavaScript Git tree entry"))?;
        let header = std::str::from_utf8(&entry[..tab]).map_err(io::Error::other)?;
        let fields: Vec<_> = header.split_whitespace().collect();
        if fields.len() != 3 {
            return Err(io::Error::other("malformed JavaScript Git tree object"));
        }
        let path = PathBuf::from(std::ffi::OsString::from_vec(entry[tab + 1..].to_vec()));
        let mut prefix = PathBuf::new();
        for part in path.components() {
            prefix.push(part);
            if part.as_os_str() == "node_modules" {
                tracked_node_modules.insert(prefix);
                continue 'entries;
            }
        }
        let object = JavascriptObject {
            mode: fields[0].into(),
            kind: fields[1].into(),
            id: fields[2].into(),
        };
        if object.kind != "tree" {
            paths.push(path.clone());
        }
        // Read the materialized manifests before any install can alter the
        // checkout. Defer errors for manifests outside an install's inputs.
        let read = || {
            if !optional_regular_file(&workspace.join(&path))? {
                return Err(io::Error::other("tracked manifest is missing"));
            }
            fs::read(workspace.join(&path)).map_err(javascript_install_failure)
        };
        let unreadable = |error| javascript_install_failure(io::Error::other(error));
        match path.file_name().and_then(|name| name.to_str()) {
            Some("package.json") if object.kind == "blob" => {
                let manifest =
                    read().and_then(|bytes| serde_json::from_slice(&bytes).map_err(unreadable));
                manifests.insert(path.clone(), manifest);
            }
            Some("pnpm-workspace.yaml") if object.kind == "blob" => {
                let text = read().and_then(|bytes| {
                    String::from_utf8(bytes)
                        .map_err(|error| javascript_install_failure(io::Error::other(error)))
                });
                pnpm_workspaces.insert(path.parent().unwrap_or(Path::new("")).into(), text);
            }
            _ => {}
        }
        objects.insert(path, object);
    }
    Ok(JavascriptTree {
        paths,
        tracked_node_modules,
        objects,
        manifests,
        pnpm_workspaces,
        logical_root: None,
    })
}

#[cfg(test)]
fn javascript_tracked_paths(workspace: &Path, tree: &str) -> io::Result<Vec<PathBuf>> {
    Ok(javascript_tracked_tree(workspace, tree)?.paths)
}

#[cfg(test)]
fn prepare_javascript_dependencies(
    state: &Path,
    repository: &str,
    workspace: &Path,
    tree: &str,
    tools: &JavascriptTools,
) -> io::Result<JavascriptPreparation> {
    prepare_checkout_javascript(
        &JavascriptInstaller::Own,
        state,
        repository,
        workspace.into(),
        tree,
        tools,
    )
}

/// Installs the JavaScript dependencies of the checkout or sibling snapshot
/// `job_tree`, whose tracked files are those of `tree`. A confined package
/// manager sees the checkout at the path the caller knows, so local
/// dependencies are resolved against that path, inside the checkout.
fn prepare_checkout_javascript(
    installer: &JavascriptInstaller<'_>,
    state: &Path,
    repository: &str,
    job_tree: JobTree<'_>,
    tree: &str,
    tools: &JavascriptTools,
) -> io::Result<JavascriptPreparation> {
    let workspace = job_tree.host.as_path();
    let mut tracked = javascript_tracked_tree(workspace, tree)?;
    if !matches!(installer, JavascriptInstaller::Own) && workspace != job_tree.caller {
        tracked.logical_root = Some(job_tree.caller.to_path_buf());
    }
    prepare_javascript_advisory(
        workspace,
        repository,
        &tracked,
        tools,
        |install, command| {
            cache_javascript_install_via(
                installer, state, repository, job_tree, &tracked, install, command, tools,
            )
        },
    )
}

/// Expands to one embedded file of a committed JavaScript fixture:
/// `(path below the check workspace, contents, executable)`.
macro_rules! javascript_fixture_file {
    ($manager:literal, $path:literal, $executable:literal) => {
        (
            concat!($manager, "/", $path),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test-fixtures/javascript/",
                $manager,
                "/",
                $path
            )),
            $executable,
        )
    };
}

/// One offline locked install per supported lockfile kind (bun.lock,
/// package-lock.json, pnpm-lock.yaml), each with a local dependency and a
/// preinstall script that must not run. These are the committed fixtures the
/// real-manager tests install; they are embedded so an image can run the
/// check with nothing staged beside the runner.
const JAVASCRIPT_SETUP_FIXTURE: &[(&str, &str, bool)] = &[
    javascript_fixture_file!("bun", "package.json", false),
    javascript_fixture_file!("bun", "bun.lock", false),
    javascript_fixture_file!("bun", "vendor/fixture-dep/package.json", false),
    javascript_fixture_file!("bun", "vendor/fixture-dep/index.js", false),
    javascript_fixture_file!("bun", "vendor/fixture-dep/cli.js", true),
    javascript_fixture_file!("npm", "package.json", false),
    javascript_fixture_file!("npm", "package-lock.json", false),
    javascript_fixture_file!("npm", "vendor/fixture-dep/package.json", false),
    javascript_fixture_file!("npm", "vendor/fixture-dep/index.js", false),
    javascript_fixture_file!("npm", "vendor/fixture-dep/cli.js", true),
    javascript_fixture_file!("pnpm", "package.json", false),
    javascript_fixture_file!("pnpm", "pnpm-lock.yaml", false),
    javascript_fixture_file!("pnpm", "pnpm-workspace.yaml", false),
    javascript_fixture_file!("pnpm", "vendor/fixture-dep/package.json", false),
    javascript_fixture_file!("pnpm", "vendor/fixture-dep/index.js", false),
    javascript_fixture_file!("pnpm", "vendor/fixture-dep/cli.js", true),
];

/// Runs the runner's trusted JavaScript dependency setup with `tools` on the
/// embedded fixture, in a new directory `scratch`: the same discovery, tool
/// lookup, version probes, manager cache environment and locked install that
/// prepare a job's checkout. Only the install cache, which needs a reflink
/// filesystem, is left out. Returns one line per install naming the tool that
/// ran and how; any missing tool or failed install is an error naming it.
///
/// A root process installs in the confined unit, as a runner does. An image
/// build has no service manager that could start one, so there the tools run
/// directly. That is no way around the walls for a job: this function installs
/// Motor's own fixture and nothing else.
pub(crate) fn check_javascript_setup(
    config: &crate::engine::Config,
    scratch: &Path,
) -> io::Result<String> {
    let mut config = config.clone();
    let tools = JavascriptTools::for_config(&config);
    if unsafe { libc::geteuid() } == 0 && Path::new("/run/systemd/system").is_dir() {
        crate::privilege::run_helpers_directly_as_root()?;
        let account = setup_account()?;
        let_setup_read_tools(&tools, account)?;
        config.javascript_account = Some(account);
        // The fixture needs no network. A tenant VM without an attached tenant
        // has no resolver, which would refuse the unit.
        config.tenant_vm &= fs::metadata(crate::tenant::DNS_MARKER).is_ok();
    }
    check_javascript_setup_with(config, &tools, scratch)
}

fn check_javascript_setup_with(
    mut config: crate::engine::Config,
    tools: &JavascriptTools,
    scratch: &Path,
) -> io::Result<String> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir(scratch).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("create new check directory {}: {error}", scratch.display()),
        )
    })?;
    let scratch = fs::canonicalize(scratch)?;
    config.state_root = scratch.join("state");
    // The check doesn't know how much space this machine's runner keeps free.
    config.free_space_floor_bytes = 0;
    let (installer, how) = match config.javascript_account {
        Some(account) => (
            JavascriptInstaller::Confined {
                config: &config,
                account,
            },
            "as motor-setup, confined",
        ),
        None => (JavascriptInstaller::Own, "directly"),
    };
    let workspace = scratch.join("workspace");
    for (path, contents, executable) in JAVASCRIPT_SETUP_FIXTURE {
        let file = workspace.join(path);
        fs::create_dir_all(file.parent().expect("fixture files are in directories"))?;
        fs::write(&file, contents)?;
        if *executable {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
        }
    }
    checked(Command::new("git").args(["init", "-q"]).arg(&workspace))?;
    checked(
        Command::new("git")
            .arg("-C")
            .arg(&workspace)
            .args(["add", "-f", "."]),
    )?;
    let tree = workspace::git(&workspace, &["write-tree"])?;
    let tracked = javascript_tracked_tree(&workspace, &tree)?;
    let caches = scratch.join("manager-caches");
    let mut report = Vec::new();
    prepare_javascript_with(&workspace, &tracked.paths, tools, |install, command| {
        let (manager_version, _) = installer.versions(command, install, tools)?;
        let manager = javascript_manager(install.lockfile);
        let cache = caches.join(manager);
        fs::create_dir_all(&cache)?;
        let store = installer.prepare_store(&cache)?;
        javascript_manager_cache_command(command, manager, &store);
        let directory = workspace.join(&install.directory);
        let lockfile = install.directory.join(install.lockfile);
        run_javascript_install_via(
            &directory,
            manager,
            &lockfile.to_string_lossy(),
            command,
            |command| {
                let tree = JobTree::from(workspace.as_path());
                installer.install(tree, &tracked, install, command, &cache)
            },
        )?;
        if !directory
            .join("node_modules/fixture-dep/index.js")
            .is_file()
        {
            return Err(io::Error::other(
                "the locked install did not install the fixture's local dependency",
            ));
        }
        if directory.join("lifecycle-ran").exists() {
            return Err(io::Error::other("the fixture's preinstall script ran"));
        }
        report.push(format!(
            "{}: {} {} ({how})",
            lockfile.display(),
            Path::new(command.get_program()).display(),
            String::from_utf8_lossy(&manager_version).trim()
        ));
        Ok(())
    })?;
    if report.len() != 3 {
        return Err(io::Error::other(format!(
            "expected 3 locked installs, ran {}",
            report.len()
        )));
    }
    Ok(report.join("\n"))
}

/// Installs the JavaScript dependencies of a sibling snapshot being built
/// at `snapshot`, for the sibling whose canonical path is `path`. The install
/// sees the snapshot as jobs will: each package manager runs in a helper unit
/// that shows the snapshot at `path`, and local dependencies are checked and
/// resolved against `path` inside the snapshot. The host checkout at `path`,
/// which may be that repository's own workspace at another commit, is never
/// read. The install cache is keyed by `path`, as for an in-place sibling.
pub(crate) fn prepare_snapshot_javascript(
    config: &crate::engine::Config,
    path: &Path,
    snapshot: &Path,
    tree: &str,
) -> io::Result<Vec<String>> {
    let repository = path
        .to_str()
        .ok_or_else(|| io::Error::other("non-UTF-8 sibling path"))?;
    let installer = match JavascriptInstaller::for_config(config)? {
        JavascriptInstaller::Own => JavascriptInstaller::OwnUnit(config),
        installer => installer,
    };
    prepare_checkout_javascript(
        &installer,
        &config.state_dir(),
        repository,
        JobTree::new(snapshot, path),
        tree,
        &JavascriptTools::for_config(config),
    )
    .map(|prepared| prepared.warnings)
}

#[derive(Default, Debug)]
struct JavascriptPreparation {
    directories: Vec<PathBuf>,
    warnings: Vec<String>,
}

#[derive(Debug)]
struct JavascriptInstallFailure {
    message: String,
    /// Whether the package manager may have run, and so changed files.
    started: bool,
}

impl std::fmt::Display for JavascriptInstallFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(formatter)
    }
}

impl std::error::Error for JavascriptInstallFailure {}

pub(crate) fn javascript_install_failure(error: io::Error) -> io::Error {
    install_failure(error, true)
}

/// A failure while an install was prepared, before anything could change a file.
fn unstarted_install_failure(error: io::Error) -> io::Error {
    install_failure(error, false)
}

fn install_failure(error: io::Error, started: bool) -> io::Error {
    let message = error.to_string();
    io::Error::new(error.kind(), JavascriptInstallFailure { message, started })
}

/// For an install failure, whether the package manager may have run.
fn failed_install_started(error: &io::Error) -> Option<bool> {
    let failure = error
        .get_ref()?
        .downcast_ref::<JavascriptInstallFailure>()?;
    Some(failure.started)
}

fn is_javascript_install_failure(error: &io::Error) -> bool {
    failed_install_started(error).is_some()
}

fn prepare_javascript_advisory(
    workspace: &Path,
    repository: &str,
    tracked: &JavascriptTree,
    tools: &JavascriptTools,
    mut install: impl FnMut(&JavascriptInstall, &mut Command) -> io::Result<()>,
) -> io::Result<JavascriptPreparation> {
    let found = discover_javascript_installs(&tracked.paths);
    let mut prepared = JavascriptPreparation::default();
    for skip in found.skipped {
        prepared
            .warnings
            .push(install_skipped_warning(repository, &skip.file, skip.reason));
    }
    let mut installed: Vec<JavascriptInstall> = Vec::new();
    for entry in found.installs {
        // Only an unreadable manifest and the manager's absence or failure are
        // advisory: jobs can read sources without dependencies. Validate
        // tracked inputs and containment even when the manager is missing;
        // unsafe layouts and a cleanup that cannot remove partial dependencies
        // must still refuse.
        validate_javascript_install(workspace, &entry)?;
        // The outer projects come first.
        if installed
            .iter()
            .any(|outer| javascript_inputs::installed_with(workspace, tracked, outer, &entry))
        {
            prepared.directories.push(entry.directory);
            continue;
        }
        let inputs = match javascript_cache_inputs(workspace, tracked, &entry) {
            Err(error) if !is_javascript_install_failure(&error) => return Err(error),
            inputs => inputs,
        };
        let attempted = inputs.is_ok();
        remove_javascript_node_modules(workspace, tracked, &entry)?;
        let result = inputs
            .and_then(|_| javascript_install_command(workspace, &entry, tools))
            .and_then(|mut command| install(&entry, &mut command));
        let succeeded = result.is_ok();
        match result {
            Ok(()) => {}
            Err(error) if is_javascript_install_failure(&error) => {
                // Cleanup preserves tracked node_modules content. Without a
                // pristine copy to restore it from, keep refusing a failed
                // install that could have modified that tracked content.
                if attempted
                    && failed_install_started(&error) == Some(true)
                    && std::iter::once(entry.directory.clone())
                        .chain(javascript_member_directories(tracked, &entry))
                        .any(|directory| {
                            tracked
                                .tracked_node_modules
                                .contains(&directory.join("node_modules"))
                        })
                {
                    return Err(error);
                }
                remove_javascript_node_modules(workspace, tracked, &entry)?;
                prepared.warnings.push(install_failure_warning(
                    repository,
                    &entry.directory.join(entry.lockfile),
                    &error.to_string(),
                ));
            }
            Err(error) => return Err(error),
        }
        raise_javascript_directory_times(workspace, tracked, &entry)?;
        prepared.directories.push(entry.directory.clone());
        if succeeded {
            installed.push(entry);
        }
    }
    Ok(prepared)
}

fn raise_javascript_directory_times(
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let root = crate::caller_path::owner::directory(workspace)?;
    for (path, object) in &tracked.objects {
        if object.kind != "tree" || !path.starts_with(&install.directory) {
            continue;
        }
        let directory = crate::caller_path::owner::directory_at(&root, path)?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe {
            libc::fstatat(
                directory.as_raw_fd(),
                c"node_modules".as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                continue;
            }
            return Err(error);
        }
        // Cached dependency trees can carry old times. A tracked parent must
        // advertise preparation's new contents to directory-watching scripts.
        let time = std::time::SystemTime::now().max(directory.metadata()?.modified()?);
        directory.set_times(fs::FileTimes::new().set_modified(time))?;
    }
    Ok(())
}

fn prepare_javascript_checkouts(
    workspace: &Path,
    repository: &str,
    tree: &str,
    siblings: &[SiblingSnapshot],
    mut prepare: impl FnMut(&Path, &str, &str) -> io::Result<JavascriptPreparation>,
) -> io::Result<JavascriptPreparation> {
    let mut workspace_prepared = prepare(workspace, repository, tree)?;
    for sibling in siblings {
        let prepared = prepare(
            crate::caller_path::sibling(sibling).host.as_path(),
            crate::caller_path::sibling(sibling).caller.text(),
            &sibling.tree_hash,
        )?;
        workspace_prepared.warnings.extend(prepared.warnings);
    }
    // Sibling installs are outside the workspace's change scan.
    Ok(workspace_prepared)
}

fn prepare_javascript_with(
    workspace: &Path,
    paths: &[PathBuf],
    tools: &JavascriptTools,
    mut install: impl FnMut(&JavascriptInstall, &mut Command) -> io::Result<()>,
) -> io::Result<Vec<PathBuf>> {
    let installs = discover_javascript_installs(paths).installs;
    for entry in &installs {
        let result = javascript_install_command(workspace, entry, tools)
            .and_then(|mut command| install(entry, &mut command));
        result.map_err(|error| {
            io::Error::other(format!(
                "JavaScript setup in directory {} using {}: {error}",
                if entry.directory.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    &entry.directory
                }
                .display(),
                entry.directory.join(entry.lockfile).display()
            ))
        })?;
    }
    Ok(installs.into_iter().map(|entry| entry.directory).collect())
}

fn javascript_manager(lockfile: &str) -> &'static str {
    match lockfile {
        "bun.lock" | "bun.lockb" => "bun",
        "package-lock.json" => "npm",
        "pnpm-lock.yaml" => "pnpm",
        _ => unreachable!("discovery selects only supported lockfiles"),
    }
}

fn javascript_install_command(
    workspace: &Path,
    install: &JavascriptInstall,
    tools: &JavascriptTools,
) -> io::Result<Command> {
    validate_javascript_install(workspace, install)?;
    let directory = workspace.join(&install.directory);
    let manager = javascript_manager(install.lockfile);
    let mut command = Command::new(tools.require(manager).map_err(javascript_install_failure)?);
    // npm and pnpm run on Node; name the configured path rather than letting
    // `env node` fail inside the manager.
    if manager != "bun" {
        tools.require("node").map_err(javascript_install_failure)?;
    }
    if manager == "npm" {
        command.args(["ci", "--ignore-scripts"]);
    } else {
        command.args(["install", "--frozen-lockfile", "--ignore-scripts"]);
    }
    if manager == "pnpm" {
        // pnpm loads the project's pnpmfile as code even without scripts.
        command.arg("--ignore-pnpmfile");
    }
    command
        .current_dir(directory)
        .env("PATH", tools.search_path());
    Ok(command)
}

fn validate_javascript_install(workspace: &Path, install: &JavascriptInstall) -> io::Result<()> {
    let directory = workspace.join(&install.directory);
    for name in ["package.json", install.lockfile] {
        if !optional_regular_file(&directory.join(name))? {
            return Err(io::Error::other(format!(
                "tracked JavaScript input is missing: {}",
                install.directory.join(name).display()
            )));
        }
    }
    let node_modules = directory.join("node_modules");
    match fs::symlink_metadata(&node_modules) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(io::Error::other(format!(
                "workspace {} has a non-directory node_modules entry",
                directory.display()
            )))
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

/// For the sibling snapshot key: the `--version` output of each JavaScript
/// package manager (bun, npm, pnpm) at its configured location, by manager
/// name, and of Node. A manager that is missing or fails is left out and a
/// missing Node gives empty output, so installing one changes the key without
/// making snapshot setup fail here; an install that needs it still fails as it
/// does today.
pub(crate) fn javascript_runner_versions(
    tools: &JavascriptTools,
) -> (BTreeMap<String, Vec<u8>>, Vec<u8>) {
    let version = |executable: PathBuf| {
        crate::setup_control::output(
            Command::new(executable)
                .arg("--version")
                .env("PATH", tools.search_path())
                .stdin(Stdio::null()),
        )
        .ok()
        .filter(|output| output.status.success())
        .map(|output| output.stdout)
    };
    let managers = ["bun", "npm", "pnpm"]
        .into_iter()
        .filter_map(|manager| {
            version(tools.executable(manager)).map(|output| (manager.to_string(), output))
        })
        .collect();
    let node = version(tools.executable("node")).unwrap_or_default();
    (managers, node)
}

fn javascript_version(command: &Command, executable: &std::ffi::OsStr) -> io::Result<Vec<u8>> {
    let mut version = Command::new(executable);
    version.arg("--version");
    if let Some(directory) = command.get_current_dir() {
        version.current_dir(directory);
    }
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => {
                version.env(name, value);
            }
            None => {
                version.env_remove(name);
            }
        }
    }
    let output = crate::setup_control::output(&mut version).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::other(format!(
                "{} not installed: {error}",
                executable.to_string_lossy()
            ))
        } else {
            error
        }
    })?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "cannot read {} --version: {}",
            executable.to_string_lossy(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(output.stdout)
}

fn javascript_local_specs<'a>(value: &'a serde_json::Value, specs: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(spec)
            if ["file:", "link:", "portal:"]
                .iter()
                .any(|prefix| spec.starts_with(prefix)) =>
        {
            specs.push(spec)
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                javascript_local_specs(value, specs);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                javascript_local_specs(value, specs);
            }
        }
        _ => {}
    }
}

fn javascript_local_dependency(
    workspace: &Path,
    tracked: &JavascriptTree,
    manifest: &Path,
    spec: &str,
) -> io::Result<Vec<PathBuf>> {
    let refuse = |reason: &str| {
        io::Error::other(format!(
            "JavaScript manifest {} has local dependency {spec:?}: {reason}",
            manifest.display()
        ))
    };
    let target = Path::new(spec.split_once(':').expect("local dependency scheme").1);
    let root = tracked.logical_root.as_deref().unwrap_or(workspace);
    let (base, target) = if target.is_absolute() {
        (
            Path::new(""),
            target
                .strip_prefix(root)
                .map_err(|_| refuse("path resolves outside the repository"))?,
        )
    } else {
        (manifest.parent().unwrap_or(Path::new("")), target)
    };
    let mut relative = base.to_path_buf();
    for component in target.components() {
        match component {
            Component::Normal(name) => relative.push(name),
            Component::CurDir => {}
            Component::ParentDir if relative.pop() => {}
            _ => return Err(refuse("path resolves outside the repository")),
        }
    }
    let object = tracked
        .objects
        .get(&relative)
        .ok_or_else(|| refuse("path is not tracked in the job tree"))?;
    if !matches!(object.kind.as_str(), "blob" | "tree") {
        return Err(refuse(
            "path has no tracked file or directory content in the job tree",
        ));
    }
    // A tracked symlink must not turn an apparently local reference into an
    // unkeyed dependency outside the checkout, or into an untracked target.
    let resolved = if let Some(logical) = &tracked.logical_root {
        resolve_within(workspace, logical, &relative)
            .map_err(|error| refuse(&format!("cannot resolve tracked path: {error}")))?
            .ok_or_else(|| refuse("path resolves outside the repository"))?
    } else {
        let canonical = workspace
            .join(&relative)
            .canonicalize()
            .map_err(|error| refuse(&format!("cannot resolve tracked path: {error}")))?;
        let root = workspace.canonicalize()?;
        canonical
            .strip_prefix(root)
            .map_err(|_| refuse("path resolves outside the repository"))?
            .to_path_buf()
    };
    let resolved_object = tracked
        .objects
        .get(&resolved)
        .ok_or_else(|| refuse("resolved path is not tracked in the job tree"))?;
    if !matches!(resolved_object.kind.as_str(), "blob" | "tree") {
        return Err(refuse(
            "resolved path has no tracked file or directory content in the job tree",
        ));
    }
    Ok(vec![relative, resolved])
}

/// Resolves the symbolic links in `relative` inside the checkout at `root`,
/// which the install sees at `logical`, and returns the resolved path
/// relative to the checkout, or `None` when it leads outside it. An absolute
/// link target counts as inside only when it lies under `logical`, and is
/// then followed inside `root`: nothing outside `root` is ever read, so a
/// different checkout on the host at `logical` cannot change the answer.
fn resolve_within(root: &Path, logical: &Path, relative: &Path) -> io::Result<Option<PathBuf>> {
    use std::collections::VecDeque;
    /// The kernel's limit on links followed in one path lookup.
    const MAX_LINKS: usize = 40;
    /// Queues the components of `path` ahead of the pending ones. Refuses
    /// a path with a root, which only an absolute link target can have.
    fn push(pending: &mut VecDeque<std::ffi::OsString>, path: &Path) -> bool {
        let mut parts = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(name) => parts.push(name.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir => parts.push("..".into()),
                Component::RootDir | Component::Prefix(_) => return false,
            }
        }
        for part in parts.into_iter().rev() {
            pending.push_front(part);
        }
        true
    }
    let mut pending: VecDeque<std::ffi::OsString> = VecDeque::new();
    if !push(&mut pending, relative) {
        return Ok(None);
    }
    let mut resolved = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        if part == ".." {
            if !resolved.pop() {
                return Ok(None);
            }
            continue;
        }
        let candidate = root.join(&resolved).join(&part);
        if !fs::symlink_metadata(&candidate)?.file_type().is_symlink() {
            resolved.push(part);
            continue;
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(io::Error::other("too many levels of symbolic links"));
        }
        let target = fs::read_link(&candidate)?;
        let target = if target.is_absolute() {
            let Ok(inside) = target.strip_prefix(logical) else {
                return Ok(None);
            };
            resolved = PathBuf::new();
            inside.to_path_buf()
        } else {
            target
        };
        if !push(&mut pending, &target) {
            return Ok(None);
        }
    }
    Ok(Some(resolved))
}

fn javascript_cache_key(
    workspace: &Path,
    repository: &str,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
    manager_version: &[u8],
    node_version: &[u8],
) -> io::Result<String> {
    fn field(hash: &mut sha2::Sha256, bytes: &[u8]) {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let mut hash = sha2::Sha256::new();
    // Entries up to v4 were installed from a package store that all commits of a
    // repository shared, so one commit could leave changed packages for another.
    // The new key domain prevents restoring those entries.
    field(&mut hash, b"motor-javascript-install-v5");
    field(&mut hash, repository.as_bytes());
    field(&mut hash, javascript_manager(install.lockfile).as_bytes());
    field(&mut hash, manager_version);
    field(&mut hash, node_version);
    field(&mut hash, std::env::consts::OS.as_bytes());
    field(&mut hash, std::env::consts::ARCH.as_bytes());
    field(&mut hash, install.lockfile.as_bytes());
    for path in javascript_cache_inputs(workspace, tracked, install)? {
        let object = &tracked.objects[&path];
        field(&mut hash, path.as_os_str().as_bytes());
        field(&mut hash, object.mode.as_bytes());
        field(&mut hash, object.kind.as_bytes());
        field(&mut hash, object.id.as_bytes());
    }
    for (name, value) in javascript_selection_environment() {
        field(&mut hash, name.as_bytes());
        field(&mut hash, value.as_bytes());
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// The daemon's environment variables that can change which JavaScript
/// dependencies an install selects, sorted by name. Daemon configuration can
/// affect dependency selection even with an identical lockfile (for example
/// NODE_ENV or npm_config_omit). Cache locations are controlled by the runner
/// and are not dependency-selection inputs. Both the install cache key and the
/// sibling snapshot key hash this list, so the two change together.
pub(crate) fn javascript_selection_environment() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut environment: Vec<_> = std::env::vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            !javascript_cache_variable(&name)
                && ["NPM_CONFIG_", "BUN_", "PNPM_", "NODE_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .collect();
    environment.sort();
    environment
}

/// Names the manifest in the error stored for it, and keeps whether the error
/// skips the install or refuses the job.
fn javascript_manifest_error(path: &Path, error: &io::Error) -> io::Error {
    let named = io::Error::other(format!("JavaScript manifest {}: {error}", path.display()));
    if is_javascript_install_failure(error) {
        javascript_install_failure(named)
    } else {
        named
    }
}

/// Where a tracked link leads, for anything that follows it.
enum LinkedFolder {
    /// To a file or to nothing.
    None,
    /// To this folder of the checkout.
    Inside(PathBuf),
    Outside,
}

fn linked_folder(
    workspace: &Path,
    tracked: &JavascriptTree,
    link: &Path,
) -> io::Result<LinkedFolder> {
    let resolved = if let Some(logical) = &tracked.logical_root {
        // A link out of the checkout is never looked at here, because the
        // install sees other files at that place.
        match resolve_within(workspace, logical, link) {
            Ok(resolved) => resolved,
            Err(_) => return Ok(LinkedFolder::None),
        }
    } else {
        match workspace.join(link).canonicalize() {
            Ok(target) if target.is_dir() => target
                .strip_prefix(workspace.canonicalize()?)
                .ok()
                .map(Path::to_path_buf),
            _ => return Ok(LinkedFolder::None),
        }
    };
    Ok(match resolved {
        None => LinkedFolder::Outside,
        Some(folder) if workspace.join(&folder).is_dir() => LinkedFolder::Inside(folder),
        Some(_) => LinkedFolder::None,
    })
}

/// Package managers follow links when they look for workspace members, but a
/// manifest is tracked at the place the link leads to, so its checks would be
/// missed. A link there to a folder with packages skips the install, and one
/// that leaves the checkout refuses the job.
fn check_member_links(
    workspace: &Path,
    tracked: &JavascriptTree,
    base: &Path,
    members: &[String],
) -> io::Result<()> {
    let is_link = |object: &JavascriptObject| object.mode == "120000";
    for (link, object) in &tracked.objects {
        if !is_link(object) || !leads_to_workspace_member(members, base, link) {
            continue;
        }
        let folder = match linked_folder(workspace, tracked, link)? {
            LinkedFolder::None => continue,
            LinkedFolder::Outside => {
                return Err(io::Error::other(format!(
                    "JavaScript workspace members are looked for behind the link {}, which leads out of the checkout",
                    link.display()
                )))
            }
            LinkedFolder::Inside(folder) => folder,
        };
        // What isn't listed, such as tracked node_modules, can hold anything.
        let mut has_packages = !tracked.objects.contains_key(&folder);
        for (path, object) in tracked
            .objects
            .range(folder.clone()..)
            .take_while(|(path, _)| path.starts_with(&folder))
        {
            has_packages |= matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("package.json" | "package.yaml" | "package.json5")
            ) || (is_link(object)
                && !matches!(linked_folder(workspace, tracked, path)?, LinkedFolder::None));
        }
        if has_packages {
            return Err(javascript_install_failure(io::Error::other(format!(
                "workspace members are looked for behind the link {}, which Motor doesn't follow; list the folder it leads to instead",
                link.display()
            ))));
        }
    }
    Ok(())
}

/// The tracked `package.json` files that take part in an install before local
/// dependencies are followed: the project's own, its workspace members', and
/// that of an enclosing workspace that lists the project. The rest of the
/// checkout, such as test fixtures, can hold manifests no package manager reads.
fn javascript_participants(
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> io::Result<Vec<PathBuf>> {
    let pnpm = javascript_manager(install.lockfile) == "pnpm";
    let patterns = |directory: &Path| -> io::Result<Vec<String>> {
        if pnpm {
            return match tracked.pnpm_workspaces.get(directory) {
                Some(Ok(text)) => Ok(pnpm_workspaces(text)),
                Some(Err(error)) => Err(javascript_manifest_error(
                    &directory.join("pnpm-workspace.yaml"),
                    error,
                )),
                None => Ok(Vec::new()),
            };
        }
        let manifest = directory.join("package.json");
        match tracked.manifests.get(&manifest) {
            Some(Ok(value)) => Ok(package_workspaces(value)),
            Some(Err(error)) => Err(javascript_manifest_error(&manifest, error)),
            None => Ok(Vec::new()),
        }
    };
    let mut participants = vec![install.directory.join("package.json")];
    let members = patterns(&install.directory)?;
    check_member_links(workspace, tracked, &install.directory, &members)?;
    for manifest in tracked.manifests.keys() {
        let directory = manifest.parent().unwrap_or(Path::new(""));
        if is_workspace_member(&members, &install.directory, directory, false) {
            participants.push(manifest.clone());
        }
    }
    for directory in install.directory.ancestors().skip(1) {
        // One that Motor can't read may still declare a workspace: Bun accepts
        // comments and trailing commas in a package.json.
        let listed =
            is_workspace_member(&patterns(directory)?, directory, &install.directory, false);
        let manifest = directory.join("package.json");
        if listed && tracked.manifests.contains_key(&manifest) {
            participants.push(manifest);
        }
    }
    Ok(participants)
}

fn javascript_cache_inputs(
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> io::Result<BTreeSet<PathBuf>> {
    let mut inputs = javascript_inputs::steering_files(workspace, tracked, install);
    if !javascript_inputs::unread_members(tracked, install).is_empty() {
        // Any file can be a local dependency of theirs, so the whole tree counts.
        inputs.insert(PathBuf::new());
    }
    let mut pending = javascript_participants(workspace, tracked, install)?;
    inputs.extend(pending.iter().cloned());
    let mut visited = std::collections::BTreeSet::new();
    // Local packages can refer to siblings outside their own subtree. Follow
    // their manifests too, and visit each path once so dependency cycles finish.
    while let Some(path) = pending.pop() {
        if !visited.insert(path.clone()) {
            continue;
        }
        let manifest = tracked
            .manifests
            .get(&path)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "JavaScript manifest {} is not a tracked regular file",
                    path.display()
                ))
            })?
            .as_ref()
            .map_err(|error| javascript_manifest_error(&path, error))?;
        inputs.extend(javascript_inputs::patches(
            workspace, tracked, install, &path, manifest,
        )?);
        let mut specs = Vec::new();
        for section in [
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
            "overrides",
            "resolutions",
        ] {
            if let Some(value) = manifest.get(section) {
                javascript_local_specs(value, &mut specs);
            }
        }
        for spec in specs {
            for dependency in javascript_local_dependency(workspace, tracked, &path, spec)? {
                if tracked.objects[&dependency].kind == "tree" {
                    let manifest = dependency.join("package.json");
                    if tracked.objects.contains_key(&manifest) {
                        inputs.insert(manifest.clone());
                        if !visited.contains(&manifest) {
                            pending.push(manifest);
                        }
                    }
                }
                inputs.insert(dependency);
            }
        }
    }
    Ok(inputs)
}

fn javascript_cache_variable(name: &str) -> bool {
    matches!(
        name.replace('-', "_").as_str(),
        "BUN_INSTALL"
            | "BUN_INSTALL_CACHE_DIR"
            | "BUN_INSTALL_GLOBAL_DIR"
            | "BUN_INSTALL_BIN"
            | "XDG_CACHE_HOME"
            | "XDG_DATA_HOME"
            | "PNPM_HOME"
            | "NPM_CONFIG_CACHE"
            | "NPM_CONFIG_STORE_DIR"
            | "NPM_CONFIG_CACHE_DIR"
            | "PNPM_CONFIG_STORE_DIR"
            | "PNPM_CONFIG_CACHE_DIR"
    )
}

/// The name of the package store for the install with the key `install`. Bun and
/// pnpm don't notice a changed file in their store, so a commit that got a
/// program to run in its install could change what later ones install. A store
/// is therefore used again only for exactly the same inputs.
fn javascript_manager_cache_key(repository: &str, manager: &str, install: &str) -> String {
    workspace::name(
        &serde_json::to_string(&(
            // Older stores belong to the runner's account or were shared by all
            // commits. The disk clean-up removes them.
            "motor-javascript-manager-v3",
            repository,
            manager,
            install,
        ))
        .expect("cache identity serialization"),
    )
}

fn javascript_manager_cache_command(command: &mut Command, manager: &str, cache: &Path) {
    // Clear both the daemon's environment and child-only overrides before
    // selecting cache locations. HOME also confines manager-specific fallbacks.
    let names: std::collections::BTreeSet<_> = std::env::vars_os()
        .map(|(name, _)| name)
        .chain(command.get_envs().map(|(name, _)| name.to_os_string()))
        .collect();
    for name in names {
        if javascript_cache_variable(&name.to_string_lossy().to_ascii_uppercase()) {
            command.env_remove(name);
        }
    }
    command
        .env("HOME", cache.join("home"))
        .env("XDG_CACHE_HOME", cache.join("xdg-cache"))
        .env("XDG_DATA_HOME", cache.join("xdg-data"))
        .env("BUN_INSTALL_CACHE_DIR", cache.join("bun"))
        .env("npm_config_cache", cache.join("npm"));
    match manager {
        "bun" => {
            command.arg("--cache-dir").arg(cache.join("bun"));
        }
        "npm" => {
            command.arg("--cache").arg(cache.join("npm"));
        }
        _ => {
            command
                .arg("--store-dir")
                .arg(cache.join("pnpm-store"))
                .arg("--cache-dir")
                .arg(cache.join("xdg-cache/pnpm"));
        }
    }
}

#[cfg(test)]
fn cache_javascript_install(
    state: &Path,
    repository: &str,
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
    command: &mut Command,
    tools: &JavascriptTools,
) -> io::Result<()> {
    cache_javascript_install_via(
        &JavascriptInstaller::Own,
        state,
        repository,
        workspace.into(),
        tracked,
        install,
        command,
        tools,
    )
}

/// The manager's and Node's `--version` output that key an install's cache
/// entry. Bun installs do not run Node, so their Node version is empty.
fn javascript_install_versions(
    command: &Command,
    install: &JavascriptInstall,
    tools: &JavascriptTools,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let manager_version =
        javascript_version(command, command.get_program()).map_err(javascript_install_failure)?;
    let node_version = if javascript_manager(install.lockfile) == "bun" {
        Vec::new()
    } else {
        javascript_version(
            command,
            tools
                .require("node")
                .map_err(javascript_install_failure)?
                .as_os_str(),
        )
        .map_err(javascript_install_failure)?
    };
    Ok((manager_version, node_version))
}

/// Restores the `node_modules` of `install` from the cache, or has `installer`
/// run the package manager when the cache has no entry.
#[allow(clippy::too_many_arguments)]
fn cache_javascript_install_via(
    installer: &JavascriptInstaller<'_>,
    state: &Path,
    repository: &str,
    job_tree: JobTree<'_>,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
    command: &mut Command,
    tools: &JavascriptTools,
) -> io::Result<()> {
    let workspace = job_tree.host.as_path();
    let (manager_version, node_version) = installer.versions(command, install, tools)?;
    let key = javascript_cache_key(
        workspace,
        repository,
        tracked,
        install,
        &manager_version,
        &node_version,
    )?;
    // Jobs with the same tracked tree reuse their checkout, including anything
    // they installed themselves. Clear root and member dependencies before a
    // cache restore or locked install so neither can reuse those leftover bytes.
    remove_javascript_node_modules(workspace, tracked, install)?;
    let lock = platform::javascript_cache_lock(state, &key)?;
    lock.lock_for_setup()?;
    let cache = state.join("js-installs");
    fs::create_dir_all(&cache)?;
    let entry = cache.join(&key);
    let modules = workspace.join(&install.directory).join("node_modules");
    // Restoring a cached root replaces its whole tree. A repository that tracks
    // files there must keep its existing tree and run the manager instead.
    let root_has_tracked_modules = tracked
        .tracked_node_modules
        .contains(&install.directory.join("node_modules"));
    if entry.is_dir() && !root_has_tracked_modules {
        platform::clone_target(&entry.join("node_modules"), &modules)?;
        File::open(&entry)?
            .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::now()))?;
        return Ok(());
    }
    let manager = javascript_manager(install.lockfile);
    let manager_key = javascript_manager_cache_key(repository, manager, &key);
    let manager_lock = platform::javascript_cache_lock(state, &manager_key)?;
    manager_lock.lock_for_setup()?;
    let manager_cache = state.join(javascript_install::CACHES).join(&manager_key);
    fs::create_dir_all(&manager_cache)?;
    let store = installer.prepare_store(&manager_cache)?;
    record_javascript_cache_owner(&manager_cache, repository)?;
    File::open(&manager_cache)?
        .set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::now()))?;
    javascript_manager_cache_command(command, manager, &store);
    run_javascript_install_via(
        &workspace.join(&install.directory),
        javascript_manager(install.lockfile),
        &install.directory.join(install.lockfile).to_string_lossy(),
        command,
        |command| installer.install(job_tree, tracked, install, command, &manager_cache),
    )?;
    // A workspace install can also write node_modules inside member packages
    // (bun's isolated linker, pnpm, npm version conflicts), but a cache entry
    // stores only <dir>/node_modules. Caching such an install would give later
    // jobs members without their dependencies, so it is not cached and runs
    // fresh in every job. Its package store stays for them.
    if root_has_tracked_modules
        || javascript_install_wrote_member_modules(workspace, tracked, install)
    {
        return Ok(());
    }
    // Managers may omit node_modules entirely for a dependency-free package.
    // An empty tree is still a successful install and can be reused.
    fs::create_dir_all(&modules)?;
    struct TemporaryEntry(PathBuf);
    impl Drop for TemporaryEntry {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let temporary = TemporaryEntry(cache.join(format!("{key}.{}.tmp", Uuid::now_v7())));
    fs::create_dir(&temporary.0)?;
    record_javascript_cache_owner(&temporary.0, repository)?;
    platform::clone_target(&modules, &temporary.0.join("node_modules"))?;
    fs::rename(&temporary.0, &entry)?;
    // From now on the entry answers for these inputs, so nothing needs the store.
    if let Err(error) = javascript_install::remove_store(&manager_cache) {
        tracing::warn!(path = %manager_cache.display(), %error, "cannot remove a package store that isn't needed any more");
    }
    Ok(())
}

/// Names the repository whose install created a cache entry, so the entry is
/// retired with that repository's mirror. Entries made before this marker
/// existed carry none and are left to disk-pressure eviction.
fn record_javascript_cache_owner(entry: &Path, repository: &str) -> io::Result<()> {
    let marker = entry.join(workspace::JAVASCRIPT_CACHE_OWNER);
    if !marker.exists() {
        fs::write(marker, workspace::name(repository))?;
    }
    Ok(())
}

fn javascript_member_directories(
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> std::collections::BTreeSet<PathBuf> {
    let mut directories = std::collections::BTreeSet::new();
    for path in &tracked.paths {
        let Ok(relative) = path.strip_prefix(&install.directory) else {
            continue;
        };
        let mut current = relative.parent();
        while let Some(directory) = current.filter(|d| !d.as_os_str().is_empty()) {
            directories.insert(install.directory.join(directory));
            current = directory.parent();
        }
    }
    directories
}

fn remove_javascript_node_modules(
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> io::Result<()> {
    let directories = std::iter::once(install.directory.clone())
        .chain(javascript_member_directories(tracked, install));
    'directories: for directory in directories {
        let mut absolute = workspace.to_path_buf();
        // A job may also have replaced a tracked directory with a symlink.
        // Check ancestors in order so cleanup never reaches through that link.
        for part in directory.components() {
            absolute.push(part);
            match fs::symlink_metadata(&absolute) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(io::Error::other(format!(
                        "refusing JavaScript dependency directory symlink: {}",
                        absolute.display()
                    )))
                }
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => continue 'directories,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue 'directories,
                Err(error) => return Err(error),
            }
        }
        let modules = absolute.join("node_modules");
        match fs::symlink_metadata(&modules) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(io::Error::other(format!(
                    "workspace {} has a non-directory node_modules entry",
                    absolute.display()
                )))
            }
            Ok(_) => {
                // Some repositories track files inside node_modules. Leave
                // those directories alone rather than deleting tracked content.
                if !tracked
                    .tracked_node_modules
                    .contains(&directory.join("node_modules"))
                {
                    let parent = crate::caller_path::owner::directory(&absolute)?;
                    javascript_install::remove_tree(&parent, c"node_modules")?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Whether the install left a node_modules in any tracked directory below the
/// install directory. All untracked node_modules in those directories were
/// removed before the install, so any such tree was written by this install
/// (or contains tracked content that cleanup deliberately preserved).
fn javascript_install_wrote_member_modules(
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> bool {
    javascript_member_directories(tracked, install)
        .iter()
        .any(|directory| {
            fs::symlink_metadata(workspace.join(directory).join("node_modules")).is_ok()
        })
}

#[cfg(test)]
fn run_javascript_install(
    workspace: &Path,
    manager: &str,
    lockfile: &str,
    command: &mut Command,
) -> io::Result<()> {
    run_javascript_install_via(workspace, manager, lockfile, command, checked)
}

fn run_javascript_install_via(
    workspace: &Path,
    manager: &str,
    lockfile: &str,
    command: &mut Command,
    run: impl FnOnce(&mut Command) -> io::Result<()>,
) -> io::Result<()> {
    let program = PathBuf::from(command.get_program());
    run(command).map_err(|error| {
        let detail = if error.kind() == io::ErrorKind::NotFound {
            format!("{manager} not installed at {}: {error}", program.display())
        } else {
            error.to_string()
        };
        let mut message = format!(
            "locked {manager} install using {lockfile} failed in {}: {detail}",
            workspace.display()
        );
        // The setting that pnpm names when a lockfile was made with a pnpmfile.
        if manager == "pnpm" && detail.contains("pnpmfileChecksum") {
            message.truncate(message.trim_end().len());
            message.push_str(
                "\nMotor doesn't run a project's pnpmfile, so it can't install from a lockfile that was made with one",
            );
        }
        let message = io::Error::other(message);
        match failed_install_started(&error) {
            Some(started) => install_failure(message, started),
            None => message,
        }
    })
}

fn run_javascript_manager(command: &mut Command) -> io::Result<()> {
    let output = crate::systemd::output(command).map_err(javascript_install_failure)?;
    if output.status.success() {
        return Ok(());
    }
    Err(javascript_install_failure(io::Error::other(format!(
        "{}: {}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))))
}

/// Let the job bind any port, including 443, on its own loopback.
///
/// The job sees only its own loopback and, when opted in, a firewalled veth.
/// Binding low ports cannot claim a host port, so the low-port restriction
/// protects nothing on the host; Docker sets the same value for containers.
/// It is set from the host while the unit's main process still waits
/// on the start gate, entering only that process's network namespace, so the
/// host keeps its own setting and the job gains no capability. A systemd `+`
/// pre-step cannot do this: under RootDirectory it runs in the sandbox root
/// without the unit's mount namespace, where /proc is an empty directory.
fn allow_low_ports(id: Uuid) -> io::Result<()> {
    let output = systemctl(&["show", "--property=MainPID", "--value", &unit(id)])?;
    let pid = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid != 0)
        .ok_or_else(|| io::Error::other("job unit has no main process"))?;
    let status = crate::systemd::output(crate::privilege::command("/usr/bin/nsenter").args([
        "--target",
        &pid.to_string(),
        "--net",
        "/usr/sbin/sysctl",
        "-q",
        "-w",
        "net.ipv4.ip_unprivileged_port_start=0",
    ]))?
    .status;
    if !status.success() {
        return Err(io::Error::other(format!(
            "cannot allow low ports in the job's network namespace: {status}"
        )));
    }
    Ok(())
}

fn unit(id: Uuid) -> String {
    crate::backend::host_unit_name(id)
}

pub(crate) fn unit_alive(id: Uuid) -> io::Result<bool> {
    crate::systemd::alive(&unit(id), systemctl)
}

fn systemctl(args: &[&str]) -> io::Result<std::process::Output> {
    crate::systemd::systemctl(args, true)
}

pub(crate) fn signal(id: Uuid, hard: bool) -> io::Result<()> {
    // Stop marks a unit as stopping as well as killing its entire cgroup. It
    // also cancels a pending start; unlike kill(pid), it crosses the UID boundary.
    crate::systemd::signal(&unit(id), hard, systemctl)
}

/// Stop a sandbox that never started and unload its unit. Job units stay loaded
/// after failing, so the runner can read why a started job died, but only the
/// finish path unloads them. A sandbox refused before start never reaches that
/// path, so without this its failed unit would stay loaded indefinitely.
fn discard_unstarted(id: Uuid) {
    if let Err(error) = signal(id, true) {
        tracing::error!(%id, %error, "could not stop isolated job cgroup");
    }
    // The stop is asynchronous. Wait, bounded, for the unit to settle, so that
    // reset-failed acts on its final state rather than on a unit still stopping.
    let deadline = Instant::now() + Duration::from_secs(5);
    while unit_alive(id).unwrap_or(false) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    match systemctl(&["reset-failed", &unit(id)]) {
        // A unit that stopped cleanly, or was never created, is already unloaded.
        Ok(output) if output.status.success() || is_not_loaded(&output) => {}
        Ok(output) => tracing::warn!(
            %id,
            stderr = %String::from_utf8_lossy(&output.stderr),
            "could not unload a sandbox unit that never started"
        ),
        Err(error) => {
            tracing::warn!(%id, %error, "could not unload a sandbox unit that never started")
        }
    }
}

fn is_not_loaded(output: &std::process::Output) -> bool {
    String::from_utf8_lossy(&output.stderr).contains("not loaded")
}

/// A bind of `source` at `destination`, spelled as a single path when the two
/// are the same, as every identity job's workspace, target and `.git` are.
fn mount(source: &Path, destination: &Path) -> io::Result<String> {
    if source == destination {
        word(source)
    } else {
        bind(source, destination)
    }
}

/// The read-only mount that shows the runner's Bun directory to jobs at
/// [`JOB_BUN_DIR`], where every role's job PATH expects Bun, together with
/// that destination. On the build server and Boat the two paths are the same;
/// a tenant VM keeps Bun outside its /home. Without a Bun directory there is
/// no mount, and a job that runs `bun` fails to find it.
fn job_bun_mount(javascript: &JavascriptTools) -> io::Result<Option<(String, PathBuf)>> {
    let source = javascript.bun_dir();
    if !host_inputs::is_dir(source) {
        return Ok(None);
    }
    let destination = PathBuf::from(JOB_BUN_DIR);
    let mount = if source == destination {
        word(source)?
    } else {
        bind(source, &destination)?
    };
    Ok(Some((mount, destination)))
}

/// The start of every unit shell: wait at the durable gate, then set the
/// umask.
const SHELL_GATE: &str = "IFS= read -r -n 1 || exit 125; umask 022; ";

/// Inserts the start of each remote cache forwarder right after the gate, so
/// the forwarders are listening before anything else of the unit runs.
/// Without forwarders the shell is unchanged.
fn with_cache_forwarders<'a>(
    shell: &'a str,
    forwarders: &[transport::Forwarder],
) -> io::Result<std::borrow::Cow<'a, str>> {
    if forwarders.is_empty() {
        return Ok(std::borrow::Cow::Borrowed(shell));
    }
    let rest = shell
        .strip_prefix(SHELL_GATE)
        .ok_or_else(|| io::Error::other("unit shell does not start at its gate"))?;
    let starts: String = forwarders.iter().map(transport::Forwarder::start).collect();
    Ok(std::borrow::Cow::Owned(format!(
        "{SHELL_GATE}{starts}{rest}"
    )))
}

/// The same list drives preallocation and bind mounts.
fn output_names(ccache: bool) -> Vec<&'static str> {
    let mut names = vec![
        "stdout",
        "stderr",
        "exit",
        "cache-stats",
        pipestatus::RECORD_FILE,
    ];
    if ccache {
        names.push(crate::remote_cache::ccache::STATS_FILE);
    }
    names
}

/// Capture after the command saves its status, so a statistics failure never
/// replaces the build's exit code. The output inode is allocated before launch.
fn with_ccache_statistics(shell: &str, enabled: bool) -> String {
    if enabled {
        shell.replace(
            "printf '%s\\n' \"$code\"",
            "ccache --print-stats >/motor-output/ccache-stats 2>/dev/null || true; printf '%s\\n' \"$code\"",
        )
    } else {
        shell.to_string()
    }
}

/// Lets `account` connect to each socket in `paths`, without following symlinks.
fn grant_sockets(paths: &[PathBuf], account: &str) -> io::Result<()> {
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-P", "-m", &format!("u:{account}:rw"), "--"])
            .args(paths),
    )
}

fn grant(path: &Path) -> io::Result<()> {
    grant_paths(&[path])
}

fn grant_paths(paths: &[&Path]) -> io::Result<()> {
    // Grant the job account access without following symlinks. Remove default
    // ACLs so new private files keep the job's normal umask-derived permissions;
    // restore daemon access only after the job has stopped.
    let acl = format!("u:{USER}:rwX");
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-R", "-P", "-k", "-m", &acl, "--"])
            .args(paths),
    )
}

/// `grant_paths` for `path` alone, without what a directory contains.
fn grant_entry(path: &Path) -> io::Result<()> {
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-P", "-k", "-m", &format!("u:{USER}:rwX"), "--"])
            .arg(path),
    )
}

/// Everything directly in `directory` except `excluded`.
fn entries_beside(directory: &Path, excluded: &Path) -> io::Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path != excluded {
            entries.push(path);
        }
    }
    Ok(entries)
}

pub(crate) fn prepare_job_writable_target(state: &Path, path: &Path) -> io::Result<()> {
    prepare_job_target(state, path).map(|_| ())
}

// Return the resolved job UID and whether recursive ownership/mode repair ran,
// so final directory preparation need not chown directories already repaired.
fn prepare_job_target(state: &Path, path: &Path) -> io::Result<(u32, bool)> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "job target is not a physical directory: {}",
            path.display()
        )));
    }
    let uid = crate::systemd::output(Command::new("/usr/bin/id").args(["-u", USER]))?;
    if !uid.status.success() {
        return Err(io::Error::other(format!(
            "cannot resolve job account for target {}: {}",
            path.display(),
            String::from_utf8_lossy(&uid.stderr)
        )));
    }
    let uid = String::from_utf8_lossy(&uid.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|_| io::Error::other(format!("invalid job account UID for {}", path.display())))?;
    let marker = state.join("job-targets").join(format!(
        "{:x}",
        sha2::Sha256::digest(path.as_os_str().as_bytes())
    ));
    let identity = format!("{}:{}", metadata.dev(), metadata.ino());
    // Record the target's device and inode only after recursive ownership and
    // mode repair succeeds. A match skips later tree walks, while a replaced
    // directory gets repaired even when it occupies the same path.
    if metadata.uid() == uid
        && fs::read_to_string(&marker).ok().as_deref() == Some(identity.as_str())
    {
        return Ok((uid, false));
    }
    checked(
        crate::privilege::command("/usr/bin/chown")
            .args(["-R", "-P", "motor-job:motor-job", "--"])
            .arg(path),
    )?;
    crate::permissions::repair_tree(crate::permissions::Policy::OwnerWrite, &[path])?;
    fs::create_dir_all(marker.parent().unwrap())?;
    fs::write(marker, identity)?;
    Ok((uid, true))
}

fn create_sandbox_root(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "sandbox root is not a physical directory: {}",
            path.display()
        )));
    }
    Ok(())
}

fn set_sandbox_directory_owner_modes(groups: &[(&[PathBuf], &str)]) -> io::Result<()> {
    let paths: Vec<_> = groups.iter().flat_map(|(paths, _)| paths.iter()).collect();
    if paths.is_empty() {
        return Ok(());
    }
    // Validate the entire batch before changing any directory. The private
    // runtime tree is not exposed to a job until preparation has finished.
    for path in &paths {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(io::Error::other(format!(
                "sandbox mount ancestor is not a physical directory: {}",
                path.display()
            )));
        }
    }
    checked(
        crate::privilege::command("/usr/bin/chown")
            .args(["-h", "root:root", "--"])
            .args(&paths),
    )?;
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-b", "-k", "--"])
            .args(&paths),
    )?;
    for (paths, mode) in groups {
        if !paths.is_empty() {
            checked(
                crate::privilege::command("/usr/bin/chmod")
                    .args([mode, "--"])
                    .args(*paths),
            )?;
        }
    }
    Ok(())
}

fn prepare_root_owned_mount_ancestors(root: &Path, destination: &Path) -> io::Result<()> {
    if !destination.is_absolute() {
        return Err(io::Error::other(format!(
            "sandbox mount destination is not absolute: {}",
            destination.display()
        )));
    }
    let components = destination
        .components()
        .filter_map(|component| match component {
            Component::RootDir => None,
            Component::Normal(name) => Some(Ok(name.to_os_string())),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                Some(Err(io::Error::other(format!(
                    "unsafe sandbox mount destination: {}",
                    destination.display()
                ))))
            }
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut current = root.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(io::Error::other(format!(
                    "sandbox mount ancestor is not a physical directory: {}",
                    current.display()
                )))
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&current)?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn root_owned_mount_ancestors(root: &Path, destination: &Path) -> io::Result<Vec<PathBuf>> {
    let components = destination
        .components()
        .filter_map(|component| match component {
            Component::RootDir => None,
            Component::Normal(name) => Some(Ok(name.to_os_string())),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                Some(Err(io::Error::other(format!(
                    "unsafe sandbox mount destination: {}",
                    destination.display()
                ))))
            }
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut current = root.to_path_buf();
    let mut paths = Vec::new();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        current.push(component);
        paths.push(current.clone());
    }
    Ok(paths)
}

fn prepare_job_home(path: &Path) -> io::Result<()> {
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-R", "-P", "-b", "-k", "--"])
            .arg(path),
    )?;
    checked(
        crate::privilege::command("/usr/bin/chown")
            .args(["-R", "-P", "motor-job:motor-job", "--"])
            .arg(path),
    )?;
    crate::permissions::repair_tree(crate::permissions::Policy::Private, &[path])?;
    checked(
        crate::privilege::command("/usr/bin/chmod")
            .args(["0700", "--"])
            .arg(path),
    )
}

pub(crate) fn prepare_job_checkout_root(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "job checkout is not a physical directory: {}",
            path.display()
        )));
    }
    checked(
        crate::privilege::command("/usr/bin/chown")
            .args(["motor-job:motor-job", "--"])
            .arg(path),
    )?;
    checked(
        crate::privilege::command("/usr/bin/chmod")
            .args(["0755", "--"])
            .arg(path),
    )
}

pub(crate) fn restore_runner_checkout_root(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    crate::test_cleanup::record_checkout_work("restore_runner_checkout_root", path);
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "runner checkout is not a physical directory: {}",
            path.display()
        )));
    }
    restore_runner_checkout_root_owner_mode(path)
}

/// Reclaim only a pinned checkout inode before moving it between parents.
/// The descriptor keeps privileged helpers off replaceable host path components.
pub(crate) fn restore_runner_checkout_root_fd(directory: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if !directory.metadata()?.is_dir() {
        return Err(io::Error::other(
            "runner checkout descriptor is not a directory",
        ));
    }
    let path = PathBuf::from(format!(
        "/proc/{}/fd/{}/.",
        std::process::id(),
        directory.as_raw_fd()
    ));
    restore_runner_checkout_root_owner_mode(&path)
}

fn restore_runner_checkout_root_owner_mode(path: &Path) -> io::Result<()> {
    let owner = format!("{}:{}", unsafe { libc::geteuid() }, unsafe {
        libc::getegid()
    });
    checked(
        crate::privilege::command("/usr/bin/chown")
            .args([&owner, "--"])
            .arg(path),
    )?;
    checked(
        crate::privilege::command("/usr/bin/chmod")
            .args(["0755", "--"])
            .arg(path),
    )
}

pub(crate) fn reclaim_runtime(path: &Path) -> io::Result<()> {
    let _access = crate::tree_access::lock_for_setup(crate::caller_path::host(path))?;
    // Boat uses bounded, descriptor-relative private GC even after a crash has
    // removed its lease. Recursive permission helpers cannot handle every legal
    // job-created path and must not strand its private data during recovery.
    if crate::boat_quota::reclaim_runtime(path)? || !path.exists() {
        return Ok(());
    }
    // ACLs alone cannot override sticky-directory unlink rules. Once the job's
    // cgroup is gone, reclaim the entire private tree (including nested sticky
    // directories and root-owned mount ancestors), without following symlinks.
    restore_runner_access(path)?;
    let owner = format!("{}:{}", unsafe { libc::geteuid() }, unsafe {
        libc::getegid()
    });
    checked(
        crate::privilege::command("/usr/bin/chown")
            .args(["-R", "-P", &owner, "--"])
            .arg(path),
    )?;
    crate::permissions::repair_tree(crate::permissions::Policy::OwnerWrite, &[path])
}

#[derive(Debug)]
struct RunnerAccessFailure {
    message: String,
    eperm: bool,
}

impl RunnerAccessFailure {
    fn new(command: &Command, stderr: &str) -> Self {
        Self {
            message: format!("{command:?}: {stderr}"),
            eperm: stderr
                .lines()
                .any(|line| line.ends_with(": Operation not permitted")),
        }
    }
}

impl std::fmt::Display for RunnerAccessFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RunnerAccessFailure {}

pub(crate) fn runner_access_eperm(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EPERM)
        || error
            .get_ref()
            .and_then(|error| error.downcast_ref::<RunnerAccessFailure>())
            .is_some_and(|failure| failure.eperm)
}

pub(crate) fn restore_runner_access(path: &Path) -> io::Result<()> {
    let _access = crate::tree_access::lock_for_setup(crate::caller_path::host(path))?;
    #[cfg(test)]
    crate::test_cleanup::record_checkout_work("restore_runner_access", path);
    // Rust/Cargo create some cache files with mode 0600 and directories with
    // mode 0700. Those modes mask even an inherited named ACL. Once the prior
    // job has stopped, the trusted preparer must restore access before Git
    // cleanup or a reflink clone; it never follows job-created symlinks.
    // Without -n, setfacl -m also recalculates the ACL mask of every entry it
    // writes, so a mask a job zeroed with chmod 0700 is restored on the way.
    let acl = format!("u:{}:rwX", unsafe { libc::geteuid() });
    let mut command = crate::privilege::command("/usr/bin/setfacl");
    command
        .env("LC_ALL", "C")
        .args(["-R", "-P", "-m", &acl, "--"])
        .arg(path);
    let output = crate::systemd::output(&mut command)?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // setfacl exits with a status, not errno. Keep its diagnostic while marking
    // only C-locale EPERM failures for source_seal::recovery, which can clear
    // immutable flags left by a dead single-job VM before retrying this ACL.
    Err(io::Error::other(RunnerAccessFailure::new(
        &command, &stderr,
    )))
}

#[cfg(test)]
mod runner_access_tests {
    use super::*;

    #[test]
    fn acl_failure_preserves_details_and_classifies_only_eperm() {
        let command = Command::new("/usr/bin/setfacl");
        for (stderr, expected) in [
            ("setfacl: checkout/source: Operation not permitted\n", true),
            ("setfacl: checkout/source: Permission denied\n", false),
            (
                "setfacl: checkout/Operation not permitted: No such file or directory\n",
                false,
            ),
        ] {
            let error = io::Error::other(RunnerAccessFailure::new(&command, stderr));
            assert_eq!(runner_access_eperm(&error), expected);
            assert!(error.to_string().contains(stderr));
            assert!(error.to_string().contains("/usr/bin/setfacl"));
        }
        assert!(runner_access_eperm(&io::Error::from_raw_os_error(
            libc::EPERM
        )));
        assert!(!runner_access_eperm(&io::Error::from_raw_os_error(
            libc::EACCES
        )));
    }
}

/// Give the runner account back read access to a caller checkout a job
/// locked it out of, without changing any owner or the job's own permission
/// bits. It walks the whole tree as the next setup's reclaim does, so a
/// directory the job made unreadable below the root is rescued too, and then
/// restores the root's ACL mask (see `restore_runner_root_access`).
pub(crate) fn restore_workspace_access(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "checkout is not a physical directory: {}",
            path.display()
        )));
    }
    restore_runner_access(path)?;
    restore_runner_root_access(path)
}

/// Give the runner account back read access to a checkout root after a job.
/// The job owns its workspace root while it runs, and chmod on a directory
/// that carries an ACL rewrites the ACL mask: a job that sets the root to
/// 0700 leaves the runner's named entry listed but masked to nothing, and
/// every later admission on the workspace fails to read it. This puts the
/// entry back and sets the mask to r-x, what setup's `chmod 0755` of the
/// root left before the job ran; read and search are all admission needs,
/// and the next setup takes ownership back before the runner writes there.
/// Owners and the job's own mode bits are left alone. `-P` skips a symlink
/// instead of following it.
pub(crate) fn restore_runner_root_access(path: &Path) -> io::Result<()> {
    let acl = format!("u:{}:rwx,m::r-x", unsafe { libc::geteuid() });
    checked(
        crate::privilege::command("/usr/bin/setfacl")
            .args(["-P", "-m", &acl, "--"])
            .arg(path),
    )
}

fn tenant_unit_properties() -> [&'static str; 3] {
    [
        "--property=TasksMax=4096",
        "--property=RestrictAddressFamilies=~AF_VSOCK",
        // Alternate syscall ABIs must not bypass the address-family filter.
        "--property=SystemCallArchitectures=native",
    ]
}

pub(crate) struct Sandbox {
    id: Uuid,
    root: PathBuf,
    home: PathBuf,
    cargo: PathBuf,
    rustup: PathBuf,
    path: String,
    read_only: Vec<String>,
    read_write: Vec<String>,
    pub(crate) wrapper: Option<PathBuf>,
    pub(crate) prepared_javascript_directories: Vec<PathBuf>,
    runtime: std::sync::Arc<RuntimeDir>,
    /// Keep a failed unit loaded after it exits, so the engine can read its
    /// Result (for example oom-kill) before resetting it. Only the engine sets
    /// this, because only the engine's finish path resets the unit again; any
    /// other caller lets systemd unload the unit as soon as it exits.
    retain_failed: bool,
    #[cfg(test)]
    parent_umask: u32,
    #[cfg(test)]
    memory_floor_gib: Option<u64>,
    /// The jobs slice's limits, as observed when this sandbox started its unit.
    /// The unit's `MemoryMax` is clamped to the slice's.
    slice_budget: std::sync::Mutex<Option<crate::systemd::JobMemoryBudget>>,
    network: bool,
    go_proxy: Option<String>,
    tenant_vm: bool,
    private_pids: bool,
    cargo_image: Option<PathBuf>,
    shared_cargo: Option<PathBuf>,
    boat_profile: bool,
    boat_memory_max: Option<u64>,
    /// Set for Boat jobs: the identity the PID namespace
    /// init drops to (see `pid_init`).
    pid_init: Option<pid_init::JobIdentity>,
    provider_unset_env: Vec<String>,
    /// The remote cache forwarders the unit's shell starts before its
    /// command, one per active tool; empty when the unit has no remote cache.
    cache_forwarders: Vec<crate::remote_cache::transport::Forwarder>,
    cache_generation: Option<std::sync::Arc<crate::remote_cache::provisioning::ActiveGeneration>>,
    cargo_overlays: Option<cargo_overlay::Plan>,
    locked_git_commits: Vec<String>,
    /// The unit records the exit code of each part of the command's pipeline.
    pipestatus: bool,
}

pub(crate) struct RuntimeDir(
    PathBuf,
    std::sync::OnceLock<crate::cleanup::BackgroundDelete>,
    /// The unit's remote cache sockets, when it has any. They are served until
    /// this directory is reclaimed, which waits for the unit's last launch
    /// handle.
    std::sync::OnceLock<crate::remote_cache::transport::Sockets>,
);
pub(crate) fn recovered_runtime(state: &Path, id: Uuid) -> RuntimeDir {
    RuntimeDir(
        state.join("sandboxes").join(id.to_string()),
        std::sync::OnceLock::new(),
        std::sync::OnceLock::new(),
    )
}
impl RuntimeDir {
    pub(crate) fn tracking(self, count: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Self {
        self.track(count);
        self
    }
    fn track(&self, count: std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        assert!(self
            .1
            .set(crate::cleanup::BackgroundDelete::new(count))
            .is_ok());
    }
}
impl Drop for RuntimeDir {
    fn drop(&mut self) {
        // Stop serving the unit's cache sockets and remove them before the
        // directory holding them is reclaimed.
        drop(self.2.take());
        // A stopped preparation gives its private directory back like any
        // other.
        crate::setup_control::cleanup(|| self.reclaim());
    }
}
impl RuntimeDir {
    fn reclaim(&self) {
        let _access = crate::tree_access::lock(crate::caller_path::host(&self.0));
        // A job can create mode-0700 temporary directories. Reclaim its private
        // home/tmp only after the last launch handle (and its cgroup) is gone.
        // Disk-pressure eviction may already have removed a dead job's tree
        // while this handle waited for the tree lock; nothing is left to do.
        if !self.0.exists() {
            return;
        }
        if let Err(error) = reclaim_runtime(&self.0) {
            tracing::warn!(%error, path = %self.0.display(), "could not reclaim private job directory ownership");
            return;
        }
        if let Err(error) = fs::remove_dir_all(&self.0) {
            if error.kind() == io::ErrorKind::NotFound {
                return;
            }
            tracing::warn!(%error, path = %self.0.display(), "could not remove private job home");
        }
    }
}

const MAX_CARGO_LOCKFILES: usize = 128;

fn known_git_commits(workspace: &Path, tree: &str) -> io::Result<Vec<String>> {
    let mut locks = vec![PathBuf::from("Cargo.lock")];
    locks.extend(cargo_lockfiles(
        workspace,
        tree,
        &mut crate::setup_log::cargo_skip,
    )?);
    let mut commits = std::collections::BTreeSet::new();
    for lock in locks {
        let mut object = std::ffi::OsString::from(tree);
        object.push(":");
        object.push(&lock);
        let Ok(bytes) = javascript_git(workspace, &["show".as_ref(), &object]) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        match workspace::dependencies::locked_dependencies(&text) {
            Ok(dependencies) => commits.extend(
                dependencies
                    .into_iter()
                    .flat_map(|dependency| dependency.commits)
                    .map(|commit| commit.to_ascii_lowercase()),
            ),
            Err(error) => crate::setup_log::cargo_skip(&lock, &error.to_string()),
        }
    }
    Ok(commits.into_iter().collect())
}
const NESTED_CARGO_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Optional fetches use only immutable snapshot entries, never warm untracked files.
fn cargo_lockfiles(
    workspace: &Path,
    tree: &str,
    skip: &mut impl FnMut(&Path, &str),
) -> io::Result<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStringExt;
    let entries = workspace::snapshot_tree(workspace, tree)?;
    let mut files = BTreeMap::new();
    for entry in entries
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let (header, path) = entry.split_at(
            entry
                .iter()
                .position(|byte| *byte == b'\t')
                .ok_or_else(|| io::Error::other("malformed Cargo Git tree entry"))?,
        );
        let path = PathBuf::from(std::ffi::OsString::from_vec(path[1..].to_vec()));
        files.insert(
            path,
            header.starts_with(b"100644 blob ") || header.starts_with(b"100755 blob "),
        );
    }
    let mut locks = Vec::new();
    let mut count = usize::from(files.contains_key(Path::new("Cargo.lock")));
    for (path, regular) in &files {
        if path != Path::new("Cargo.lock")
            && path.file_name().is_some_and(|name| name == "Cargo.lock")
        {
            count += 1;
            if count > MAX_CARGO_LOCKFILES {
                skip(path, "snapshot exceeds the 128 tracked Cargo.lock limit");
                continue;
            }
            let manifest = path.with_file_name("Cargo.toml");
            let valid = (|| {
                Ok::<_, io::Error>(
                    *regular
                        && files.get(&manifest) == Some(&true)
                        && optional_regular_file(&workspace.join(path))?
                        && optional_regular_file(&workspace.join(&manifest))?,
                )
            })();
            match valid {
                Ok(true) => locks.push(path.clone()),
                Ok(false) => skip(path, "nested prefetch requires tracked regular Cargo.lock and sibling Cargo.toml files"),
                Err(error) => skip(path, &error.to_string()),
            }
        }
    }
    Ok(locks)
}

/// One trusted Cargo fetch of the prefetch, with the bound it runs under.
#[derive(Clone, Copy, Debug)]
enum CargoFetch {
    /// The workspace's root graph on the build server: no bound of its own.
    Root,
    /// One online or offline attempt of a tenant runner's root fetch.
    TenantAttempt(Duration),
    /// A nested lockfile's fetch, which is skipped when it fails.
    Nested(Duration),
}

/// Runs one fetch as a plain child of the daemon, on the host's paths.
fn run_cargo_fetch_on_host(command: &mut Command, fetch: CargoFetch) -> io::Result<()> {
    cargo_lock::diagnose(command, |command| match fetch {
        CargoFetch::Root => checked(command),
        CargoFetch::TenantAttempt(limit) => cargo_fetch::bounded(command, limit),
        CargoFetch::Nested(limit) => cargo_fetch::bounded_cargo_fetch(command, limit),
    })
}

/// Qualifies the online tenant prefetch in a real snapshot helper, not merely
/// the daemon's namespace. A new scratch directory supplies an empty Cargo cache.
pub(crate) fn check_tenant_cargo_fetch(scratch: &Path) -> io::Result<()> {
    crate::privilege::run_helpers_directly_as_root()?;
    let rustup =
        PathBuf::from(std::env::var_os("RUSTUP_HOME").ok_or_else(|| {
            io::Error::other("RUSTUP_HOME is required for the tenant fetch check")
        })?);
    let mut config = crate::engine::Config::new(scratch, "state");
    config.tenant_vm = true;
    let snapshots = SnapshotSiblings {
        config: &config,
        siblings: Vec::new(),
    };
    cargo_fetch::check_online_via(scratch, &rustup, |command, limit| {
        let view =
            crate::sibling_snapshots::helper::View::prefetch(&scratch.join("workspace"), &[])?
                .keep(&scratch.join("cargo-home"), true)
                .keep(&rustup, false);
        snapshots.run(&view, command, CargoFetch::TenantAttempt(limit))
    })
}

/// In sibling snapshot mode the job's unit binds each sibling's snapshot at
/// the sibling's path (and at the worktree alias), and the Cargo prefetch runs
/// in helper units that show the same view, rather than whatever checkout is
/// on the host at that path.
pub(crate) struct SnapshotSiblings<'a> {
    pub(crate) config: &'a crate::engine::Config,
    /// Each sibling's snapshot directory and canonical path.
    pub(crate) siblings: Vec<(PathBuf, PathBuf)>,
}

impl SnapshotSiblings<'_> {
    /// Runs one fetch in a helper unit. Its limit is the configured prefetch
    /// limit, or the fetch's own bound when that is shorter.
    fn run(
        &self,
        view: &crate::sibling_snapshots::helper::View,
        command: &mut Command,
        fetch: CargoFetch,
    ) -> io::Result<()> {
        use crate::sibling_snapshots::helper::{self, Helper};
        let configured = Helper::CargoPrefetch.limit(self.config);
        let limit = match fetch {
            CargoFetch::Root => configured,
            CargoFetch::TenantAttempt(limit) | CargoFetch::Nested(limit) => limit.min(configured),
        };
        cargo_lock::diagnose(command, |command| {
            helper::run(self.config, Helper::CargoPrefetch, limit, command, view)
        })
    }
}

fn prefetch_cargo_in(
    workspace: &Path,
    tree: &str,
    tenant_vm: bool,
    nested_limit: Duration,
    mut command: impl FnMut(&Path, bool) -> io::Result<Command>,
    mut skip: impl FnMut(&Path, &str),
    mut run: impl FnMut(&mut Command, CargoFetch, Option<&Path>) -> io::Result<()>,
) -> io::Result<Option<PathBuf>> {
    // Each explicitly requested checkout's root graph is an admission requirement.
    // Experimental nested crates may have stale locks or unavailable dependencies
    // without breaking unrelated jobs in the same repository.
    let stale_lock = if workspace.join("Cargo.toml").is_file() {
        cargo_fetch::prepare_via(
            workspace,
            tenant_vm,
            &mut command,
            |command, limit, copy| {
                run(
                    command,
                    limit.map_or(CargoFetch::Root, CargoFetch::TenantAttempt),
                    copy,
                )
            },
        )?
    } else {
        None
    };
    let locks = match cargo_lockfiles(workspace, tree, &mut skip) {
        Ok(locks) => locks,
        Err(error) => {
            skip(
                Path::new("."),
                &format!("nested lockfile discovery failed: {error}"),
            );
            return Ok(stale_lock);
        }
    };
    for lockfile in locks {
        let fetched = command(
            &workspace.join(lockfile.parent().unwrap_or(Path::new(""))),
            true,
        )
        .and_then(|mut command| run(&mut command, CargoFetch::Nested(nested_limit), None));
        if let Err(error) = fetched {
            if crate::sibling_snapshots::helper::UnsettledHelper::is(&error) {
                return Err(error);
            }
            skip(&lockfile, &error.to_string());
        }
    }
    Ok(stale_lock)
}

fn prepare_cargo_checkouts(
    workspace: crate::caller_path::JobTree<'_>,
    tree: &str,
    siblings: &[SiblingSnapshot],
    snapshots: Option<&SnapshotSiblings<'_>>,
    mut prepare: impl FnMut(crate::caller_path::JobTree<'_>, &str, bool) -> io::Result<()>,
) -> io::Result<()> {
    prepare(workspace, tree, true)?;
    for sibling in siblings {
        let plan = crate::caller_path::sibling(sibling);
        let caller = Path::new(plan.caller.text());
        let host = match snapshots {
            Some(snapshots) => snapshots
                .siblings
                .iter()
                .find(|(_, canonical)| canonical == caller)
                .map(|(snapshot, _)| snapshot.as_path())
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "sibling {} has no resolved snapshot",
                        caller.display()
                    ))
                })?,
            None if workspace.host.as_path() == workspace.caller => plan.host.as_path(),
            None => {
                return Err(io::Error::other(
                    "mapped siblings require resolved snapshots",
                ))
            }
        };
        prepare(
            crate::caller_path::JobTree::new(host, caller),
            &sibling.tree_hash,
            false,
        )
        .map_err(|error| with_fetch_context(error, &format!("sibling {}", caller.display())))?;
    }
    Ok(())
}

fn known_checkout_git_commits(
    workspace: crate::caller_path::JobTree<'_>,
    tree: &str,
    siblings: &[SiblingSnapshot],
    snapshots: Option<&SnapshotSiblings<'_>>,
) -> io::Result<Vec<String>> {
    let mut commits = std::collections::BTreeSet::new();
    prepare_cargo_checkouts(workspace, tree, siblings, snapshots, |checkout, tree, _| {
        commits.extend(known_git_commits(checkout.host.as_path(), tree)?);
        Ok(())
    })?;
    Ok(commits.into_iter().collect())
}

/// Populate sources as the trusted daemon, never as the job account.
/// With `snapshots`, every fetch runs in a helper unit that shows the job's
/// sibling snapshots at the siblings' paths.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) fn prefetch_cargo_dependencies<'a>(
    tenant_vm: bool,
    state: &Path,
    job_tree: impl Into<crate::caller_path::JobTree<'a>>,
    tree: &str,
    siblings: &[SiblingSnapshot],
    dependency_routes: &BTreeMap<String, PathBuf>,
    cargo: &Path,
    rustup: &Path,
    snapshots: Option<&SnapshotSiblings<'_>>,
) -> io::Result<bool> {
    let mut advisory = false;
    prefetch_cargo_dependencies_with_advisory(
        tenant_vm,
        state,
        job_tree,
        tree,
        siblings,
        dependency_routes,
        cargo,
        rustup,
        snapshots,
        &[],
        &mut advisory,
    )?;
    Ok(advisory)
}

/// Keep successful fetch advisories even if a later checkout fails: network
/// jobs ignore ordinary prefetch failures and still start.
#[allow(clippy::too_many_arguments)]
fn prefetch_cargo_dependencies_with_advisory<'a>(
    tenant_vm: bool,
    state: &Path,
    job_tree: impl Into<crate::caller_path::JobTree<'a>>,
    tree: &str,
    siblings: &[SiblingSnapshot],
    dependency_routes: &BTreeMap<String, PathBuf>,
    cargo: &Path,
    rustup: &Path,
    snapshots: Option<&SnapshotSiblings<'_>>,
    returned_paths: &[&Path],
    advisory: &mut bool,
) -> io::Result<()> {
    let job_tree = job_tree.into();
    let workspace = job_tree.host.as_path();
    let stage = "fetch job dependencies (Cargo.lock)";
    let view = snapshots
        .map(|snapshots| {
            crate::sibling_snapshots::helper::View::prefetch_tree(
                workspace,
                job_tree.caller,
                &snapshots.siblings,
            )
            .map(|view| {
                let mut view = view.keep(cargo, true).keep(rustup, false);
                for mirror in dependency_routes.values() {
                    view = view.keep(mirror, false);
                }
                view
            })
        })
        .transpose()?;
    let fetched = cargo_fetch::repairing_archives(state, cargo, "fetch cargo dependencies", || {
        let prepare = |job_tree: JobTree<'_>, tree: &str, is_workspace: bool| {
            let stale_lock = prefetch_cargo_in(
                job_tree.host.as_path(),
                tree,
                tenant_vm,
                NESTED_CARGO_FETCH_TIMEOUT,
                |directory, locked| {
                    // A helper unit sees the workspace only at its caller path, so
                    // its manifest argument names that path; a fetch run directly
                    // on the host reads the host checkout.
                    let directory = if view.is_some() && !locked {
                        job_tree.caller.to_path_buf()
                    } else if view.is_some() {
                        job_tree.caller_form(directory)
                    } else {
                        directory.to_path_buf()
                    };
                    let mut command = workspace::dependencies::fetch_command_with_lock(
                        state,
                        &directory,
                        dependency_routes,
                        cargo,
                        rustup,
                        locked,
                    )?;
                    // The tenant fallback re-runs this builder in offline mode, so
                    // only the build server forces network on here.
                    if !tenant_vm {
                        command.env("CARGO_NET_OFFLINE", "false");
                    }
                    Ok(command)
                },
                crate::setup_log::cargo_skip,
                |command, fetch, copy| match (snapshots, &view) {
                    (Some(snapshots), Some(view)) => {
                        let private_view =
                            copy.map(|copy| view.clone().private_checkout(copy, job_tree.caller));
                        snapshots.run(private_view.as_ref().unwrap_or(view), command, fetch)
                    }
                    _ => run_cargo_fetch_on_host(command, fetch),
                },
            )
            .map_err(|error| {
                let context = workspace::dependencies::fetch_context(
                    job_tree.host.as_path(),
                    dependency_routes,
                );
                with_fetch_context(error, &context)
            })?;
            *advisory |= stale_lock.is_some_and(|lockfile| {
                !is_workspace || !returned_paths.contains(&lockfile.as_path())
            });
            Ok(())
        };
        prepare_cargo_checkouts(job_tree, tree, siblings, snapshots, prepare)
    });
    fetched.map_err(|error| {
        if crate::sibling_snapshots::helper::UnsettledHelper::is(&error) {
            error
        } else {
            io::Error::other(fetch_failure(stage, &error.to_string()))
        }
    })
}

/// The failure comes first: refusal details are cut to a fixed size, and a
/// lockfile with several git dependencies yields a route list long enough to
/// push Cargo's own error past the cut.
fn with_fetch_context(error: io::Error, context: &str) -> io::Error {
    if crate::sibling_snapshots::helper::UnsettledHelper::is(&error) {
        return error;
    }
    io::Error::new(error.kind(), format!("{error}; {context}"))
}

/// A failed preparation never repairs the submitted lockfile. Keep Cargo's
/// diagnostic first and suggest a caller-side update when it reports a stale lock.
fn fetch_failure(stage: &str, error: &str) -> String {
    // Cargo has worded this both "needs to be updated but --locked was passed to
    // prevent this" and "cannot update the lock file ... because --locked was
    // passed to prevent this"; the shared tail matches both. A missing lockfile
    // ends the same way, but the caller has none to update.
    if error.contains("--locked was passed to prevent this")
        && !error.contains("cannot create the lock file")
    {
        format!(
            "{stage}: {error}; Cargo.lock doesn't match Cargo.toml: update it in your \
             own checkout, then retry; preparation leaves the \
             submitted lockfile unchanged"
        )
    } else {
        format!("{stage}: {error}")
    }
}

/// The directories a job's Git may treat as repositories although another
/// account owns them: the workspace, and each place a sibling is mounted, its
/// canonical path and, when there is one, its `../<name>` alias. The sibling
/// files belong to the runner account (a snapshot, or an in-place checkout),
/// so without an entry Git inside the job refuses them as "dubious
/// ownership". Only these exact paths are listed, never a `*` wildcard.
fn safe_directories(workspace: &Path, sibling_mounts: &[(String, PathBuf)]) -> Vec<PathBuf> {
    std::iter::once(workspace.to_path_buf())
        .chain(
            sibling_mounts
                .iter()
                .map(|(_, destination)| destination.clone()),
        )
        .collect()
}

// Go checks Git status when stamping a binary. Its own cache must not mark
// clean sources as modified, even in projects without a target/ ignore rule.
fn ignore_go_cache(home: &Path) -> io::Result<()> {
    let git = home.join(".config/git");
    fs::create_dir_all(&git)?;
    fs::write(git.join("ignore"), "/target/.go/\n")
}

/// Adds `safe.directory` entries for each directory and its `.git` folder to the
/// Git config file `config`, the job's global config (`$HOME/.gitconfig`). Most
/// commands need the entry for the directory. `git clone <path>` needs the one
/// for the `.git` folder of the repository it reads from. Git reads this setting
/// only from global, system or command-line config, never from a repository's own.
fn write_safe_directories(config: &Path, directories: &[PathBuf]) -> io::Result<()> {
    for directory in directories {
        for entry in [directory.clone(), directory.join(".git")] {
            checked(
                Command::new("git")
                    .args(["config", "--file"])
                    .arg(config)
                    .args(["--add", "safe.directory"])
                    .arg(entry),
            )?;
        }
    }
    Ok(())
}

/// The read-only mounts that show each sibling to a job, as (systemd mount
/// spec, destination): one at the sibling's canonical path P and, when the
/// workspace's parent is not P's parent, one at the alias
/// `<workspace parent>/<name>` that `../<name>` resolves to. The source of
/// both is the sibling's snapshot when `snapshots` is given, otherwise the
/// in-place checkout at P.
fn sibling_mounts<'a>(
    workspace: impl Into<crate::caller_path::JobTree<'a>>,
    siblings: &[SiblingSnapshot],
    snapshots: Option<&SnapshotSiblings<'_>>,
) -> io::Result<Vec<(String, PathBuf)>> {
    let job_tree = workspace.into();
    if job_tree.host.as_path() != job_tree.caller && !siblings.is_empty() && snapshots.is_none() {
        return Err(io::Error::other(
            "mapped siblings require resolved snapshots",
        ));
    }
    let workspace = job_tree.caller;
    let mut mounts = Vec::new();
    if job_tree
        .fixed
        .is_some_and(|fixed| fixed.siblings.len() != siblings.len())
    {
        return Err(io::Error::other(
            "fixed sibling plan does not match request",
        ));
    }
    for (index, sibling) in siblings.iter().enumerate() {
        // The job sees each sibling at its caller path. Only an in-place
        // sibling is read from the host, and in-place siblings are identity
        // paths: a mapped sibling is always mounted from its snapshot.
        let plan = crate::caller_path::sibling(sibling);
        let path = Path::new(plan.caller.text());
        let source = match snapshots {
            Some(snapshots) => snapshots
                .siblings
                .iter()
                .find(|(_, canonical)| canonical == path)
                .map(|(snapshot, _)| snapshot.as_path())
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "sibling {} has no resolved snapshot",
                        path.display()
                    ))
                })?,
            None => plan.host.as_path(),
        };
        mounts.push((
            if source == path {
                word(path)?
            } else {
                bind(source, path)?
            },
            path.to_path_buf(),
        ));
        let alias = workspace
            .parent()
            .ok_or_else(|| io::Error::other("workspace parent"))?
            .join(
                path.file_name()
                    .ok_or_else(|| io::Error::other("sibling name"))?,
            );
        if alias != path {
            mounts.push((bind(source, &alias)?, alias.clone()));
        }
        if let Some(fixed) = job_tree.fixed {
            let destination = &fixed.siblings[index];
            if destination != path && destination != &alias {
                mounts.push((bind(source, destination)?, destination.clone()));
            }
        }
    }
    Ok(mounts)
}

/// Mirror the complete checkout mount stack, not just its root bind. Otherwise
/// an alias could bypass a read-only overlay such as `.git`, or miss a writable
/// target. Mount words contain no colon, so the first one separates source and destination.
fn repeat_checkout_mounts(
    caller: &Path,
    fixed: &Path,
    read_only: &mut Vec<String>,
    read_write: &mut Vec<String>,
    destinations: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let aliases: Vec<_> = destinations
        .iter()
        .filter_map(|destination| {
            destination.strip_prefix(caller).ok().map(|relative| {
                let alias = if relative.as_os_str().is_empty() {
                    fixed.to_path_buf()
                } else {
                    fixed.join(relative)
                };
                (destination, alias)
            })
        })
        .collect();
    let words: BTreeMap<_, _> = aliases
        .iter()
        .map(|(destination, alias)| Ok((word(destination)?, word(alias)?)))
        .collect::<io::Result<_>>()?;
    for mounts in [read_only, read_write] {
        let repeated: Vec<_> = mounts
            .iter()
            .filter_map(|spec| {
                let (source, destination) = spec.split_once(':').unwrap_or((spec, spec));
                words
                    .get(destination)
                    .map(|alias| format!("{source}:{alias}"))
            })
            .collect();
        mounts.extend(repeated);
    }
    let aliases: Vec<_> = aliases.into_iter().map(|(_, alias)| alias).collect();
    destinations.extend(aliases);
    Ok(())
}

impl Sandbox {
    pub(crate) fn tracking_cleanup(
        self,
        count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.runtime.track(count);
        self
    }
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(crate) fn prepare(
        id: Uuid,
        state: &Path,
        workspace: &Path,
        target: &Path,
        siblings: &[SiblingSnapshot],
        wrapper: Option<&Path>,
        slots: &Path,
        limit: u32,
    ) -> io::Result<Self> {
        // An earlier isolation test may leave this checkout root owned by the
        // job account. Restore daemon access and root ownership before Git uses
        // the workspace for the next fixture.
        if fs::symlink_metadata(workspace)?.uid() != unsafe { libc::geteuid() } {
            restore_runner_access(workspace)?;
            restore_runner_checkout_root(workspace)?;
        }
        checked(Command::new("git").args(["init", "-q"]).arg(workspace))?;
        checked(Command::new("git").arg("-C").arg(workspace).args([
            "add",
            "-f",
            "--",
            ".",
            ":(exclude)target",
            ":(exclude)**/node_modules/**",
        ]))?;
        let tree = workspace::git(workspace, &["write-tree"])?;
        Self::prepare_with_dependencies(
            id,
            state,
            workspace,
            target,
            siblings,
            wrapper,
            slots,
            limit,
            &std::collections::BTreeMap::new(),
            &BTreeMap::new(),
            &tree,
            &workspace.to_string_lossy(),
            false,
            None,
            &JavascriptTools::for_role(ToolchainRole::BuildServer),
            &JavascriptInstaller::Own,
            None,
            false,
            None,
            &[],
            None,
        )
    }

    /// `snapshots` is given in sibling snapshot mode: the job then sees each
    /// sibling's snapshot at the sibling's path, and so does the Cargo
    /// prefetch.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_with_dependencies<'a>(
        id: Uuid,
        state: &Path,
        workspace: impl Into<crate::caller_path::JobTree<'a>>,
        target: &Path,
        siblings: &[SiblingSnapshot],
        wrapper: Option<&Path>,
        slots: &Path,
        limit: u32,
        dependency_routes: &std::collections::BTreeMap<String, PathBuf>,
        undeclared_git: &BTreeMap<String, BTreeSet<String>>,
        tree: &str,
        repository: &str,
        tenant_vm: bool,
        snapshots: Option<&SnapshotSiblings<'_>>,
        javascript: &JavascriptTools,
        installer: &JavascriptInstaller<'_>,
        remote: Option<&Transport>,
        network: bool,
        cargo_home: Option<&Path>,
        returned_paths: &[&Path],
        go: Option<GoSnapshot<'_>>,
    ) -> io::Result<Self> {
        // Every filesystem step uses the host checkout; bind destinations,
        // safe.directory entries and the prefetch view use the caller path.
        let job_tree = workspace.into();
        let workspace = job_tree.host.as_path();
        let caller_workspace = job_tree.caller;
        // Refuse an unresolved mapped sibling before any preparation can read
        // or modify the unrelated host tree at its caller-spelled path.
        let sibling_mounts = sibling_mounts(job_tree, siblings, snapshots)?;
        let declared_hosts = hosts::from_tree(workspace, tree)?;
        validate_account()?;
        // Fetch from a neutral directory: Cargo does not load an uploaded
        // .cargo/config.toml (credential providers/rustc wrappers can execute
        // programs). No build.rs or test runs in this trusted preparation step.
        let mut cargo_advisory = false;
        let cargo_git_warning = {
            // Read-only default ACLs on the shared Cargo registry and Git cache
            // make newly fetched files readable to jobs without rescanning the
            // cache after every trusted dependency fetch.
            let cargo = shared_cargo_home(cargo_home)?;
            let rustup = PathBuf::from(
                host_inputs::environment("RUSTUP_HOME")
                    .ok_or_else(|| io::Error::other("RUSTUP_HOME unset"))?,
            );
            cargo_prefetch_admission_with_warning(
                id,
                network,
                prefetch_cargo_dependencies_with_advisory(
                    tenant_vm,
                    state,
                    job_tree,
                    tree,
                    siblings,
                    dependency_routes,
                    &cargo,
                    &rustup,
                    snapshots,
                    returned_paths,
                    &mut cargo_advisory,
                ),
                undeclared_git,
            )?
        };
        // A snapshot's JavaScript dependencies were installed and its Git
        // directory made independent when it was created, so in snapshot mode
        // both steps below cover the workspace alone and never touch a
        // sibling's host path.
        let in_place_siblings = if snapshots.is_some() { &[] } else { siblings };
        // Offline jobs have no route to package registries. Resolve only from
        // a checked-in lockfile, and never run package lifecycle scripts. The
        // package managers run as an account that reaches only the checkout.
        let mut prepared_javascript =
            crate::setup_log::phase("prepare javascript dependencies", || {
                prepare_javascript_checkouts(
                    workspace,
                    repository,
                    tree,
                    in_place_siblings,
                    |checkout, repository, checkout_tree| {
                        // A sibling checkout is prepared only at its own path.
                        let checkout = if checkout == workspace {
                            job_tree
                        } else {
                            checkout.into()
                        };
                        prepare_checkout_javascript(
                            installer,
                            state,
                            repository,
                            checkout,
                            checkout_tree,
                            javascript,
                        )
                    },
                )
            })?;
        if let Some(warning) = cargo_git_warning {
            prepared_javascript.warnings.insert(0, warning);
        }
        if cargo_advisory {
            prepared_javascript
                .warnings
                .insert(0, cargo_fetch::STALE_LOCK_WARNING.into());
        }
        if let Some(snapshots) = snapshots {
            for (directory, _) in &snapshots.siblings {
                prepared_javascript.warnings.extend(
                    crate::sibling_snapshots::store::javascript_warnings(directory)?,
                );
            }
        }
        // Seed the private Cargo cache from every requested checkout, just as
        // prefetch does; a sibling can lock Git commits the workspace never uses.
        // Read before dissociating: an uncommitted snapshot tree may be reachable
        // only through mirror alternates, which the repack below removes.
        // Only a job with network access gets a private cache to seed.
        let locked_git_commits = if tenant_vm && network {
            known_checkout_git_commits(job_tree, tree, siblings, snapshots)?
        } else {
            Vec::new()
        };
        // Each checkout's Git metadata is read-only inside the job. Dissociate
        // it first so Git needs neither a mirror mount nor the daemon's home.
        for path in std::iter::once(workspace.to_path_buf()).chain(
            in_place_siblings
                .iter()
                .map(|s| crate::caller_path::sibling(s).host.as_path().to_path_buf()),
        ) {
            workspace::dissociate_checkout(&path)?;
        }
        // Each job gets a private root tree so its visible mount ancestors can
        // stay root-owned even when the host checkout lives under an operator's
        // writable home directory.
        let runtime = std::sync::Arc::new(RuntimeDir(
            state.join("sandboxes").join(id.to_string()),
            std::sync::OnceLock::new(),
            std::sync::OnceLock::new(),
        ));
        let root = runtime.0.join("root");
        create_sandbox_root(&root)?;
        let host_home = runtime.0.join("home");
        let tmp = runtime.0.join("tmp");
        fs::create_dir_all(&tmp)?;
        let runner_binds = RunnerBindPlan::new(javascript, cargo_home);
        let home = runner_binds.private["home"].clone();
        fs::DirBuilder::new().mode(0o700).create(&host_home)?;
        let go_proxy = if network {
            None
        } else if let Some(snapshot) = go {
            Some(snapshot.prepare(tree, &host_home, &home, &mut prepared_javascript.warnings)?)
        } else {
            Some("off".into())
        };
        // Only existing output inodes are writable, never the directory. A job
        // must not replace a log with a symlink that the trusted reader follows.
        let output = runtime.0.join("output");
        fs::create_dir_all(&output)?;
        let mut grant_paths = Vec::new();
        let mut remote = remote;
        let output_names = output_names(
            remote.is_some_and(|r| r.has_tool(crate::remote_cache::gateway::Tool::Ccache)),
        );
        for name in &output_names {
            let file = output.join(name);
            if *name == "exit" {
                // Allocate and flush the exit block before job code can fill the
                // volume. The wrapper overwrites it without truncation.
                fs::write(&file, [b' '; 32])?;
                File::open(&file)?.sync_all()?;
            } else {
                fs::write(&file, "")?;
            }
            grant_paths.push(file);
        }
        // Use the existing stderr stream, not shell interpolation of untrusted
        // manager output. Commands with file-backed output append to this
        // prefix; commands with piped output copy it to stderr before starting.
        fs::write(output.join("stderr"), prepared_javascript.warnings.concat())?;
        // Supply only the default names and validated repository loopback
        // aliases: the job root has no resolver or host /etc/hosts to inherit.
        let hosts = runtime.0.join("hosts");
        fs::write(&hosts, format!("{JOB_HOSTS}{}", declared_hosts.concat()))?;
        // Programs on Linux tell computers apart by this file. Each job gets an
        // identity of its own, 32 lowercase hex digits like a real one.
        let machine_id = runtime.0.join("machine-id");
        fs::write(&machine_id, format!("{}\n", id.simple()))?;
        let cargo = home.join("cargo");
        let job_target = job_tree.caller_form(target);
        let mut mount_destinations = vec![
            caller_workspace.to_path_buf(),
            job_target.clone(),
            home.clone(),
            PathBuf::from("/tmp"),
        ];
        fs::create_dir_all(host_home.join("tmp"))?;
        fs::create_dir_all(host_home.join("cargo/registry"))?;
        fs::create_dir_all(host_home.join("cargo/git"))?;
        let mut safe = safe_directories(caller_workspace, &sibling_mounts);
        if let Some(fixed) = job_tree.fixed {
            safe.push(fixed.checkout.clone());
        }
        write_safe_directories(&host_home.join(".gitconfig"), &safe)?;
        ignore_go_cache(&host_home)?;
        prepare_job_home(&host_home)?;
        let shared_cargo = shared_cargo_home(cargo_home)?;
        let rustup = PathBuf::from(
            host_inputs::environment("RUSTUP_HOME")
                .ok_or_else(|| io::Error::other("RUSTUP_HOME unset"))?,
        );
        let mut read_only = Vec::new();
        for (source, destination) in &runner_binds.read_only {
            read_only.push(if source == destination {
                word(source)?
            } else {
                bind(source, destination)?
            });
            mount_destinations.push(destination.clone());
        }
        let mut path = format!(
            "{}:/usr/local/bin:/usr/bin:/bin",
            shared_cargo.join("bin").display()
        );
        if let Some((_, destination)) = job_bun_mount(javascript)? {
            path = format!("{}:{path}", destination.display());
        }
        // The shared source/index trees are immutable. Cargo's locks and cache
        // bookkeeping live in the job's private CARGO_HOME, not the shared one.
        for name in ["registry", "git"] {
            let source = shared_cargo.join(name);
            if host_inputs::is_dir(&source) {
                let destination = cargo.join(name);
                read_only.push(bind(&source, &destination)?);
                mount_destinations.push(destination);
            }
        }
        let mut read_write = vec![
            mount(workspace, caller_workspace)?,
            mount(target, &job_target)?,
            bind(&host_home, &home)?,
            bind(&tmp, &runner_binds.private["tmp"])?,
        ];
        rust_target_mount(workspace, target, &mut read_write, &mut mount_destinations)?;
        read_only.push(bind(&hosts, &runner_binds.private["hosts"])?);
        mount_destinations.push(runner_binds.private["hosts"].clone());
        read_only.push(bind(&machine_id, &runner_binds.private["machine-id"])?);
        mount_destinations.push(runner_binds.private["machine-id"].clone());
        read_only.push(bind(&output, &runner_binds.private["output"])?);
        mount_destinations.push(runner_binds.private["output"].clone());
        for name in &output_names {
            let destination = Path::new("/motor-output").join(name);
            read_write.push(bind(&output.join(name), &destination)?);
            mount_destinations.push(destination);
        }
        if workspace.join(".git").is_dir() {
            let git = workspace.join(".git");
            let destination = caller_workspace.join(".git");
            read_only.push(mount(&git, &destination)?);
            mount_destinations.push(destination);
        }
        for (mount, destination) in sibling_mounts {
            read_only.push(mount);
            mount_destinations.push(destination);
        }
        let tools = runtime.0.join("tools");
        // The tool directory carries the compiler supervisor and, with a remote
        // cache, sccache's wrapper and the forwarder.
        if wrapper.is_some() || remote.is_some() {
            use std::os::unix::fs::PermissionsExt;
            fs::create_dir_all(&tools)?;
            fs::set_permissions(&tools, fs::Permissions::from_mode(0o755))?;
            // The remote cache's job environment names this executable.
            if remote.is_some_and(|r| r.has_tool(crate::remote_cache::gateway::Tool::Sccache)) {
                let cache_wrapper = tools.join("sccache");
                fs::copy(
                    prepare_cache_readiness_probe(state)?,
                    tools.join("sccache.ready"),
                )?;
                fs::set_permissions(
                    tools.join("sccache.ready"),
                    fs::Permissions::from_mode(0o755),
                )?;
                fs::write(&cache_wrapper, include_str!("sccache-wrapper.sh"))?;
                fs::set_permissions(&cache_wrapper, fs::Permissions::from_mode(0o755))?;
                fs::write(
                    cache_wrapper.with_extension("backend"),
                    shared_cargo
                        .join("bin/sccache")
                        .to_string_lossy()
                        .as_bytes(),
                )?;
                fs::set_permissions(
                    cache_wrapper.with_extension("backend"),
                    fs::Permissions::from_mode(0o644),
                )?;
                path = format!("/motor-tools:{path}");
            }
            if let Some(transport) = remote {
                // The forwarder holds no key, so the unit may read and run it.
                let forwarder = tools.join(transport::FORWARDER_NAME);
                let prepared = prepare_cache_forwarder(state).and_then(|source| {
                    fs::copy(source, &forwarder)?;
                    fs::set_permissions(&forwarder, fs::Permissions::from_mode(0o755))
                });
                if let Err(error) = prepared {
                    transport.failed("forwarder preparation", &error);
                    remote = None;
                }
            }
            read_only.push(bind(&tools, &runner_binds.private["tools"])?);
            mount_destinations.push(runner_binds.private["tools"].clone());
        }
        let mut cache_forwarders = Vec::new();
        if let Some(remote) = remote {
            let directory = runtime.0.join("gateway");
            let job = id.to_string();
            let sockets = remote.open(&directory, &job).and_then(|sockets| {
                grant_sockets(&sockets.paths(), USER)?;
                Ok(sockets)
            });
            // Connecting needs write access to the socket file. Only this
            // unit's account gets it, and the directory is bound into this
            // unit's sandbox alone.
            match sockets {
                Ok(sockets) => match bind(&directory, &runner_binds.private["gateway"]) {
                    Ok(mount) => {
                        read_only.push(mount);
                        mount_destinations.push(runner_binds.private["gateway"].clone());
                        cache_forwarders = sockets.forwarders().to_vec();
                        let _ = runtime.2.set(sockets);
                        remote.ready();
                    }
                    Err(error) => remote.failed("socket mount", &error),
                },
                Err(error) => remote.failed("socket bind or grant", &error),
            }
        }
        // Copy the supervisor into the read-only tool mount. Bind only existing
        // slot locks read-write so jobs can acquire slots but cannot replace
        // locks or change the shared slot limit.
        let wrapper = if let Some(wrapper) = wrapper {
            let copy = tools.join("prefrontal-build-slot");
            fs::copy(wrapper, &copy)?;
            fs::write(copy.with_extension("root"), "/motor-slots")?;
            let cached = cache_forwarders
                .iter()
                .any(|f| f.tool() == crate::remote_cache::gateway::Tool::Sccache);
            fs::write(
                copy.with_extension("cache"),
                if cached { "/motor-tools/sccache" } else { "" },
            )?;
            read_only.push(bind(slots, &runner_binds.private["slots"])?);
            mount_destinations.push(runner_binds.private["slots"].clone());
            for name in std::iter::once("queue.lock".to_string())
                .chain((0..limit).map(|i| format!("{i}.lock")))
            {
                let path = slots.join(&name);
                OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&path)?;
                grant_paths.push(path.clone());
                let slot_destination = Path::new("/motor-slots").join(name);
                read_write.push(bind(&path, &slot_destination)?);
                mount_destinations.push(slot_destination);
            }
            Some(PathBuf::from("/motor-tools/prefrontal-build-slot"))
        } else {
            None
        };
        if let Some(fixed) = job_tree.fixed {
            repeat_checkout_mounts(
                caller_workspace,
                &fixed.checkout,
                &mut read_only,
                &mut read_write,
                &mut mount_destinations,
            )?;
        }
        // Build the full destination tree before root owns it; the trusted
        // daemon cannot create deeper mount ancestors after changing a parent.
        let mut root_owned = std::collections::BTreeSet::from([root.clone(), output.clone()]);
        for destination in &mount_destinations {
            prepare_root_owned_mount_ancestors(&root, destination)?;
            root_owned.extend(root_owned_mount_ancestors(&root, destination)?);
        }
        let mut root_owned: Vec<_> = root_owned.into_iter().collect();
        root_owned.sort_by_key(|path| path.components().count());
        set_sandbox_directory_owner_modes(&[
            (&root_owned, "0755"),
            (std::slice::from_ref(&tmp), "1777"),
        ])?;
        // A recursive grant restores write-bearing masks even on job-owned
        // directories, so target directories are narrowed after the last one.
        // It isn't needed below a target the job already owns: `target` walks
        // that tree once and changes only what an earlier job didn't leave ready.
        crate::setup_log::timed("grant job access", || {
            let (target_uid, target_repaired) = prepare_job_target(state, target)
                .map_err(|error| io::Error::other(format!("prepare job target: {error}")))?;
            grant_paths.push(tmp.clone());
            if target_repaired || target.parent() != Some(workspace) {
                grant_paths.push(workspace.to_path_buf());
                if !target.starts_with(workspace) {
                    grant_paths.push(target.to_path_buf());
                }
            } else {
                grant_entry(workspace)?;
                grant_paths.extend(entries_beside(workspace, target)?);
            }
            for paths in grant_paths.chunks(256) {
                self::grant_paths(&paths.iter().map(PathBuf::as_path).collect::<Vec<_>>())?;
            }
            prepare_job_checkout_root(workspace)?;
            target::restrict_directories(target, target_uid, target_repaired)
        })?;
        Ok(Self {
            // Caller IDs can repeat across instances, so their units need fresh
            // identities.
            id: Uuid::now_v7(),
            root,
            home,
            cargo,
            rustup,
            path,
            read_only,
            read_write,
            wrapper,
            prepared_javascript_directories: prepared_javascript.directories,
            runtime,
            retain_failed: false,
            #[cfg(test)]
            parent_umask: 0o022,
            #[cfg(test)]
            memory_floor_gib: None,
            slice_budget: std::sync::Mutex::new(None),
            network: false,
            go_proxy,
            tenant_vm: false,
            private_pids: true,
            cargo_image: None,
            shared_cargo: cargo_home.map(Path::to_path_buf),
            boat_profile: false,
            boat_memory_max: None,
            pid_init: None,
            provider_unset_env: Vec::new(),
            cache_forwarders,
            cache_generation: None,
            cargo_overlays: None,
            locked_git_commits,
            pipestatus: false,
        })
    }

    pub(crate) fn with_cache_generation(
        mut self,
        generation: Option<std::sync::Arc<crate::remote_cache::provisioning::ActiveGeneration>>,
    ) -> Self {
        if !self.cache_forwarders.is_empty() {
            self.cache_generation = generation;
        }
        self
    }

    pub(crate) fn cache_generation(
        &self,
    ) -> Option<(
        &crate::remote_cache::provisioning::ActiveGeneration,
        &[transport::Forwarder],
    )> {
        self.cache_generation
            .as_deref()
            .map(|generation| (generation, self.cache_forwarders.as_slice()))
    }

    pub(crate) fn go_proxy(&self) -> Option<&str> {
        self.go_proxy.as_deref()
    }

    /// Puts one line for each warning before the job's own error output.
    pub(crate) fn warn_job(&self, warnings: &[String]) -> io::Result<()> {
        use std::io::Write;
        if warnings.is_empty() {
            return Ok(());
        }
        let mut stderr = fs::OpenOptions::new()
            .append(true)
            .open(self.runtime.0.join("output/stderr"))?;
        for warning in warnings {
            writeln!(stderr, "warning: {warning}.")?;
        }
        Ok(())
    }

    /// See [`Sandbox::retain_failed`].
    pub(crate) fn retaining_failed_units(mut self) -> Self {
        self.retain_failed = true;
        self
    }
    pub(crate) fn in_tenant_vm(mut self, enabled: bool) -> Self {
        self.tenant_vm = enabled;
        self
    }
    pub(crate) fn with_cargo_image(mut self, image: Option<PathBuf>) -> Self {
        self.cargo_image = image;
        self
    }
    pub(crate) fn with_boat_profile(
        mut self,
        enabled: bool,
        private_pids: bool,
        memory_max: Option<u64>,
    ) -> Self {
        self.boat_profile = enabled;
        self.private_pids = private_pids;
        self.boat_memory_max = if enabled { memory_max } else { None };
        self
    }
    pub(crate) fn with_boat_temporary_paths(mut self) -> io::Result<Self> {
        // Do not depend on systemd's version-specific PrivateTmp /var/tmp
        // backing. Bind /var/tmp to runtime/tmp, the same quota-covered XFS
        // scratch already mounted at /tmp.
        let destination = Path::new("/var/tmp");
        prepare_root_owned_mount_ancestors(&self.root, destination)?;
        let ancestors = root_owned_mount_ancestors(&self.root, destination)?;
        set_sandbox_directory_owner_modes(&[(&ancestors, "0755")])?;
        self.read_write
            .push(bind(&self.runtime.0.join("tmp"), destination)?);
        Ok(self)
    }
    /// The job identity for Boat units that cannot use PrivatePIDs. Only those
    /// units use it; see [`Sandbox::uses_pid_init`].
    pub(crate) fn with_pid_init(mut self, identity: Option<pid_init::JobIdentity>) -> Self {
        self.pid_init = identity;
        self
    }
    /// Boat sandboxes start the unit as root and run
    /// the runner's PID namespace init in front of the wrapper.
    fn uses_pid_init(&self) -> bool {
        self.boat_profile && !self.private_pids
    }
    fn setup_error_path(&self) -> PathBuf {
        self.runtime
            .0
            .join("output")
            .join(pid_init::SETUP_ERROR_FILE)
    }
    pub(crate) fn without_provider_environment(mut self, names: &[String]) -> Self {
        self.provider_unset_env = names.to_vec();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_memory_floor_gib(mut self, floor_gib: Option<u64>) -> Self {
        self.memory_floor_gib = floor_gib;
        self
    }

    /// Pin the jobs slice limits a unit would observe at launch, without
    /// running systemctl; production reads them from the slice itself.
    #[cfg(test)]
    pub(crate) fn with_slice_budget(self, budget: crate::systemd::JobMemoryBudget) -> Self {
        self.slice_budget.lock().unwrap().replace(budget);
        self
    }

    pub(crate) fn with_network(mut self) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        if self.tenant_vm && !self.boat_profile {
            let shared = shared_cargo_home(self.shared_cargo.as_deref())?;
            self.cargo_overlays = Some(crate::setup_log::timed(
                "prepare private cargo cache",
                || {
                    cargo_overlay::Plan::prepare(
                        &self.runtime.0,
                        &shared,
                        &self.cargo,
                        &mut self.read_only,
                        &mut self.read_write,
                        &self.locked_git_commits,
                        self.cargo_image.as_deref(),
                    )
                },
            )?);
        }
        let resolver = self.runtime.0.join("resolv.conf");
        // Jobs reach only IPv4 addresses, so a name's IPv6 addresses are useless
        // and must not be the whole answer when the IPv4 reply is lost.
        fs::write(
            &resolver,
            "options no-aaaa\nnameserver 1.1.1.1\nnameserver 9.9.9.9\n",
        )?;
        fs::set_permissions(&resolver, fs::Permissions::from_mode(0o444))?;
        grant(&resolver)?;
        self.read_only
            .push(bind(&resolver, Path::new("/etc/resolv.conf"))?);
        self.network = true;
        self.go_proxy = None;
        Ok(self)
    }

    /// Inspect real unit arguments without starting a service or preparing any
    /// mounts. The runtime path must remain absent so there is nothing to reclaim.
    #[cfg(test)]
    pub(crate) fn environment_test_arguments(
        scratch: &Path,
        tenant_vm: bool,
        env: &[(String, String)],
    ) -> io::Result<Vec<std::ffi::OsString>> {
        let sandbox = Self {
            id: Uuid::now_v7(),
            root: scratch.join("root"),
            home: PathBuf::from("/motor-home"),
            cargo: PathBuf::from("/motor-home/cargo"),
            rustup: PathBuf::from("/toolchain"),
            path: "/usr/bin:/bin".into(),
            read_only: Vec::new(),
            read_write: Vec::new(),
            wrapper: None,
            prepared_javascript_directories: Vec::new(),
            runtime: std::sync::Arc::new(RuntimeDir(
                scratch.join("unprepared"),
                std::sync::OnceLock::new(),
                std::sync::OnceLock::new(),
            )),
            retain_failed: false,
            network: false,
            go_proxy: Some("off".into()),
            tenant_vm,
            private_pids: true,
            boat_profile: false,
            boat_memory_max: None,
            pid_init: None,
            provider_unset_env: Vec::new(),
            cache_forwarders: Vec::new(),
            cache_generation: None,
            cargo_overlays: None,
            cargo_image: None,
            shared_cargo: None,
            locked_git_commits: Vec::new(),
            pipestatus: false,
            parent_umask: 0o022,
            memory_floor_gib: None,
            slice_budget: std::sync::Mutex::new(None),
        };
        let command = sandbox.command("true", scratch, env, false, &[], 2)?;
        Ok(command.get_args().map(|arg| arg.to_owned()).collect())
    }

    #[cfg(test)]
    fn command(
        &self,
        command: &str,
        cwd: &Path,
        env: &[(String, String)],
        durable: bool,
        cpus: &[u32],
        requested_vcpus: u32,
    ) -> io::Result<Command> {
        self.command_for_resources(
            command,
            cwd,
            env,
            durable,
            cpus,
            crate::backend::JobResources::unstated(requested_vcpus),
        )
    }

    fn command_for_resources(
        &self,
        command: &str,
        cwd: &Path,
        env: &[(String, String)],
        durable: bool,
        cpus: &[u32],
        resources: crate::backend::JobResources,
    ) -> io::Result<Command> {
        let pid_init = if self.uses_pid_init() {
            Some(self.pid_init.as_ref().ok_or_else(|| {
                io::Error::other(
                    "a Boat job without PrivatePIDs needs the job account's identity for its PID namespace init",
                )
            })?)
        } else {
            None
        };
        let mut cmd = crate::privilege::command("/usr/bin/systemd-run");
        // sccache statistics are captured whenever the unit has an sccache socket.
        let cached = self
            .cache_forwarders
            .iter()
            .any(|forwarder| forwarder.tool() == crate::remote_cache::gateway::Tool::Sccache);
        // Output is a read-only directory with fixed writable file bind mounts,
        // so an exit file cannot be created or replaced by rename here. A normal
        // exit overwrites a preallocated block without truncation; if the shell is killed mid-write, the failed
        // unit retains its status for the engine's systemd fallback to read.
        let shell = if durable && cached {
            "IFS= read -r -n 1 || exit 125; umask 022; /bin/bash -c \"$1\" </dev/null >/motor-output/stdout 2>/motor-output/stderr; code=$?; sccache --show-stats --stats-format=json >/motor-output/cache-stats 2>/dev/null || true; printf '%s\\n' \"$code\" 1<>/motor-output/exit; exit \"$code\""
        } else if durable {
            "IFS= read -r -n 1 || exit 125; umask 022; /bin/bash -c \"$1\" </dev/null >/motor-output/stdout 2>/motor-output/stderr; code=$?; printf '%s\\n' \"$code\" 1<>/motor-output/exit; exit \"$code\""
        } else {
            "IFS= read -r -n 1 || exit 125; umask 022; exec /bin/bash -c \"$1\" </dev/null"
        };
        let shell = if fs::metadata(self.runtime.0.join("output/stderr"))
            .is_ok_and(|file| file.len() > 0)
        {
            if durable {
                shell.replace("2>/motor-output/stderr", "2>>/motor-output/stderr")
            } else {
                shell.replacen(
                    "umask 022; ",
                    "umask 022; /bin/cat -- /motor-output/stderr >&2; ",
                    1,
                )
            }
        } else {
            shell.to_string()
        };
        let shell = if durable && self.pipestatus {
            pipeline::with_recorder(&shell)
        } else {
            shell
        };
        let shell = with_ccache_statistics(
            &shell,
            durable
                && self
                    .cache_forwarders
                    .iter()
                    .any(|f| f.tool() == crate::remote_cache::gateway::Tool::Ccache),
        );
        let shell = with_cache_forwarders(&shell, &self.cache_forwarders)?;
        cmd.args([
            "--wait",
            "--service-type=exec",
            // The job command is shell source, not systemd command-line syntax.
            // Leave dollar expansion to Bash inside the job's environment.
            "--expand-environment=no",
        ])
        .arg(format!("--unit={}", unit(self.id)));
        cmd.args(crate::systemd::JOB_MEMORY_PROPERTIES);
        // Repository builds need more than systemd's 1024 soft default; keep
        // its existing hard ceiling.
        cmd.arg("--property=LimitNOFILE=65536:524288");
        if self.tenant_vm {
            cmd.args(tenant_unit_properties());
        }
        let mut unset_environment = if self.boat_profile {
            crate::systemd::provider_names(
                "",
                self.provider_unset_env
                    .iter()
                    .cloned()
                    .chain(env.iter().map(|(key, _)| key.clone())),
            )?
        } else {
            Vec::new()
        };
        if self.network {
            // Removing the input value alone would still leave any value
            // from the systemd manager's environment in the job.
            unset_environment.push(CARGO_NET_OFFLINE.into());
        }
        if !unset_environment.is_empty() {
            cmd.arg(format!(
                "--property=UnsetEnvironment={}",
                unset_environment.join(" ")
            ));
        }
        if self.boat_profile {
            // No ProcSubset=pid: like build-server jobs, Boat jobs see /proc/stat,
            // /proc/meminfo and the other non-process entries, which tools such
            // as ps read. A Boat sandbox VM admits one job, so those entries
            // describe only that job's machine. ProtectProc=invisible below still
            // hides other accounts' processes, and ProtectKernelTunables keeps
            // /proc/sys read-only.
            cmd.arg("--property=TasksMax=4096");
            // No CPUQuota here and no AllowedCPUs below: the job is alone on a
            // machine that is paid for as a whole, so cores beyond its
            // requested vCPUs would only sit idle.
        }
        if self.private_pids {
            cmd.arg("--property=PrivatePIDs=yes");
        }
        if durable {
            // Inheriting --pipe stderr would let a job forge launcher accounting
            // through its parent's descriptors. Only stdin crosses the boundary.
            for (property, mode, path) in [
                ("StandardInput", "file", self.runtime.0.join("gate")),
                (
                    "StandardOutput",
                    "append",
                    self.runtime.0.join("output/stdout"),
                ),
                (
                    "StandardError",
                    "append",
                    self.runtime.0.join("output/stderr"),
                ),
            ] {
                let path = path
                    .to_str()
                    .ok_or_else(|| io::Error::other("non-UTF-8 sandbox stream path"))?;
                cmd.arg(format!("--property={property}={mode}:{path}"));
            }
        } else {
            cmd.args(["--quiet", "--pipe"]);
        }
        if self.retain_failed {
            cmd.arg("--property=CollectMode=inactive");
        } else {
            cmd.arg("--collect");
        }
        if !cpus.is_empty() && !self.boat_profile {
            cmd.arg(format!(
                "--property=AllowedCPUs={}",
                crate::cpu::format_list(cpus)
            ));
        }
        // The fallback follows leased vCPUs, even when CPU placement is smaller.
        #[cfg(test)]
        let memory_max = crate::backend::memory_max(resources.vcpus, self.memory_floor_gib);
        #[cfg(not(test))]
        let memory_max = crate::backend::memory_max(resources.vcpus);
        // Only tenant jobs use a host-verified cap; all limits still pass
        // through the slice clamp below.
        let memory_max = if self.tenant_vm && !self.boat_profile {
            resources
                .memory_mib
                .map(|mib| mib.saturating_mul(1 << 20))
                .unwrap_or(memory_max)
        } else {
            memory_max
        };
        // A job's limit is a ceiling, while the shared slice's is a budget: a
        // request larger than the slice can never be honoured, so the unit asks
        // for the slice's own `MemoryMax` instead. An overrun still ends as an
        // OOM kill, either from the slice or from the unit's own limit. With no
        // observed budget (a command built before any unit started), the
        // requested limit stands as it always has.
        let memory_max = self.boat_memory_max.unwrap_or(memory_max);
        let memory_max = crate::backend::job_memory_limit(
            memory_max,
            self.slice_budget
                .lock()
                .unwrap()
                .map_or(crate::systemd::NO_JOB_MEMORY_BUDGET, |budget| budget.max),
        );
        cmd.arg(format!("--property=MemoryMax={memory_max}"));
        // Match the host's executable /dev/shm policy while bounding this
        // job's private tmpfs to the same memory limit as the service.
        cmd.arg(format!(
            "--property=TemporaryFileSystem=/dev/shm:mode=1777,nosuid,nodev,size={memory_max}"
        ));
        // The PID namespace init must start as root. It drops to the same
        // identity itself, from the job account's numeric ids.
        if pid_init.is_none() {
            cmd.arg(format!("--property=User={USER}"))
                .arg(format!("--property=Group={USER}"));
        }
        for property in [
            "NoNewPrivileges=yes",
            "CapabilityBoundingSet=",
            "ProtectSystem=strict",
            "ProtectHome=tmpfs",
            "PrivateTmp=yes",
            "PrivateDevices=yes",
            "PrivateNetwork=yes",
            "ProtectProc=invisible",
            "IgnoreSIGPIPE=no",
            // RestrictSUIDSGID is deliberately off. Its seccomp filter cannot
            // inspect openat2's arguments, so it fails every openat2 with ENOSYS,
            // and GNU tar 1.35 extracts through openat2 without falling back.
            // Set-id bits a job writes gain nothing: every job runs under
            // NoNewPrivileges as the one job account, and nothing outside a job
            // executes job-written files.
            "RestrictNamespaces=yes",
            "ProtectKernelTunables=yes",
            "ProtectKernelModules=yes",
            "ProtectControlGroups=yes",
            "MountAPIVFS=yes",
            "KillMode=control-group",
            "TimeoutStopSec=2s",
            "SendSIGKILL=yes",
        ] {
            // The PID namespace init needs these capabilities to create the
            // namespace, mount its /proc and change identity, and the seccomp
            // filter must let it create a PID namespace. It empties the
            // bounding set and adds its own filter refusing new PID namespaces
            // before the wrapper runs, so the job ends up with the values below.
            let property = match property {
                "CapabilityBoundingSet=" if pid_init.is_some() => {
                    format!("CapabilityBoundingSet={}", pid_init::UNIT_CAPABILITIES)
                }
                "RestrictNamespaces=yes" if pid_init.is_some() => "RestrictNamespaces=pid".into(),
                property => property.to_owned(),
            };
            cmd.arg(format!("--property={property}"));
        }
        #[cfg(test)]
        let parent_umask = self.parent_umask;
        #[cfg(not(test))]
        let parent_umask = 0o022;
        cmd.arg(format!("--property=UMask={parent_umask:04o}"));
        let mut read_write = self.read_write.clone();
        if pid_init.is_some() {
            read_write.push(bind(
                &self.setup_error_path(),
                &Path::new("/motor-output").join(pid_init::SETUP_ERROR_FILE),
            )?);
        }
        for (key, value) in [
            ("RootDirectory", plain_path(&self.root)?.to_owned()),
            ("WorkingDirectory", plain_path(cwd)?.to_owned()),
            ("BindReadOnlyPaths", self.read_only.join(" ")),
            ("BindPaths", read_write.join(" ")),
        ] {
            cmd.arg(format!("--property={key}={value}"));
        }
        let mut env: BTreeMap<_, _> = env.iter().cloned().collect();
        let tmp = self.home.join("tmp").to_string_lossy().into_owned();
        for (key, value) in [
            ("HOME", self.home.to_string_lossy().into_owned()),
            ("CARGO_HOME", self.cargo.to_string_lossy().into_owned()),
            ("RUSTUP_HOME", self.rustup.to_string_lossy().into_owned()),
            ("USER", USER.into()),
            ("LOGNAME", USER.into()),
            ("SHELL", "/bin/bash".into()),
            // Override inherited/caller paths even if a client bypasses the
            // engine's allowlist. All temp-directory conventions use job scratch.
            ("TMPDIR", tmp.clone()),
            ("TMP", tmp.clone()),
            ("TEMP", tmp),
            ("PATH", self.path.clone()),
        ] {
            env.insert(key.into(), value);
        }
        cargo_offline_environment(&mut env, self.network);
        set_go_proxy(&mut env, self.go_proxy());
        cross_compilers::arm64_windows(&mut env, &cross_compilers::root());
        cross_compilers::android(&mut env, &cross_compilers::android_root());
        if pid_init.is_some() {
            pid_init::refuse_loader_environment(env.keys().map(String::as_str))?;
        }
        for (key, value) in env {
            cmd.arg(format!("--setenv={key}={value}"));
        }
        // Hold the service at this stdin gate until the durable job record is
        // written; EOF on daemon crash exits without running the command. The
        // one-byte release switches the command's stdin to /dev/null so the
        // still-open gate writer cannot block ordinary input reads.
        // Cancellation cannot precede creation of an untracked privileged job.
        let wrapper = ["/bin/bash", "-c", &*shell, USER, command];
        match pid_init {
            Some(identity) => cmd.args(pid_init::exec_start(identity, &wrapper)),
            None => cmd.args(wrapper),
        };
        Ok(cmd)
    }

    #[cfg(test)]
    /// Low-level sandbox fixture only: no runner request or durable job path, so source is not sealed.
    pub(crate) fn launch(
        &self,
        command: &str,
        cwd: &Path,
        env: &[(String, String)],
    ) -> io::Result<platform::Launch> {
        self.launch_inner(
            command,
            cwd,
            env,
            false,
            &[],
            crate::backend::JobResources::unstated(0),
        )
    }
    pub(crate) fn launch_durable_for_resources(
        &self,
        command: &str,
        cwd: &Path,
        env: &[(String, String)],
        cpus: &[u32],
        resources: crate::backend::JobResources,
        sources: crate::source_seal::Sources<'_>,
    ) -> io::Result<platform::Launch> {
        let sealed = sources.seal(self.id, &self.prepared_javascript_directories)?;
        let launched = self.launch_inner(command, cwd, env, true, cpus, resources);
        if launched.is_err() {
            discard_unstarted(self.id);
            if let Err(cleanup) = sealed.failed_launch() {
                return Err(io::Error::other(format!(
                    "{}; source unseal: {cleanup}",
                    launched.err().unwrap()
                )));
            }
        }
        launched
    }
    fn launch_inner(
        &self,
        command: &str,
        cwd: &Path,
        env: &[(String, String)],
        durable: bool,
        cpus: &[u32],
        resources: crate::backend::JobResources,
    ) -> io::Result<platform::Launch> {
        // Resolved before the unit exists and kept for the command built below.
        self.slice_budget
            .lock()
            .unwrap()
            .replace(crate::systemd::read_job_memory_budget()?);
        #[cfg(test)]
        crate::test_cleanup::record_unit(self.id, cwd);
        #[cfg(test)]
        let test_guard = crate::test_cleanup::LaunchGuard(platform::ProcessIdentity {
            pid: 0,
            start: 0,
            unit: Some(self.id),
        });
        if self.uses_pid_init() {
            use std::os::unix::fs::OpenOptionsExt;
            // The init reports a setup failure here, while still root. The file
            // is root-owned 0600, so the job cannot open it afterwards.
            let mut report = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(self.setup_error_path())?;
            report.write_all(&[b' '; pid_init::REPORT_BYTES])?;
            report.sync_all()?;
        }
        let gate = if durable {
            use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
            let path = self.runtime.0.join("gate");
            let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
            if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // Opening both ends avoids blocking systemd's pre-exec FIFO open.
            // The manager opens stdin before chroot/User=; jobs cannot reopen
            // this daemon-owned FIFO for writing.
            Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(path)?,
            )
        } else {
            None
        };
        let mut child = self
            .command_for_resources(command, cwd, env, durable, cpus, resources)?
            .env_clear()
            .stdin(if durable {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let started = Instant::now();
        if !crate::systemd::wait_until_active(
            &unit(self.id),
            || Ok(child.try_wait()?.is_some() || started.elapsed() > Duration::from_secs(15)),
            std::thread::sleep,
        )? {
            discard_unstarted(self.id);
            let _ = child.kill();
            let output = child.wait_with_output()?;
            // A PID namespace init that failed before the unit counted as
            // started left its reason here, not in systemd-run's output.
            let setup = fs::read_to_string(self.setup_error_path()).unwrap_or_default();
            return Err(io::Error::other(format!(
                "sandbox did not start: {}{}",
                String::from_utf8_lossy(&output.stderr),
                setup.trim_end()
            )));
        }
        let active_at = Instant::now();
        if let Some(overlays) = &self.cargo_overlays {
            match overlays.setup(self.id) {
                Ok(elapsed) => {
                    tracing::info!(job_id = %self.id, elapsed_ms = elapsed.as_millis(), "Cargo overlay namespace setup finished");
                    #[cfg(test)]
                    println!("CARGO_OVERLAY_MOUNT_MS={}", elapsed.as_millis());
                }
                Err(error) => {
                    discard_unstarted(self.id);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
        }
        if let Err(error) = allow_low_ports(self.id) {
            discard_unstarted(self.id);
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(format!("sandbox did not start: {error}")));
        }
        if self.network {
            if let Err(error) = crate::network::linux::attach(self.id) {
                discard_unstarted(self.id);
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other(format!(
                    "sandbox network setup failed: {error}"
                )));
            }
            tracing::info!(job_id = %self.id, elapsed_us = active_at.elapsed().as_micros(), "network active-to-attach finished");
            #[cfg(test)]
            if std::env::var_os("MOTOR_NET_MEASURE_ATTACH").is_some() {
                println!("MOTOR_NET_ATTACH_US {}", active_at.elapsed().as_micros());
            }
        }
        let Some(mut identity) = platform::identity(child.id() as i32) else {
            // The launcher can be OOM-killed after the service became active.
            // The stdin gate is still closed: discard the unit before reporting
            // a setup refusal, rather than abandoning an unrecorded service.
            discard_unstarted(self.id);
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(
                "sandbox did not start: sandbox client vanished",
            ));
        };
        identity.unit = Some(self.id);
        Ok(platform::Launch {
            #[cfg(test)]
            _test_guard: test_guard,
            durable_output: durable,
            identity,
            stdout: unsafe { File::from_raw_fd(child.stdout.take().unwrap().into_raw_fd()) },
            stderr: unsafe { File::from_raw_fd(child.stderr.take().unwrap().into_raw_fd()) },
            gate: gate.unwrap_or_else(|| unsafe {
                File::from_raw_fd(child.stdin.take().unwrap().into_raw_fd())
            }),
            runtime: Some(self.runtime.clone()),
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod javascript_time_tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn old_time(path: &Path) -> SystemTime {
        let old = UNIX_EPOCH + Duration::new(1_000_000_000, 123_456_789);
        File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old))
            .unwrap();
        old
    }

    #[test]
    fn javascript_preparation_raises_each_tracked_parent_of_recreated_modules() {
        let scratch = cortexkit_test_support::ScratchDir::new("javascript-module-times");
        let root = scratch.join("repo");
        let tools_dir = scratch.join("tools");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&tools_dir).unwrap();
        for name in ["npm", "node"] {
            symlink("/bin/true", tools_dir.join(name)).unwrap();
        }
        for path in [
            "package.json",
            "package-lock.json",
            "member/source",
            "untouched/source",
        ] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), "{}").unwrap();
        }
        workspace::git(&root, &["init", "-q"]).unwrap();
        workspace::git(&root, &["add", "."]).unwrap();
        let tree = workspace::git(&root, &["write-tree"]).unwrap();
        let tracked = javascript_tracked_tree(&root, tree.trim()).unwrap();
        let old = old_time(&root.join("untouched"));
        let tools = JavascriptTools::at(ToolchainRole::BuildServer, &tools_dir, &tools_dir);
        let prepared = prepare_javascript_advisory(&root, "repo", &tracked, &tools, |_, _| {
            for directory in [PathBuf::new(), PathBuf::from("member")] {
                fs::create_dir(root.join(&directory).join("node_modules")).unwrap();
                // Emulate a restored dependency tree carrying older metadata.
                old_time(&root.join(directory));
            }
            Ok(())
        })
        .unwrap();
        assert!(prepared.warnings.is_empty());
        for directory in ["", "member"] {
            assert!(
                fs::metadata(root.join(directory))
                    .unwrap()
                    .modified()
                    .unwrap()
                    > old,
                "{directory}"
            );
        }
        assert_eq!(
            fs::metadata(root.join("untouched"))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
    }
}

/// Rust jobs use one fixed CARGO_TARGET_DIR on every runner. Bind it to the
/// job's own target folder.
pub(crate) fn rust_target_mount(
    workspace: &Path,
    target: &Path,
    read_write: &mut Vec<String>,
    destinations: &mut Vec<PathBuf>,
) -> io::Result<()> {
    if workspace.join("Cargo.toml").is_file() {
        read_write.push(bind(target, Path::new(crate::compile_cache::TARGET))?);
        destinations.push(PathBuf::from(crate::compile_cache::TARGET));
    }
    Ok(())
}

fn prepare_cache_readiness_probe(state: &Path) -> io::Result<PathBuf> {
    prepare_embedded_tool(state, "sccache-ready", include_str!("sccache-ready.rs.in"))
}

/// The remote cache forwarder, built from the source embedded in the runner.
pub(crate) fn prepare_cache_forwarder(state: &Path) -> io::Result<PathBuf> {
    prepare_embedded_tool(
        state,
        transport::FORWARDER_NAME,
        include_str!("cache-forwarder.rs.in"),
    )
}

/// Compiles a dependency-free helper from `source`, embedded in the runner,
/// into the state directory once per source digest.
fn prepare_embedded_tool(state: &Path, name: &str, source: &str) -> io::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(source));
    let output = state.join(format!("{name}-{digest}"));
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(output.with_extension("lock"))?;
    crate::setup_control::lock_file(&lock)?;
    if !output.is_file() {
        let source_path = output.with_extension("rs");
        fs::write(&source_path, source)?;
        let temporary = output.with_extension(format!("{}.tmp", Uuid::now_v7()));
        let result = checked(
            Command::new("rustc")
                .arg(&source_path)
                .args(["--edition=2021", "-O", "-o"])
                .arg(&temporary),
        );
        fs::remove_file(source_path)?;
        result?;
        fs::rename(temporary, &output)?;
    }
    Ok(output)
}
const SYSTEM_READ_PATHS: [&str; 13] = [
    "/usr",
    "/bin",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
    "/etc/alternatives",
    "/etc/ssl/certs",
    // OpenSSL's default config under /usr/lib/ssl points here.
    "/etc/ssl/openssl.cnf",
    // Fontconfig's config: without it, programs that draw text can't resolve
    // generic families such as "serif" to the image's fonts and have no cache
    // folder, so they print errors and fall back to a built-in face.
    "/etc/fonts",
    // Debian's OpenJDK keeps its configuration here and links to it from
    // /usr/lib/jvm. `java` doesn't start without the linked lib/jvm.cfg.
    "/etc/java-21-openjdk",
];

/// Runner-owned mounts, independent of workspace, target-folder and sibling
/// binds. Admission reserves destinations across all job variants,
/// including optional tools, not their host sources.
struct RunnerBindPlan {
    read_only: Vec<(PathBuf, PathBuf)>,
    private: BTreeMap<&'static str, PathBuf>,
}

impl RunnerBindPlan {
    fn new(javascript: &JavascriptTools, cargo_home: Option<&Path>) -> Self {
        let mut read_only: Vec<_> = SYSTEM_READ_PATHS
            .into_iter()
            .filter(|path| host_inputs::exists(Path::new(path)))
            .map(|path| (PathBuf::from(path), PathBuf::from(path)))
            .collect();
        if let Some(rustup) = host_inputs::environment("RUSTUP_HOME") {
            read_only.push((PathBuf::from(&rustup), PathBuf::from(rustup)));
        }
        if let Ok(cargo) = shared_cargo_home(cargo_home) {
            let bin = cargo.join("bin");
            read_only.push((bin.clone(), bin));
        }
        if host_inputs::is_dir(javascript.bun_dir()) {
            read_only.push((javascript.bun_dir().into(), JOB_BUN_DIR.into()));
        }
        #[cfg(test)]
        EXTRA_RUNNER_BINDS.with(|extra| read_only.extend(extra.borrow().iter().cloned()));
        let private = [
            ("home", "/motor-home"),
            ("tmp", "/tmp"),
            ("hosts", "/etc/hosts"),
            ("machine-id", "/etc/machine-id"),
            ("output", "/motor-output"),
            ("tools", "/motor-tools"),
            ("slots", "/motor-slots"),
            ("target", crate::compile_cache::TARGET),
            ("gateway", transport::SANDBOX_SOCKETS),
        ]
        .into_iter()
        .map(|(key, path)| (key, PathBuf::from(path)))
        .collect();
        Self { read_only, private }
    }

    fn destinations(self) -> Vec<PathBuf> {
        self.read_only
            .into_iter()
            .map(|(_, destination)| destination)
            .chain(self.private.into_values())
            .collect()
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static EXTRA_RUNNER_BINDS: std::cell::RefCell<Vec<(PathBuf, PathBuf)>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn reserved_destinations(config: &crate::Config) -> Vec<PathBuf> {
    let mut destinations = RunnerBindPlan::new(
        &JavascriptTools::for_config(config),
        config.cargo_home.as_deref(),
    )
    .destinations();
    if config.tenant_vm && !config.boat_profile && config.job_network.is_some() {
        destinations.push(cargo_overlay::LAYERS.into());
    }
    destinations
}

/// Host sources shared by job and snapshot-helper sandboxes.
pub(crate) fn reserved_bind_sources(config: &crate::Config) -> Vec<PathBuf> {
    let mut sources: Vec<_> = SYSTEM_READ_PATHS.into_iter().map(PathBuf::from).collect();
    if let Ok(cargo) = config.cargo_home() {
        sources.extend([cargo.join("bin"), cargo.join("registry"), cargo.join("git")]);
    }
    if let Some(rustup) = host_inputs::environment("RUSTUP_HOME") {
        sources.push(rustup.into());
    }
    sources.push(JavascriptTools::for_config(config).bun_dir().into());
    sources
}

#[cfg(test)]
mod fixed_path_tests {
    use super::*;

    #[test]
    fn repeats_every_checkout_overlay_with_its_original_mode_and_source() {
        let caller = Path::new("/caller/repo with escape");
        let fixed = Path::new("/w/acct-test/key/repository");
        let host = Path::new("/runner/private/job");
        let mut read_only = vec![
            bind(&host.join(".git"), &caller.join(".git")).unwrap(),
            bind(
                Path::new("/runtime/config"),
                &caller.join("config/readonly"),
            )
            .unwrap(),
            word(Path::new("/caller/repo with escape-other")).unwrap(),
        ];
        let mut read_write = vec![
            bind(host, caller).unwrap(),
            bind(Path::new("/writer/target"), &caller.join("target")).unwrap(),
            bind(
                Path::new("/runtime/writable"),
                &caller.join("config/writable"),
            )
            .unwrap(),
            word(Path::new("/motor-home")).unwrap(),
        ];
        let mut destinations = vec![
            caller.to_path_buf(),
            caller.join(".git"),
            caller.join("target"),
            caller.join("config/readonly"),
            caller.join("config/writable"),
            PathBuf::from("/caller/repo with escape-other"),
            PathBuf::from("/motor-home"),
        ];
        let original_ro = read_only.clone();
        let original_rw = read_write.clone();
        repeat_checkout_mounts(
            caller,
            fixed,
            &mut read_only,
            &mut read_write,
            &mut destinations,
        )
        .unwrap();
        assert_eq!(&read_only[..original_ro.len()], original_ro);
        assert_eq!(&read_write[..original_rw.len()], original_rw);
        assert_eq!(
            &read_only[original_ro.len()..],
            [
                bind(&host.join(".git"), &fixed.join(".git")).unwrap(),
                bind(Path::new("/runtime/config"), &fixed.join("config/readonly")).unwrap(),
            ]
        );
        assert_eq!(
            &read_write[original_rw.len()..],
            [
                bind(host, fixed).unwrap(),
                bind(Path::new("/writer/target"), &fixed.join("target")).unwrap(),
                bind(
                    Path::new("/runtime/writable"),
                    &fixed.join("config/writable")
                )
                .unwrap(),
            ]
        );
        for relative in ["", ".git", "target", "config/readonly", "config/writable"] {
            assert!(destinations.contains(&fixed.join(relative)));
        }
    }

    #[test]
    fn identity_mounts_repeat_from_the_host_not_the_caller_alias() {
        let caller = Path::new("/caller/repo");
        let fixed = Path::new("/w/account/key/repo");
        let mut ro = vec![word(&caller.join(".git")).unwrap()];
        let mut rw = vec![word(caller).unwrap()];
        let mut destinations = vec![caller.to_path_buf(), caller.join(".git")];
        repeat_checkout_mounts(caller, fixed, &mut ro, &mut rw, &mut destinations).unwrap();
        assert_eq!(ro[1], "/caller/repo/.git:/w/account/key/repo/.git");
        assert_eq!(rw[1], "/caller/repo:/w/account/key/repo");
    }

    #[test]
    fn fixed_siblings_use_snapshots_at_all_three_safe_directories() {
        let scratch = cortexkit_test_support::ScratchDir::new("fixed-sibling-mounts");
        let config = crate::Config::new(scratch.join("state"), "main");
        let sibling = SiblingSnapshot {
            canonical_path: "/source/commons".into(),
            commit: "a".repeat(40),
            tree_hash: "b".repeat(40),
            base_commit: None,
        };
        let snapshot = scratch.join("snapshot");
        let snapshots = SnapshotSiblings {
            config: &config,
            siblings: vec![(snapshot.clone(), PathBuf::from(&sibling.canonical_path))],
        };
        let fixed = crate::caller_path::FixedPaths {
            checkout: "/w/account/key/repository".into(),
            siblings: vec!["/w/account/key/commons".into()],
        };
        let caller = Path::new("/caller/worktree");
        let tree = crate::caller_path::JobTree::new(Path::new("/host/worktree"), caller)
            .with_fixed(Some(&fixed));
        let mounts = sibling_mounts(tree, &[sibling], Some(&snapshots)).unwrap();
        let expected: Vec<_> = [
            PathBuf::from("/source/commons"),
            PathBuf::from("/caller/commons"),
            PathBuf::from("/w/account/key/commons"),
        ]
        .into_iter()
        .map(|destination| (bind(&snapshot, &destination).unwrap(), destination))
        .collect();
        assert_eq!(mounts, expected);
        let mut safe = safe_directories(caller, &mounts);
        safe.push(fixed.checkout);
        let file = scratch.join("gitconfig");
        write_safe_directories(&file, &safe).unwrap();
        let listed = workspace::git(
            &scratch,
            &[
                "config",
                "--file",
                file.to_str().unwrap(),
                "--get-all",
                "safe.directory",
            ],
        )
        .unwrap();
        assert_eq!(
            listed.lines().collect::<Vec<_>>(),
            [
                "/caller/worktree",
                "/caller/worktree/.git",
                "/source/commons",
                "/source/commons/.git",
                "/caller/commons",
                "/caller/commons/.git",
                "/w/account/key/commons",
                "/w/account/key/commons/.git",
                "/w/account/key/repository",
                "/w/account/key/repository/.git",
            ]
        );
    }
}
