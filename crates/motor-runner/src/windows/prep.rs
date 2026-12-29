use super::*;
use crate::{caller_path, go_modules, setup_control};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::Write,
};

pub(super) mod cargo_selection;
mod go_proxy;
pub(super) mod local_registry_retry;
pub(super) mod registry_lock;

#[derive(Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub(crate) mirror: PathBuf,
    pub(crate) commit: String,
    pub(crate) destination: String,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Plan {
    pub(super) staging: PathBuf,
    pub(super) snapshots: Vec<Snapshot>,
    pub(super) routes: BTreeMap<String, PathBuf>,
    pub(super) workspace: String,
    // Both prep paths take this value from the typed caller path in RunPlan.
    #[serde(default, rename = "cwd")]
    pub(super) caller_cwd: Option<String>,
    pub(super) tree_hash: String,
}
pub(crate) fn mapped(path: &str) -> io::Result<PathBuf> {
    motor_winagent::mapped_cwd(path)?;
    Ok(PathBuf::from("m").join(path.trim_start_matches('/')))
}

/// Keep the failed operation and path when an OS error leaves preparation.
pub(crate) fn error_at_path(operation: &str, path: &Path, error: io::Error) -> io::Error {
    if setup_control::is_stopped(&error) {
        return error;
    }
    io::Error::new(
        error.kind(),
        format!("{operation} {}: {error}", path.display()),
    )
}

fn snapshot_error(
    snapshot: &Snapshot,
    entry: &str,
    operation: &str,
    path: &Path,
    error: io::Error,
) -> io::Error {
    error_at_path(
        &format!("{operation} snapshot={} entry={entry} at", snapshot.commit),
        path,
        error,
    )
}

pub(super) struct PreparedTree {
    pub(super) mtimes: super::source_mtimes::Record,
    pub path: PathBuf,
    pub lease: super::bun::Lease,
    /// Lines for the start of the job's error output.
    pub warnings: String,
    pub source_plan: motor_winagent::source_seal::Plan,
    pub source_read_only: bool,
}

pub(super) fn prepare(
    config: &Config,
    trees: &Trees,
    setup: &Setup,
    staging: &Path,
) -> io::Result<PreparedTree> {
    prepare_with_go(config, trees, setup, staging, go_modules::prepare)
}

fn prepare_with_go(
    config: &Config,
    trees: &Trees,
    setup: &Setup,
    staging: &Path,
    prepare_go: impl FnOnce(
        &go_modules::Control<'_>,
        caller_path::HostPath<'_>,
        &str,
        &Path,
        caller_path::HostPath<'_>,
    ) -> io::Result<go_modules::Outcome>,
) -> io::Result<PreparedTree> {
    setup_control::check()?;
    let enclosing_deadline = std::time::Instant::now() + config.setup_limits.total;
    #[cfg(windows)]
    super::ensure_parent_guard(config)?;
    let request = &setup.request;
    mapped(
        crate::caller_path::request(request)
            .caller_workspace_key
            .text(),
    )?;
    mapped(crate::caller_path::run(request).caller_cwd.text())?;
    let run_paths = caller_path::run(request);
    let cwd = run_paths
        .host_cwd
        .as_path()
        .strip_prefix(caller_path::request(request).caller_workspace_key.text())
        .map_err(|_| {
            invalid(format!(
                "cwd outside snapshot: {}",
                run_paths.caller_cwd.text()
            ))
        })?;
    let mirror = trees.mirror(
        crate::caller_path::request(request)
            .caller_repository_root
            .text(),
    );
    // An absent lockfile is valid for non-Cargo jobs. Check the tree first so
    // a corrupt mirror or unreadable lockfile is not mistaken for absence.
    let lockfile = if crate::workspace::git(
        &mirror,
        &[
            "ls-tree",
            "--name-only",
            &request.snapshot_commit,
            "--",
            "Cargo.lock",
        ],
    )?
    .is_empty()
    {
        String::new()
    } else {
        crate::workspace::git(
            &mirror,
            &["show", &format!("{}:Cargo.lock", request.snapshot_commit)],
        )?
    };
    let routes = trees.dependency_fetch_routes(&request.git_dependencies, &lockfile);
    setup_control::check()?;
    let (routes, missing) = routes?;
    if !missing.is_empty() {
        return Err(invalid(missing.join("; ")));
    }
    validate_lock(&lockfile, &routes)?;
    let locks: Vec<_> = routes
        .values()
        .map(|path| trees.dependency_lock(path))
        .collect();
    let guards = locks
        .iter()
        .map(|lock| setup_control::lock(lock))
        .collect::<io::Result<Vec<_>>>()?;
    let refreshed = trees.refresh_dependency_aliases(&lockfile, &routes);
    setup_control::check()?;
    refreshed?;
    let mut snapshots = vec![Snapshot {
        mirror: trees.mirror(
            crate::caller_path::request(request)
                .caller_repository_root
                .text(),
        ),
        commit: request.snapshot_commit.clone(),
        destination: crate::caller_path::request(request)
            .caller_workspace_key
            .text()
            .clone(),
    }];
    for sibling in &request.siblings {
        setup_control::check()?;
        mapped(crate::caller_path::sibling(sibling).caller.text())?;
        snapshots.push(Snapshot {
            mirror: trees.mirror(crate::caller_path::sibling(sibling).caller.text()),
            commit: sibling.commit.clone(),
            destination: crate::caller_path::sibling(sibling).caller.text().clone(),
        });
    }
    #[cfg(windows)]
    let routes = super::trusted_prep::copy_routes(staging, &routes)?;
    let plan = Plan {
        staging: staging.into(),
        snapshots,
        routes,
        workspace: crate::caller_path::request(request)
            .caller_workspace_key
            .text()
            .clone(),
        caller_cwd: Some(crate::caller_path::run(request).caller_cwd.text().clone()),
        tree_hash: request.tree_hash.clone(),
    };
    let plan_path = staging.join("prepare.json");
    atomic_json(&plan_path, &plan)
        .map_err(|error| super::vm::path_error("write preparation plan", &plan_path, error))?;
    #[cfg(not(windows))]
    config
        .windows_prepare
        .as_ref()
        .expect("a test supplies the preparation")(&plan_path)?;
    #[cfg(windows)]
    execute_with_registry(&plan_path, |job_staging, strict, optional, routes| {
        super::trusted_prep::prepare_local_registry(config, job_staging, strict, optional, routes)
    })?;
    drop(guards);
    let checkouts = plan
        .snapshots
        .iter()
        .map(|snapshot| {
            setup_control::check()?;
            mapped(&snapshot.destination).map(|path| staging.join(path))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut warnings = String::new();
    let lease = super::bun::prepare(
        config,
        setup.id,
        staging,
        crate::caller_path::request(request)
            .caller_repository_root
            .text(),
        &checkouts,
        &mut warnings,
    )?;
    let caches = config.windows.as_ref().unwrap().caches();
    let regular_files: BTreeSet<String> = read_json(&staging.join("source-regular.json"))?;
    let members: BTreeSet<String> = read_json(&staging.join("source-members.json"))?;
    let selection = source_plan(&regular_files, request)?;
    let concurrent_jobs = config.windows.as_ref().unwrap().concurrent_jobs;
    let mut sealed = BTreeSet::new();
    for path in &selection.plan.files {
        setup_control::check()?;
        sealed.insert(format!("m/{path}"));
    }
    let (mtimes, times) = super::source_mtimes::prepare(
        &mtime_trees(&plan.snapshots)?,
        staging,
        super::source_mtimes::Store::File(&caches.disk(&plan.workspace)),
        &caches.source_mtimes(&plan.workspace),
        super::source_mtimes::Policy {
            exported: &members,
            sealed: &sealed,
            concurrent_jobs,
            validate_path: |path| {
                setup_control::check()?;
                motor_winagent::validate_archive_path(path)
            },
        },
        std::time::SystemTime::now(),
    )?;
    if request.network != Some(motor_protocol::Network::Outbound) {
        let _step = setup_control::enter("prepare Go dependencies");
        let stop = setup_control::stop_check();
        let control = go_modules::Control::new(&stop, enclosing_deadline);
        let cargo_home = staging.join("cargo-home");
        go_proxy::check_cargo_home(&cargo_home)?;
        let outcome = prepare_go(
            &control,
            caller_path::host(&mirror),
            &plan.tree_hash,
            cwd,
            caller_path::host(&cargo_home),
        )
        .map_err(|error| {
            // Go preparation sanitizes transport errors. Recover the typed
            // setup stop so cancellation uses the usual quiet exit path.
            if error.kind() == io::ErrorKind::Interrupted {
                setup_control::check().err().unwrap_or(error)
            } else {
                error
            }
        })?;
        go_proxy::check_transport(&cargo_home, outcome, &mut warnings)?;
    }
    // Everything the job receives is staged now. This is the only time the
    // files are packed and checked here; the guest checks what it unpacks.
    super::prep_error::step("build job archive", staging, || {
        build_tar_with_times(staging, &times)
    })?;
    let tar = staging.join("tree.tar");
    if selection.unprotected_count > 0 {
        tracing::warn!(job_id = %setup.id, unprotected_count = selection.unprotected_count,
            unprotected_paths = ?selection.unprotected_examples, selected_count = selection.plan.count(),
            "Windows tracked source protection is incomplete");
    }
    Ok(PreparedTree {
        mtimes,
        path: tar,
        lease,
        warnings,
        source_read_only: selection.unprotected_count == 0,
        source_plan: selection.plan,
    })
}

pub(crate) struct SourceSelection {
    pub plan: motor_winagent::source_seal::Plan,
    pub unprotected_count: usize,
    pub unprotected_examples: Vec<String>,
}

pub(crate) fn source_plan(
    regular_files: &BTreeSet<String>,
    request: &motor_protocol::Run,
) -> io::Result<SourceSelection> {
    let workspace = crate::caller_path::request(request)
        .caller_workspace_key
        .text();
    let prefix = format!(
        "{}/",
        mapped(workspace)?.to_string_lossy().replace('\\', "/")
    );
    let returned = super::agent::return_request(request);
    let exemptions: BTreeSet<_> = returned
        .paths
        .iter()
        .filter(|path| motor_winagent::returned::validate_relative(path).is_ok())
        .map(|path| format!("{prefix}{path}").to_lowercase())
        .collect();
    let mut files = motor_winagent::source_seal::PlanBuilder::default();
    let mut unprotected_count = 0;
    let mut unprotected_examples = Vec::new();
    for path in regular_files {
        setup_control::check()?;
        if exemptions.contains(&path.to_lowercase()) {
            continue;
        }
        // Dependency installation can link node_modules to writable storage.
        // Leave those paths usable, but count tracked entries as unprotected.
        if path
            .split('/')
            .any(|name| motor_winagent::bun::is_node_modules(name.as_ref()))
        {
            unprotected_count += 1;
            if unprotected_examples.len() < 5 {
                unprotected_examples.push(path.clone());
            }
            continue;
        }
        // Include transferred repositories outside the primary workspace too:
        // their edits would otherwise be lost, and primary return exemptions
        // do not apply to them. The guest source root replaces the archive's m/.
        files.push(
            path.strip_prefix("m/")
                .ok_or_else(|| invalid("non-source path in accepted regular manifest"))?
                .to_owned(),
        )?;
    }
    Ok(SourceSelection {
        plan: files.finish()?,
        unprotected_count,
        unprotected_examples,
    })
}

pub(super) fn validate_git_source_url(url: &str) -> io::Result<()> {
    // The Git source URL is only an identifier that Cargo rewrites to a local
    // mirror, so accept the same schemes as the Linux runner, including an
    // ssh username such as `git@`, and reject any password.
    if !crate::workspace::dependencies::valid_url(url) {
        return Err(invalid(format!("unsupported Git bundle source URL: {url}")));
    }
    Ok(())
}

pub(super) fn local_registry_source_config(
    local_registry: &Path,
    source_name: &str,
) -> io::Result<String> {
    if !local_registry.is_absolute()
        || local_registry
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(invalid(format!(
            "local Cargo registry path must be absolute and normalized: {}",
            local_registry.display()
        )));
    }
    let path = local_registry
        .to_str()
        .ok_or_else(|| invalid("local Cargo registry path is not UTF-8"))?
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    Ok(format!(
        "[source.crates-io]\nreplace-with = \"{source_name}\"\n\n[source.{source_name}]\nlocal-registry = \"{path}\"\n"
    ))
}

fn validate_lock(lock: &str, routes: &BTreeMap<String, PathBuf>) -> io::Result<()> {
    for url in routes.keys() {
        setup_control::check()?;
        validate_git_source_url(url)?;
    }
    let value: toml::Value = toml::from_str(lock).map_err(invalid)?;
    for package in value
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        setup_control::check()?;
        if let Some(source) = package.get("source").and_then(toml::Value::as_str) {
            if source == "registry+https://github.com/rust-lang/crates.io-index"
                || source == "sparse+https://index.crates.io/"
            {
                continue;
            }
            if let Some(git) = source.strip_prefix("git+") {
                let url = git.split(['?', '#']).next().unwrap_or(git);
                if routes.contains_key(url) {
                    validate_git_source_url(url)?;
                    continue;
                }
            }
            return Err(invalid(format!(
                "unsupported or undeclared dependency source: {source}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn mtime_trees(snapshots: &[Snapshot]) -> io::Result<Vec<crate::source_mtimes::Tree>> {
    snapshots
        .iter()
        .map(|snapshot| {
            Ok(crate::source_mtimes::Tree {
                destination: snapshot.destination.clone(),
                prefix: mapped(&snapshot.destination)?,
                entries: git(
                    snapshot,
                    &["ls-tree", "-r", "-z", "--full-tree", &snapshot.commit],
                )?
                .stdout,
            })
        })
        .collect()
}

pub(crate) fn git(snapshot: &Snapshot, args: &[&str]) -> io::Result<std::process::Output> {
    git_in(snapshot, &snapshot.mirror, args)
}

/// Runs Git with the objects of `snapshot`'s mirror and the settings and
/// attributes in `git_dir`.
fn git_in(snapshot: &Snapshot, git_dir: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    let mut command = Command::new(if cfg!(windows) {
        r"C:\Program Files\Git\cmd\git.exe"
    } else {
        "/usr/bin/git"
    });
    command
        .env_clear()
        .env(
            "PATH",
            if cfg!(windows) {
                r"C:\Windows\System32;C:\Program Files\Git\cmd"
            } else {
                "/usr/bin:/bin"
            },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .arg("-c")
        .arg(format!("safe.directory={}", snapshot.mirror.display()))
        .env("GIT_OBJECT_DIRECTORY", snapshot.mirror.join("objects"))
        .arg("--git-dir")
        .arg(git_dir)
        .args(args);
    #[cfg(windows)]
    command.env("SYSTEMROOT", "C:\\Windows");
    let output = setup_control::output(&mut command)?;
    if !output.status.success() {
        return Err(invalid(String::from_utf8_lossy(&output.stderr)));
    }
    Ok(output)
}

/// The tar of all files of the snapshot's commit. `git archive` leaves out
/// `export-ignore` files and rewrites `export-subst` ones, which would give the
/// job other sources than the commit holds. Only `info/attributes` outranks the
/// attributes in the commit, and the mirror is shared, so the archive is made
/// through an empty repository of its own in the job's staging folder.
fn source_archive(staging: &Path, snapshot: &Snapshot) -> io::Result<Vec<u8>> {
    let repository = staging.join("archive.git");
    match fs::remove_dir_all(&repository) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    for directory in ["info", "objects", "refs"] {
        fs::create_dir_all(repository.join(directory))?;
    }
    fs::write(repository.join("HEAD"), "ref: refs/heads/none\n")?;
    fs::write(
        repository.join("config"),
        if snapshot.commit.len() == 64 {
            "[core]\n\trepositoryformatversion = 1\n\tbare = true\n[extensions]\n\tobjectformat = sha256\n"
        } else {
            "[core]\n\trepositoryformatversion = 0\n\tbare = true\n"
        },
    )?;
    fs::write(
        repository.join("info/attributes"),
        "* -export-ignore -export-subst\n",
    )?;
    let archive = git_in(
        snapshot,
        &repository,
        &[
            "archive",
            "--format=tar",
            &format!("{}^{{tree}}", snapshot.commit),
        ],
    )?;
    fs::remove_dir_all(&repository)?;
    Ok(archive.stdout)
}

/// Refuses an archive that doesn't hold exactly the files in `listing`, the
/// `ls-tree -r -z` output of its commit. A job without some of its sources
/// could pass because the failing test was never there.
fn check_complete(
    snapshot: &Snapshot,
    archived: &BTreeSet<String>,
    listing: &[u8],
) -> io::Result<()> {
    let mut committed = BTreeSet::new();
    for entry in listing.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
        let (header, name) = entry
            .iter()
            .position(|b| *b == b'\t')
            .map(|tab| (&entry[..tab], &entry[tab + 1..]))
            .ok_or_else(|| invalid("malformed Git tree entry"))?;
        // A submodule has no files here; the archive holds an empty folder.
        if !header.windows(8).any(|word| word == b" commit ") {
            committed.insert(String::from_utf8_lossy(name).into_owned());
        }
    }
    let missing = committed.difference(archived);
    let extra = archived.difference(&committed);
    let (missing_count, extra_count) = (missing.clone().count(), extra.clone().count());
    let Some(example) = missing.chain(extra).next() else {
        return Ok(());
    };
    Err(invalid(format!(
        "the source files prepared for {} are not those of commit {}: {missing_count} missing and {extra_count} unexpected, for example {example:?}",
        snapshot.destination, snapshot.commit
    )))
}

fn stage_snapshots(plan: &Plan) -> io::Result<(Vec<PathBuf>, BTreeSet<String>, BTreeSet<String>)> {
    let mut roots = Vec::new();
    let mut cases = BTreeMap::new();
    let mut members = BTreeSet::new();
    let mut regular_files = BTreeSet::new();
    for (index, snapshot) in plan.snapshots.iter().enumerate() {
        setup_control::check()?;
        let root = plan.staging.join(mapped(&snapshot.destination)?);
        if roots
            .iter()
            .any(|other: &PathBuf| root.starts_with(other) || other.starts_with(&root))
        {
            return Err(invalid(format!(
                "overlapping snapshot: {}",
                snapshot.destination
            )));
        }
        if index == 0 {
            let tree = git(
                snapshot,
                &["rev-parse", &format!("{}^{{tree}}", snapshot.commit)],
            )?;
            let computed = String::from_utf8_lossy(&tree.stdout);
            if computed.trim() != plan.tree_hash {
                return Err(Trees::tree_hash_mismatch(
                    &snapshot.mirror,
                    &plan.tree_hash,
                    computed.trim(),
                ));
            }
        }
        fs::create_dir_all(&root)
            .map_err(|error| snapshot_error(snapshot, ".", "create directory", &root, error))?;
        let archive = source_archive(&plan.staging, snapshot)?;
        let mut archived = BTreeSet::new();
        for entry in tar::Archive::new(io::Cursor::new(archive)).entries()? {
            setup_control::check()?;
            let mut entry = entry?;
            let name = entry
                .path()?
                .to_str()
                .ok_or_else(|| invalid("non-UTF8 snapshot path"))?
                .trim_end_matches('/')
                .to_owned();
            let transferred = format!("{}/{}", mapped(&snapshot.destination)?.display(), name);
            #[cfg(windows)]
            let transferred = transferred.replace('\\', "/");
            motor_winagent::validate_archive_path(&transferred)?;
            check_case(&transferred, &mut cases)?;
            if !members.insert(transferred.clone()) {
                return Err(invalid(format!("duplicate snapshot path: {transferred}")));
            }
            let kind = entry.header().entry_type();
            if !kind.is_dir() {
                archived.insert(name.clone());
            }
            if kind.is_symlink() {
                // Git for Windows checks out symlinks as files by default. Stage the
                // target text instead, so transferred snapshots contain no links.
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| invalid(format!("snapshot link without target: {transferred}")))?
                    .into_owned();
                let path = root.join(&name);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        snapshot_error(snapshot, &name, "create parent directory", parent, error)
                    })?;
                }
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|error| {
                        snapshot_error(snapshot, &name, "create symlink-text file", &path, error)
                    })?
                    .write_all(&target)
                    .map_err(|error| {
                        snapshot_error(snapshot, &name, "write symlink-text file", &path, error)
                    })?;
                continue;
            }
            if !kind.is_file() && !kind.is_dir() {
                return Err(invalid(format!(
                    "snapshot special file: {}/{name}",
                    snapshot.destination
                )));
            }
            if kind.is_file() {
                regular_files.insert(transferred);
            }
            let path = root.join(&name);
            if kind.is_dir() {
                fs::create_dir_all(&path).map_err(|error| {
                    snapshot_error(snapshot, &name, "create directory", &path, error)
                })?;
            } else {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|error| {
                        snapshot_error(snapshot, &name, "create parent directory", parent, error)
                    })?;
                }
                // Entries were checked for traversal, collisions and special files.
                // Create new files explicitly so a denial identifies the exact
                // operation, rather than disappearing inside tar's unpack helper.
                // Preserve file mtimes and Unix modes; directory times follow
                // child creation in this fresh tree, not the archive timestamp.
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|error| {
                        snapshot_error(snapshot, &name, "create file", &path, error)
                    })?;
                let copied = io::copy(&mut CheckedReader(&mut entry), &mut file);
                setup_control::check()?;
                copied
                    .map_err(|error| snapshot_error(snapshot, &name, "write file", &path, error))?;
                let modified = std::time::UNIX_EPOCH
                    .checked_add(std::time::Duration::from_secs(entry.header().mtime()?))
                    .ok_or_else(|| {
                        invalid(format!(
                            "snapshot={} entry={name}: timestamp out of range",
                            snapshot.commit
                        ))
                    })?;
                file.set_times(fs::FileTimes::new().set_modified(modified))
                    .map_err(|error| {
                        snapshot_error(snapshot, &name, "set file timestamp", &path, error)
                    })?;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(
                    &path,
                    fs::Permissions::from_mode(entry.header().mode()? & 0o777),
                )
                .map_err(|error| {
                    snapshot_error(snapshot, &name, "set permissions", &path, error)
                })?;
            }
        }
        let listing = git(
            snapshot,
            &["ls-tree", "-r", "-z", "--full-tree", &snapshot.commit],
        )?;
        check_complete(snapshot, &archived, &listing.stdout)?;
        roots.push(root);
    }
    // Preserve the accepted regular-file set before dependency preparation can
    // add generated files or turn symlink-text entries into ordinary files.
    atomic_json(&plan.staging.join("source-regular.json"), &regular_files)?;
    atomic_json(&plan.staging.join("source-members.json"), &members)?;
    Ok((roots, members, regular_files))
}

pub(crate) fn execute_with_registry(
    plan_path: &Path,
    prepare_registry: impl FnOnce(
        &Path,
        &[cargo_selection::Lock],
        &[cargo_selection::Lock],
        &BTreeMap<String, PathBuf>,
    ) -> io::Result<Vec<String>>,
) -> io::Result<()> {
    let plan: Plan = read_json(plan_path)?;
    let (roots, members, regular_files) =
        super::prep_error::step("extract snapshots", &plan.staging, || {
            stage_snapshots(&plan)
        })?;
    // Native prep never runs checkout Cargo on the host. Unused Git manifest
    // entries in the job workspace need no bundle; locked sources need routes.
    let selection = cargo_selection::select(&plan, &roots, &members, &regular_files)?;
    super::prep_error::step("stage dependencies", &plan.staging, || {
        let mut accepted: Vec<_> = selection
            .strict
            .iter()
            .map(|lock| lock.manifest.clone())
            .collect();
        if !selection.strict.is_empty() || !selection.optional.is_empty() {
            accepted.extend(prepare_registry(
                &plan.staging,
                &selection.strict,
                &selection.optional,
                &plan.routes,
            )?);
        }
        setup_control::check()?;
        write_prepared_manifests(&plan.staging, &accepted)
    })
}

fn write_prepared_manifests(staging: &Path, accepted: &[String]) -> io::Result<()> {
    atomic_json(
        &staging
            .join("cargo-home")
            .join(motor_winagent::CARGO_FETCH_MANIFESTS),
        &accepted,
    )
}

fn check_case(path: &str, cases: &mut BTreeMap<String, String>) -> io::Result<()> {
    let mut prefix = String::new();
    for component in path.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(component);
        if let Some(original) = cases.insert(prefix.to_lowercase(), prefix.clone()) {
            if original != prefix {
                return Err(invalid(format!("case collision: {prefix} and {original}")));
            }
        }
    }
    Ok(())
}

fn validate_dependencies(
    value: &toml::Value,
    manifest: &Path,
    roots: &[PathBuf],
    git_routes: Option<&BTreeMap<String, PathBuf>>,
    files: &BTreeSet<PathBuf>,
    pending: &mut Vec<PathBuf>,
) -> io::Result<()> {
    if let Some(table) = value.as_table() {
        for (key, value) in table {
            setup_control::check()?;
            if matches!(
                key.as_str(),
                "dependencies" | "dev-dependencies" | "build-dependencies" | "patch" | "replace"
            ) {
                pending.extend(check_sources(value, manifest, roots, git_routes, files)?);
            } else {
                validate_dependencies(value, manifest, roots, git_routes, files, pending)?;
            }
        }
    }
    Ok(())
}
fn check_sources(
    value: &toml::Value,
    manifest: &Path,
    roots: &[PathBuf],
    git_routes: Option<&BTreeMap<String, PathBuf>>,
    files: &BTreeSet<PathBuf>,
) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    if let Some(table) = value.as_table() {
        if let Some(path) = table.get("path").and_then(toml::Value::as_str) {
            let resolved = super::local_path::resolve(manifest, roots, path)?;
            if !files.contains(&resolved.join("Cargo.toml")) {
                return Err(invalid("path dependency has no tracked Cargo.toml"));
            }
            paths.push(resolved);
        }
        if let Some(url) = table.get("git").and_then(toml::Value::as_str) {
            if git_routes.is_some_and(|routes| !routes.contains_key(url)) {
                return Err(invalid(format!(
                    "unsupported or undeclared git dependency: {url}"
                )));
            }
        }
        if let Some(registry) = table.get("registry").and_then(toml::Value::as_str) {
            if registry != "crates-io" {
                return Err(invalid(format!("off-registry dependency: {registry}")));
            }
        }
        for value in table.values() {
            setup_control::check()?;
            paths.extend(check_sources(value, manifest, roots, git_routes, files)?);
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod security_path_tests {
    use super::*;
    #[test]
    fn cargo_path_sources_use_tracked_lexical_paths_without_opening_them() {
        let root = PathBuf::from("unmaterialized-checkout");
        let files = BTreeSet::from([root.join("vendor/Cargo.toml")]);
        let routes = BTreeMap::new();
        let value: toml::Value = toml::from_str("path = '../vendor'").unwrap();
        check_sources(
            &value,
            &root.join("project"),
            std::slice::from_ref(&root),
            Some(&routes),
            &files,
        )
        .unwrap();
        for local in [
            r"\\evil\share",
            "C:/host",
            "",
            "/host",
            r"foo\bar",
            "../../outside",
            "../missing",
        ] {
            let value: toml::Value =
                toml::from_str(&format!("path = {}", serde_json::to_string(local).unwrap()))
                    .unwrap();
            assert!(check_sources(
                &value,
                &root.join("project"),
                std::slice::from_ref(&root),
                Some(&routes),
                &files
            )
            .is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn staged_sources_are_all_files_of_the_commit_with_their_own_contents() {
        use cortexkit_test_support::ScratchDir;
        let scratch = ScratchDir::new("windows-export-attributes");
        let repo = scratch.join("repo");
        fs::create_dir_all(repo.join("tests/nested")).unwrap();
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        run(&["init", "-q"]);
        for (path, text) in [
            (
                ".gitattributes",
                "/tests export-ignore\nversion.txt export-subst\nwindows.txt text eol=crlf\n",
            ),
            ("tests/nested/case.rs", "test"),
            ("tests/.gitattributes", "*.rs export-ignore\n"),
            ("version.txt", "$Format:%H$"),
            ("windows.txt", "line\n"),
        ] {
            fs::write(repo.join(path), text).unwrap();
        }
        run(&["add", "."]);
        run(&["commit", "-qm", "sources"]);
        let plan = Plan {
            staging: scratch.join("staging"),
            snapshots: vec![Snapshot {
                mirror: repo.join(".git"),
                commit: run(&["rev-parse", "HEAD"]),
                destination: "/work/main".into(),
            }],
            routes: BTreeMap::new(),
            workspace: "/work/main".into(),
            caller_cwd: None,
            tree_hash: run(&["rev-parse", "HEAD^{tree}"]),
        };
        let (roots, ..) = stage_snapshots(&plan).unwrap();
        let read = |path: &str| fs::read_to_string(roots[0].join(path)).unwrap();
        assert_eq!(read("tests/nested/case.rs"), "test");
        assert_eq!(read("version.txt"), "$Format:%H$");
        // Other attributes still apply.
        assert_eq!(read("windows.txt"), "line\r\n");
        assert!(!repo.join(".git/info/attributes").exists());
        assert!(!plan.staging.join("archive.git").exists());
    }

    #[test]
    fn an_archive_without_a_committed_file_is_refused_by_name() {
        let snapshot = Snapshot {
            mirror: PathBuf::new(),
            commit: "abc123".into(),
            destination: "/work/main".into(),
        };
        let listing = b"100644 blob 1\tkept.rs\x00120000 blob 2\tlink\x00160000 commit 3\tmodule\x00100644 blob 4\ttests/case.rs\0";
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        check_complete(
            &snapshot,
            &names(&["kept.rs", "link", "tests/case.rs"]),
            listing,
        )
        .unwrap();
        for (archived, counts, example) in [
            (
                names(&["kept.rs", "link"]),
                "1 missing and 0 unexpected",
                "tests/case.rs",
            ),
            (
                names(&["extra", "kept.rs", "link", "tests/case.rs"]),
                "0 missing and 1 unexpected",
                "extra",
            ),
        ] {
            let error = check_complete(&snapshot, &archived, listing)
                .unwrap_err()
                .to_string();
            assert!(error.contains(counts) && error.contains(example), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rebuilding_archive_does_not_truncate_prep_owned_link_targets() {
        use cortexkit_test_support::ScratchDir;
        let scratch = ScratchDir::new("windows-archive-link");
        let staging = scratch.join("staging");
        fs::create_dir_all(staging.join("m/project")).unwrap();
        fs::write(staging.join("m/project/file"), b"source").unwrap();
        let victim = scratch.join("victim");
        fs::write(&victim, b"host file must survive").unwrap();
        fs::hard_link(&victim, staging.join("tree.tar")).unwrap();
        build_tar(&staging).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"host file must survive");
        fs::remove_file(staging.join("tree.tar")).unwrap();
        std::os::unix::fs::symlink(&victim, staging.join("tree.tar")).unwrap();
        build_tar(&staging).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"host file must survive");
    }
}

#[cfg(test)]
pub(super) fn build_tar(staging: &Path) -> io::Result<()> {
    build_tar_with_times(staging, &BTreeMap::new())
}

/// How often the transfer archive of each staging folder was built and checked.
#[cfg(test)]
pub(crate) static ARCHIVE_WORK: std::sync::Mutex<BTreeMap<PathBuf, (usize, usize)>> =
    std::sync::Mutex::new(BTreeMap::new());

struct CheckedReader<R>(R);

fn check_archive_io() -> io::Result<()> {
    // Archive readers retry Interrupted, so let the stop escape their I/O loops.
    setup_control::check().map_err(|error| io::Error::other(error.into_inner().unwrap()))
}

impl<R: io::Read> io::Read for CheckedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_archive_io()?;
        self.0.read(buf)
    }
}

impl<R: io::Seek> io::Seek for CheckedReader<R> {
    fn seek(&mut self, position: io::SeekFrom) -> io::Result<u64> {
        check_archive_io()?;
        self.0.seek(position)
    }
}

fn validate_tree(_staging: &Path, file: &mut File) -> io::Result<()> {
    #[cfg(test)]
    {
        let mut work = ARCHIVE_WORK.lock().unwrap();
        work.entry(_staging.to_path_buf()).or_default().1 += 1;
    }
    let validated = motor_winagent::validate_tree(&mut CheckedReader(file));
    setup_control::check()?;
    validated
}

/// Build the transfer archive. A file named in `times` (archive name to Unix
/// milliseconds) carries that time; every other file carries its staged time.
pub(crate) fn build_tar_with_times(
    staging: &Path,
    times: &BTreeMap<String, u64>,
) -> io::Result<()> {
    setup_control::check()?;
    #[cfg(test)]
    {
        let mut work = ARCHIVE_WORK.lock().unwrap();
        work.entry(staging.to_path_buf()).or_default().0 += 1;
    }
    let archive = staging.join("tree.tar");
    let temporary = staging.join(format!(".tree-{}.tar", Uuid::now_v7()));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(&temporary)
        .map_err(|error| error_at_path("create fresh transfer archive", &temporary, error))?;
    let mut verification = file.try_clone()?;
    let mut builder = tar::Builder::new(file);
    let mut seen = BTreeSet::new();
    append(&mut builder, staging, &staging.join("m"), &mut seen, times)?;
    if staging.join("bun-seed").exists() {
        append(
            &mut builder,
            staging,
            &staging.join("bun-seed"),
            &mut seen,
            times,
        )?;
    }
    for name in [
        "config.toml",
        "gitconfig",
        "git-rewrites.json",
        motor_winagent::CARGO_FETCH_MANIFESTS,
        "local-registry",
        "git-mirrors",
        "registry/index",
        "registry/cache",
        "git/db",
        "git/checkouts",
        go_proxy::DIR,
    ] {
        let path = staging.join("cargo-home").join(name);
        if path.exists() {
            append(&mut builder, staging, &path, &mut seen, times)?;
        }
    }
    builder
        .finish()
        .map_err(|error| error_at_path("finish writing transfer archive", &archive, error))?;
    drop(builder);
    validate_tree(staging, &mut verification)?;
    // Replacing a name never truncates a prep-owned symlink or hard-link target.
    fs::rename(&temporary, &archive)
}
fn append(
    builder: &mut tar::Builder<File>,
    staging: &Path,
    path: &Path,
    seen: &mut BTreeSet<String>,
    times: &BTreeMap<String, u64>,
) -> io::Result<()> {
    setup_control::check()?;
    let relative = path.strip_prefix(staging).map_err(invalid)?;
    let name = relative
        .to_str()
        .ok_or_else(|| invalid(format!("non-UTF8 path: {}", path.display())))?;
    #[cfg(windows)]
    let name = name.replace('\\', "/");
    #[cfg(windows)]
    let name = name.as_str();
    motor_winagent::validate_archive_path(name)?;
    if !seen.insert(name.to_lowercase()) {
        return Err(invalid(format!("case collision: {name}")));
    }
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| error_at_path("read staged entry metadata", path, error))?;
    // The archive is built on the host, so a link here would mean the host
    // resolved one. Dependency checkouts happen inside the VM with
    // `core.symlinks=false`, so a link can only come from an unexpected
    // source, and shipping it would let it resolve in the guest.
    if metadata.is_symlink() {
        return Err(invalid(format!("link in staged tree: {name}")));
    }
    if metadata.is_dir() {
        builder.append_dir(relative, path).map_err(|error| {
            error_at_path("append directory to transfer archive from", path, error)
        })?;
        let mut entries = fs::read_dir(path)
            .map_err(|error| error_at_path("open staged directory", path, error))?
            .map(|e| {
                setup_control::check()?;
                e.map(|e| e.path())
            })
            .collect::<io::Result<Vec<_>>>()
            .map_err(|error| error_at_path("read staged directory entry", path, error))?;
        entries.sort();
        for entry in entries {
            append(builder, staging, &entry, seen, times)?;
        }
    } else if metadata.is_file() {
        let file = File::open(path)
            .map_err(|error| error_at_path("open staged file for transfer", path, error))?;
        let modified = match times.get(name) {
            Some(ms) => std::time::Duration::from_millis(*ms),
            None => metadata
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(invalid)?,
        };
        let mtime = format!("{}.{:09}", modified.as_secs(), modified.subsec_nanos());
        builder.append_pax_extensions([("mtime", mtime.as_bytes())])?;
        // The header's whole-second time matches the PAX time, for readers
        // that ignore PAX records.
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&metadata);
        header.set_mtime(modified.as_secs());
        let appended = builder.append_data(&mut header, relative, CheckedReader(file));
        setup_control::check()?;
        appended
            .map_err(|error| error_at_path("append file to transfer archive from", path, error))?;
    } else {
        return Err(invalid(format!("special file: {name}")));
    }
    Ok(())
}

pub(crate) struct LegacyCollection<'a> {
    config: &'a Config,
    id: Uuid,
    partial: PathBuf,
    file: Option<fs::File>,
    manifest_written: bool,
    published: bool,
}

impl<'a> LegacyCollection<'a> {
    pub(crate) fn new(config: &'a Config, id: Uuid) -> io::Result<Self> {
        let directory = config.state_dir().join("jobs").join(id.to_string());
        fs::create_dir_all(&directory)?;
        let partial = directory.join("windows-changes.tar.partial");
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)?;
        Ok(Self {
            config,
            id,
            partial,
            file: Some(file),
            manifest_written: false,
            published: false,
        })
    }

    pub(crate) fn finish(mut self, deleted: &[String]) -> io::Result<()> {
        let file = self.file.take().unwrap();
        file.sync_all()?;
        drop(file);
        store_collection(self.config, self.id, &self.partial, deleted)?;
        self.manifest_written = true;
        let final_path = self.partial.with_file_name("windows-changes.tar");
        crate::filesystem::rename(&self.partial, &final_path)?;
        self.published = true;
        crate::filesystem::sync_directory(final_path.parent().unwrap())
    }
}

impl Write for LegacyCollection<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.as_mut().unwrap().write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().unwrap().flush()
    }
}

impl Drop for LegacyCollection<'_> {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.published {
            // A frame, disk or validation error must never leave an archive
            // visible under the completed collection name.
            for path in std::iter::once(self.partial.clone()).chain(
                self.manifest_written
                    .then(|| self.partial.with_file_name("windows-changes.json")),
            ) {
                if let Err(error) = fs::remove_file(&path) {
                    if error.kind() != io::ErrorKind::NotFound {
                        tracing::warn!(job_id = %self.id, %error, path = %path.display(), "cannot remove incomplete Windows source collection");
                    }
                }
            }
        }
    }
}

pub(crate) fn store_collection(
    config: &Config,
    id: Uuid,
    archive: &Path,
    deleted: &[String],
) -> io::Result<()> {
    motor_winagent::validate_collection(&mut fs::File::open(archive)?)?;
    for path in deleted {
        motor_winagent::validate_archive_path(path)?;
        if !path.starts_with("m/") {
            return Err(invalid(format!(
                "deleted member is not a source path: {path}"
            )));
        }
    }
    let mut paths = deleted.to_vec();
    for entry in tar::Archive::new(fs::File::open(archive)?).entries()? {
        let entry = entry?;
        let path = entry
            .path()?
            .to_str()
            .ok_or_else(|| invalid("non-UTF8 collect path"))?
            .to_owned();
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        if !path.starts_with("m/") {
            return Err(invalid(format!(
                "collect member is not a source path: {path}"
            )));
        }
        if entry.header().entry_type().is_file() || entry.header().entry_type().is_symlink() {
            paths.push(path);
        }
    }
    paths.sort();
    paths.dedup();
    let job = config.state_dir().join("jobs").join(id.to_string());
    fs::create_dir_all(&job)
        .map_err(|error| super::vm::path_error("create collection directory", &job, error))?;
    let manifest_path = job.join("windows-changes.json");
    atomic_json(&manifest_path, &paths)
        .map_err(|error| super::vm::path_error("write collection manifest", &manifest_path, error))
}

#[cfg(test)]
mod trusted_cargo_config_tests {
    #[test]
    fn collected_links_are_only_inert_tar_bytes_on_the_host() {
        let root = ScratchDir::new("windows-collected-links");
        let config = Config::new(root.path().join("state"), "links");
        let id = Uuid::now_v7();
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, "m/escape", "/etc/shadow")
            .unwrap();
        let bytes = builder.into_inner().unwrap();
        let job = config.state_dir().join("jobs").join(id.to_string());
        let archive = job.join("windows-changes.tar");
        let mut collection = super::LegacyCollection::new(&config, id).unwrap();
        collection.write_all(&bytes).unwrap();
        assert!(!archive.exists());
        assert!(job.join("windows-changes.tar.partial").exists());
        collection.finish(&["m/deleted".into()]).unwrap();
        assert!(!job.join("windows-changes.tar.partial").exists());
        assert_eq!(
            std::fs::read(job.join("windows-changes.tar")).unwrap(),
            bytes
        );
        assert_eq!(std::fs::read_dir(&job).unwrap().count(), 2);
        assert!(!job.join("m").exists());
        let manifest: Vec<String> = read_json(&job.join("windows-changes.json")).unwrap();
        assert_eq!(manifest, ["m/deleted", "m/escape"]);
        for path in ["../outside", "cargo-home/escape", "m/../escape", "m/a\\b"] {
            assert!(
                super::store_collection(&config, Uuid::now_v7(), &archive, &[path.into()]).is_err()
            );
        }
    }

    #[test]
    fn legacy_collection_validates_before_publication_and_cleans_rejected_partial() {
        let root = ScratchDir::new("windows-invalid-collection");
        let config = Config::new(root.path().join("state"), "invalid");
        let id = Uuid::now_v7();
        let job = config.state_dir().join("jobs").join(id.to_string());
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        header.set_mode(0o644);
        builder
            .append_link(&mut header, "m/hardlink", "m/target")
            .unwrap();
        let mut collection = super::LegacyCollection::new(&config, id).unwrap();
        collection
            .write_all(&builder.into_inner().unwrap())
            .unwrap();
        assert!(job.join("windows-changes.tar.partial").exists());
        assert!(!job.join("windows-changes.tar").exists());
        assert!(!job.join("windows-changes.json").exists());
        assert!(collection.finish(&[]).is_err());
        assert!(
            !job.join("windows-changes.tar").exists(),
            "unvalidated archive was published"
        );
        assert!(!job.join("windows-changes.tar.partial").exists());
        assert!(!job.join("windows-changes.json").exists());
    }

    #[test]
    fn legacy_collection_interrupted_stream_removes_its_owned_partial() {
        let root = ScratchDir::new("windows-interrupted-collection");
        let config = Config::new(root.path().join("state"), "interrupted");
        let id = Uuid::now_v7();
        let job = config.state_dir().join("jobs").join(id.to_string());
        let mut collection = super::LegacyCollection::new(&config, id).unwrap();
        collection.write_all(b"interrupted archive").unwrap();
        assert!(
            super::LegacyCollection::new(&config, id).is_err(),
            "partial creation must not overwrite a live stream"
        );
        assert_eq!(
            fs::read(job.join("windows-changes.tar.partial")).unwrap(),
            b"interrupted archive"
        );
        drop(collection);
        assert!(!job.join("windows-changes.tar.partial").exists());
        assert!(!job.join("windows-changes.tar").exists());
    }
    use super::*;
    use cortexkit_test_support::ScratchDir;
}

#[cfg(test)]
mod git_source_validation_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    fn workspace_with_unused_git_dependency(scratch: &Path) -> PathBuf {
        let repository = scratch.join("repository");
        fs::create_dir_all(repository.join("src")).unwrap();
        fs::create_dir_all(repository.join("crates_old/nonmember/src")).unwrap();
        fs::write(
            repository.join("Cargo.toml"),
            "[workspace]\nmembers = ['.']\nexclude = ['crates_old/nonmember']\n[workspace.dependencies]\nunused = { git = 'https://example.invalid/unused.git', rev = '0123456789012345678901234567890123456789' }\n[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n",
        )
        .unwrap();
        fs::write(repository.join("src/lib.rs"), "").unwrap();
        fs::write(
            repository.join("crates_old/nonmember/Cargo.toml"),
            "[package]\nname = 'nonmember'\nversion = '0.1.0'\n[dependencies]\nunused.workspace = true\n",
        )
        .unwrap();
        fs::write(repository.join("crates_old/nonmember/src/lib.rs"), "").unwrap();
        fs::write(
            repository.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = 'fixture'\nversion = '0.1.0'\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repository)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init"]);
        git(&["add", "."]);
        git(&["commit", "-m", "fixture"]);
        let staging = scratch.join("staging");
        fs::create_dir(&staging).unwrap();
        let plan = Plan {
            staging: staging.clone(),
            snapshots: vec![Snapshot {
                mirror: repository.join(".git"),
                commit: git(&["rev-parse", "HEAD"]),
                destination: "/repository".into(),
            }],
            routes: BTreeMap::new(),
            workspace: "/repository".into(),
            caller_cwd: None,
            tree_hash: git(&["rev-parse", "HEAD^{tree}"]),
        };
        let path = staging.join("prepare.json");
        atomic_json(&path, &plan).unwrap();
        path
    }

    #[test]
    fn unused_workspace_git_dependency_passes_local_registry_prep() {
        let scratch = ScratchDir::new("windows-prep-unused-workspace-git");
        let plan_path = workspace_with_unused_git_dependency(scratch.path());
        let mut registry_called = false;
        execute_with_registry(&plan_path, |_, strict, optional, routes| {
            assert!(routes.is_empty());
            assert_eq!(strict.len(), 1);
            assert!(strict[0].packages.is_empty());
            assert!(optional.is_empty());
            registry_called = true;
            Ok(Vec::new())
        })
        .unwrap();
        assert!(registry_called);
    }

    #[test]
    fn local_registry_manifest_validation_keeps_path_and_registry_checks() {
        let root = PathBuf::from("unmaterialized-checkout");
        let files = BTreeSet::from([root.join("vendor/Cargo.toml")]);
        for (dependency, expected) in [
            ("path = '../vendor'", None),
            (
                "path = '../missing'",
                Some("path dependency has no tracked Cargo.toml"),
            ),
            ("registry = 'crates-io'", None),
            (
                "registry = 'private'",
                Some("off-registry dependency: private"),
            ),
        ] {
            let value = toml::from_str(dependency).unwrap();
            let result = check_sources(
                &value,
                &root.join("project"),
                std::slice::from_ref(&root),
                None,
                &files,
            );
            if let Some(expected) = expected {
                assert_eq!(result.unwrap_err().to_string(), expected);
            } else {
                result.unwrap();
            }
        }
    }

    fn lock_with_source(source: &str) -> String {
        format!(
            "[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\nsource = \"git+{source}?rev=main#0123456789012345678901234567890123456789\"\n"
        )
    }

    #[test]
    fn locked_git_source_requires_route_independently_of_manifest_spelling() {
        let locked_url = "https://example.invalid/fixture.git";
        let lock = lock_with_source(locked_url);
        let routes =
            BTreeMap::from([(locked_url.to_owned(), PathBuf::from("git-mirrors/fixture"))]);
        for manifest_url in [
            locked_url,
            "https://example.invalid/fixture",
            "https://example.invalid/fixture.git/",
            "https://example.invalid/fixture.git?rev=main",
        ] {
            let value = toml::from_str(&format!("git = '{manifest_url}'")).unwrap();
            check_sources(&value, Path::new("repository"), &[], None, &BTreeSet::new()).unwrap();
            validate_lock(&lock, &routes).unwrap();
            let error = validate_lock(&lock, &BTreeMap::new())
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("unsupported or undeclared dependency source: git+")
                    && error.contains(locked_url),
                "locked Git source was not refused for manifest URL {manifest_url}: {error}"
            );
        }
    }

    #[test]
    fn bundled_ssh_and_git_sources_are_accepted() {
        for url in [
            "https://example.invalid/fixture.git",
            "http://example.invalid/fixture.git",
            "ssh://git@example.invalid/fixture.git",
            "ssh://example.invalid/fixture.git",
            "git://example.invalid/fixture.git",
            "https://user@example.invalid/fixture.git",
        ] {
            let routes = BTreeMap::from([(url.to_owned(), PathBuf::from("git-mirrors/fixture"))]);
            assert!(
                validate_lock(&lock_with_source(url), &routes).is_ok(),
                "bundled Git source was refused: {url}"
            );
        }
    }

    #[test]
    fn unsupported_git_schemes_and_credentials_fail_before_fetch() {
        for url in [
            "file:///tmp/fixture.git",
            "git@github.com:cortexkit/avatar.git",
            "https://user:secret@example.invalid/fixture.git",
            "ssh://user:secret@example.invalid/fixture.git",
            "https://example.invalid/fi\u{7}xture.git",
        ] {
            let routes = BTreeMap::from([(url.to_owned(), PathBuf::from("git-mirrors/fixture"))]);
            let error = validate_lock(&lock_with_source(url), &routes)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(url),
                "Git source error did not name {url}: {error}"
            );
        }
    }

    #[test]
    fn unused_invalid_git_route_is_refused_before_fetch() {
        let url = "https://user:secret@example.invalid/unused.git";
        let routes = BTreeMap::from([(url.to_owned(), PathBuf::from("git-mirrors/unused"))]);
        let error = validate_lock("version = 3\n", &routes)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(url),
            "route error did not name {url}: {error}"
        );
    }
}

#[cfg(test)]
mod repository_cargo_source_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use std::cell::Cell;

    #[test]
    fn repository_source_override_is_named_and_rejected_before_registry_fetch() {
        let scratch = ScratchDir::new("windows-prep-source-override");
        let staging = scratch.path().join("staging");
        let repository = staging.join("m/repository");
        fs::create_dir_all(repository.join(".cargo")).unwrap();
        fs::write(repository.join("Cargo.lock"), "version = 3\n").unwrap();
        fs::write(
            repository.join(".cargo/config.toml"),
            "[source.crates-io]\nreplace-with = 'private-mirror'\n[source.private-mirror]\nregistry = 'sparse+https://mirror.invalid/index/'\n",
        )
        .unwrap();

        let plan = Plan {
            staging: staging.clone(),
            snapshots: Vec::new(),
            routes: BTreeMap::new(),
            workspace: "/repository".into(),
            caller_cwd: None,
            tree_hash: String::new(),
        };
        let plan_path = staging.join("prepare.json");
        atomic_json(&plan_path, &plan).unwrap();
        let registry_called = Cell::new(false);
        let error = execute_with_registry(&plan_path, |_, _, _, _| {
            registry_called.set(true);
            Ok(Vec::new())
        })
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("unsupported repository Cargo source configuration"),
            "unexpected registry preparation error: {error}"
        );
        assert!(error.contains("crates-io"));
        assert!(error.contains("private-mirror"));
        assert!(
            !registry_called.get(),
            "network fetch ran before config refusal"
        );
    }

    #[test]
    fn harmless_repository_cargo_build_config_is_allowed() {
        let scratch = ScratchDir::new("windows-prep-harmless-cargo-config");
        let staging = scratch.path().join("staging");
        let cargo = staging.join("m/repository/.cargo");
        fs::create_dir_all(&cargo).unwrap();
        fs::write(
            cargo.join("config.toml"),
            "[build]\ntarget-dir = 'target'\n",
        )
        .unwrap();
        let root = staging.join("m/repository");
        cargo_selection::validate_configs(&root, &root).unwrap();
    }
}

#[cfg(test)]
mod local_registry_source_config_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn written_source_path_is_absolute_and_names_the_registry_directory() {
        let scratch = ScratchDir::new("local-registry-absolute-source");
        let registry = scratch
            .path()
            .join("fetch-temp/local-registry-second-job/local-registry");
        fs::create_dir_all(&registry).unwrap();
        let config = local_registry_source_config(&registry, "motor-local").unwrap();
        let parsed: toml::Value = toml::from_str(&config).unwrap();
        let written_path = parsed["source"]["motor-local"]["local-registry"]
            .as_str()
            .expect("local-registry source path");
        assert!(Path::new(written_path).is_absolute());
        assert_eq!(PathBuf::from(written_path), registry);
    }
}

#[cfg(test)]
mod nested_lockfile_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    fn lockfile(root: &str, dependency: &str, checksum: &str) -> String {
        format!(
            "version = 4\n\n[[package]]\nname = \"{root}\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"{dependency}\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{checksum}\"\n"
        )
    }

    #[test]
    fn local_registry_lockfile_includes_nested_workspaces_with_manifests() {
        let scratch = ScratchDir::new("windows-prep-nested-lockfiles");
        let staging = scratch.path().to_path_buf();
        let root = staging.join(mapped("/repository").unwrap());
        let nested = root.join("tools/nested");
        let orphan = root.join("tools/orphan");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&orphan).unwrap();
        let root_lock = root.join("Cargo.lock");
        let root_manifest = root.join("Cargo.toml");
        let nested_lock = nested.join("Cargo.lock");
        let nested_manifest = nested.join("Cargo.toml");
        let orphan_lock = orphan.join("Cargo.lock");
        fs::write(
            &root_lock,
            lockfile("root", "root-dependency", &"a".repeat(64)),
        )
        .unwrap();
        fs::write(&root_manifest, "[package]\nname = \"root\"\n").unwrap();
        fs::write(
            &nested_lock,
            lockfile("nested", "nested-dependency", &"b".repeat(64)),
        )
        .unwrap();
        fs::write(&nested_manifest, "[package]\nname = \"nested\"\n").unwrap();
        fs::write(
            &orphan_lock,
            lockfile("orphan", "orphan-dependency", &"c".repeat(64)),
        )
        .unwrap();

        let root_lock = root_lock.strip_prefix(&staging).unwrap();
        let root_manifest = root_manifest.strip_prefix(&staging).unwrap();
        let nested_lock = nested_lock.strip_prefix(&staging).unwrap();
        let nested_manifest = nested_manifest.strip_prefix(&staging).unwrap();
        let orphan_lock = orphan_lock.strip_prefix(&staging).unwrap();
        let root_lock = root_lock.to_string_lossy().replace('\\', "/");
        let root_manifest = root_manifest.to_string_lossy().replace('\\', "/");
        let nested_lock = nested_lock.to_string_lossy().replace('\\', "/");
        let nested_manifest = nested_manifest.to_string_lossy().replace('\\', "/");
        let members = [
            root_lock.clone(),
            root_manifest.clone(),
            nested_lock.clone(),
            nested_manifest.clone(),
            orphan_lock.to_string_lossy().replace('\\', "/"),
        ]
        .into_iter()
        .collect();
        let regular_files = [
            root_lock,
            root_manifest,
            nested_lock,
            nested_manifest,
            orphan_lock.to_string_lossy().replace('\\', "/"),
        ]
        .into_iter()
        .collect();
        let plan = Plan {
            staging,
            snapshots: Vec::new(),
            routes: BTreeMap::new(),
            workspace: "/repository".into(),
            caller_cwd: None,
            tree_hash: String::new(),
        };

        let selected = cargo_selection::select(&plan, &[root], &members, &regular_files).unwrap();
        let names: BTreeSet<_> = selected
            .strict
            .iter()
            .chain(&selected.optional)
            .flat_map(|lock| &lock.packages)
            .map(|package| package.name.as_str())
            .collect();
        assert!(names.contains("root-dependency"));
        assert!(names.contains("nested-dependency"));
        assert!(!names.contains("orphan-dependency"));
    }
}

#[cfg(test)]
mod transfer_compatibility_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn archive_without_local_registry_config_stages_in_guest() {
        let scratch = ScratchDir::new("windows-transfer-config");
        let staging = scratch.join("staging");
        let workspace = staging.join("m/workspace");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::create_dir_all(staging.join("cargo-home")).unwrap();
        let files = [
            (
                "Cargo.toml",
                "[package]\nname='transfer-fixture'\nversion='0.1.0'\nedition='2021'\n",
            ),
            (
                "Cargo.lock",
                "version=3\n[[package]]\nname='transfer-fixture'\nversion='0.1.0'\n",
            ),
            ("src/main.rs", "fn main() {}\n"),
        ];
        for (name, content) in files {
            fs::write(workspace.join(name), content).unwrap();
        }

        // A job without crates.io packages gets no local-registry config. Build
        // the actual transfer archive, then unpack it and run the guest's config
        // rewrite.
        build_tar(&staging).unwrap();
        let source_root = scratch.join("guest/sources");
        let cargo_home = scratch.join("guest/profile/.cargo");
        fs::create_dir_all(&cargo_home).unwrap();
        motor_winagent::unpack_tree(
            &mut File::open(staging.join("tree.tar")).unwrap(),
            &source_root,
            &cargo_home,
        )
        .unwrap();
        assert!(!cargo_home.join("config.toml").exists());

        motor_winagent::rewrite_local_registry_config(&cargo_home).unwrap();

        let inventory = motor_winagent::inventory(&source_root).unwrap();
        assert_eq!(inventory.len(), files.len());
        for (name, content) in files {
            assert!(inventory.contains_key(&format!("m/workspace/{name}")));
            assert_eq!(
                fs::read_to_string(source_root.join("workspace").join(name)).unwrap(),
                content
            );
        }
        assert!(!cargo_home.join("config.toml").exists());
    }
}

#[cfg(test)]
mod path_error_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn not_found_error_names_the_missing_path() {
        let scratch = ScratchDir::new("windows-prep-not-found-path");
        let missing = scratch.join("prep-toolchain/bin/cargo.exe");
        let source = fs::read(&missing).unwrap_err();
        let error = super::error_at_path("read pinned Cargo", &missing, source);
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error
                .to_string()
                .contains(&missing.to_string_lossy().to_string()),
            "{error}"
        );
    }
}
