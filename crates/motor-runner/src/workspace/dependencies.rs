use super::*;
use std::io::{BufRead, BufReader, Read};

pub(crate) fn valid_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64)
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
/// Shared Git source identifier check for Linux, Windows and macOS prep.
/// The original URL is only an identifier that Cargo rewrites to a local
/// mirror, so it must name a supported scheme with a host. A username such
/// as `git@` is allowed, but a password must never reach the job.
pub(crate) fn valid_url(url: &str) -> bool {
    !url.chars().any(char::is_control)
        && url::Url::parse(url).is_ok_and(|u| {
            matches!(u.scheme(), "https" | "http" | "ssh" | "git")
                && u.host_str().is_some_and(|h| !h.is_empty())
                && u.password().is_none()
        })
}

pub(crate) fn validate_dependencies(dependencies: &[GitDependency]) -> io::Result<()> {
    let mut bundled = BTreeSet::new();
    for d in dependencies {
        if !valid_url(&d.url) || d.commits.is_empty() || d.commits.iter().any(|c| !valid_commit(c))
        {
            return Err(invalid("invalid git dependency URL or commit"));
        }
        if let Some(bundle) = &d.bundle {
            if d.commits.len() != 1
                || bundle.repository != d.url
                || !bundled.insert((&d.url, &d.commits[0]))
            {
                return Err(invalid(format!(
                    "git dependency bundle must declare one unique commit: URL {} commits {:?}, bundle repository {}",
                    d.url, d.commits, bundle.repository
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn dependency_commits(
    dependencies: &[GitDependency],
) -> BTreeMap<String, BTreeSet<String>> {
    let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for d in dependencies {
        grouped
            .entry(d.url.clone())
            .or_default()
            .extend(d.commits.iter().cloned());
    }
    grouped
}

#[cfg(target_os = "linux")]
pub(crate) fn undeclared_locked_git_commits(
    lockfiles: &[String],
    declarations: &[GitDependency],
) -> BTreeMap<String, BTreeSet<String>> {
    let declared = dependency_commits(declarations);
    let mut undeclared = BTreeMap::<String, BTreeSet<String>>::new();
    // Warning detection is best effort. Mirror route selection still handles
    // invalid lockfiles and verifies history independently.
    for lockfile in lockfiles {
        for (url, commit, _) in locked_sources(lockfile).unwrap_or_default() {
            if !declared
                .get(&url)
                .is_some_and(|commits| commits.contains(&commit))
            {
                undeclared.entry(url).or_default().insert(commit);
            }
        }
    }
    undeclared
}

#[cfg(target_os = "linux")]
fn snapshot_lockfiles(repository: &Path, commit: &str) -> io::Result<Vec<String>> {
    let entries = super::snapshot_tree(repository, commit)?;
    let entries = String::from_utf8_lossy(&entries);
    let files: BTreeMap<_, _> = entries
        .split('\0')
        .filter_map(|entry| {
            let (header, path) = entry.split_once('\t')?;
            Some((
                path,
                header.starts_with("100644 blob ") || header.starts_with("100755 blob "),
            ))
        })
        .collect();
    let mut locks =
        vec![git(repository, &["show", &format!("{commit}:Cargo.lock")]).unwrap_or_default()];
    let mut count = usize::from(files.contains_key("Cargo.lock"));
    for (path, regular) in &files {
        let path = Path::new(path);
        if path == Path::new("Cargo.lock")
            || path.file_name().is_none_or(|name| name != "Cargo.lock")
        {
            continue;
        }
        count += 1;
        if count > 128
            || !regular
            || files.get(path.with_file_name("Cargo.toml").to_str().unwrap_or("")) != Some(&true)
        {
            continue;
        }
        let lock = git(
            repository,
            &["show", &format!("{commit}:{}", path.display())],
        )?;
        // Nested graphs are optional prefetches; a malformed experimental lock
        // must not make mirror route selection fail.
        if locked_dependencies(&lock).is_ok() {
            locks.push(lock);
        }
    }
    Ok(locks)
}

#[cfg(target_os = "linux")]
pub(crate) fn fetch_context(workspace: &Path, routes: &BTreeMap<String, PathBuf>) -> String {
    fn manifest_sources(value: &toml::Value, sources: &mut BTreeSet<(String, String)>) {
        if let Some(table) = value.as_table() {
            if let Some(url) = table
                .get("git")
                .and_then(toml::Value::as_str)
                .filter(|url| valid_url(url))
            {
                let selector = ["rev", "branch", "tag"]
                    .into_iter()
                    .find_map(|key| {
                        table
                            .get(key)
                            .and_then(toml::Value::as_str)
                            .map(|v| format!("{key} {v}"))
                    })
                    .unwrap_or_else(|| "default branch".into());
                sources.insert((url.to_owned(), selector));
            }
            for child in table.values() {
                manifest_sources(child, sources);
            }
        }
    }
    let mut sources = BTreeSet::new();
    if let Ok(manifest) = fs::read_to_string(workspace.join("Cargo.toml")) {
        if let Ok(value) = toml::from_str(&manifest) {
            manifest_sources(&value, &mut sources);
        }
    }
    if let Ok(lock) = fs::read_to_string(workspace.join("Cargo.lock")) {
        for (url, commit, _) in locked_sources(&lock).unwrap_or_default() {
            sources.insert((url, format!("locked commit {commit}")));
        }
    }
    sources
        .into_iter()
        .map(|(url, selector)| {
            let transport = match routes.get(&url) {
                Some(mirror) => format!("routed to local mirror {}", mirror.display()),
                None => "upstream; no local mirror rewrite".into(),
            };
            format!("git dependency {url} {selector} ({transport})")
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The commits a dependency bundle needs from its receiver, from the `-<commit>`
/// lines of its header. Unlike [`super::bundle_prerequisites`] this refuses a
/// header it can't read in full, because every commit named here must be checked
/// before the bundle may be used.
fn dependency_prerequisites(bundle: &Path, commit_length: usize) -> io::Result<Vec<String>> {
    // The declared ref and one line per prerequisite; this bound keeps a corrupt
    // file from being read whole.
    let mut header = BufReader::new(fs::File::open(bundle)?).take(1 << 20);
    let mut prerequisites = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        header.read_until(b'\n', &mut line)?;
        // The commit's subject follows its ID and need not be valid UTF-8.
        let Some(line) = line.strip_suffix(b"\n") else {
            return Err(invalid("unterminated dependency bundle header"));
        };
        if line.is_empty() {
            return Ok(prerequisites);
        }
        let Some(line) = line.strip_prefix(b"-") else {
            continue;
        };
        let commit = line
            .split(|&byte| byte == b' ')
            .next()
            .and_then(|commit| std::str::from_utf8(commit).ok())
            .filter(|commit| commit.len() == commit_length && valid_commit(commit))
            .ok_or_else(|| invalid("invalid dependency bundle prerequisite"))?;
        prerequisites.push(commit.to_owned());
    }
}

/// Refuse prerequisites whose history this URL's mirror has not checked. A
/// `refs/ck-motor/dep/` ref is written only once a commit's whole history was
/// verified, so everything reachable from one is complete. Git names the points
/// where the new history leaves the held one, which often have no ref of their
/// own, so reachability counts, not the ref's name. An object that is merely
/// present proves nothing: its ancestors may be missing.
fn require_checked_history(mirror: &Path, url: &str, prerequisites: &[String]) -> io::Result<()> {
    let missing = || {
        crate::engine::missing_history(format!(
            "dependency {url} prerequisites {}",
            prerequisites[..prerequisites.len().min(4)].join(" ")
        ))
    };
    if !mirror.is_dir() {
        return Err(missing());
    }
    let mut command = super::git_command(mirror);
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        // A file that never exists, so that no graft can hide missing parents.
        .env("GIT_GRAFT_FILE", mirror.join("no-grafts"))
        .args(["rev-list", "--max-count=1", "--stdin", "--not"])
        .arg("--glob=refs/ck-motor/dep/*");
    let mut input = prerequisites.join("\n");
    input.push('\n');
    // Git fails when a prerequisite is absent and prints a commit when one is
    // present but not reachable from a dependency ref.
    let output = super::git_input(command, input.as_bytes())?;
    if output.status.success() && output.stdout.is_empty() {
        Ok(())
    } else {
        Err(missing())
    }
}

/// A commit whose history contains every one of `commits`.
///
/// For a dependency locked to a branch, Cargo may fetch only that branch and
/// then look for the locked commit in what arrived, so the branch must reach the
/// commit of every lock file that names it. Usually the newest one reaches the
/// others. When the branch was rewritten between two updates none does; a merge
/// that exists only in this mirror then joins them. Cargo checks out the locked
/// commit, never the merge.
fn alias_target(mirror: &Path, commits: &BTreeSet<String>) -> io::Result<String> {
    let independent: BTreeSet<String> = if commits.len() == 1 {
        commits.clone()
    } else {
        let mut arguments = vec!["merge-base", "--independent"];
        arguments.extend(commits.iter().map(String::as_str));
        git(mirror, &arguments)?
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let first = independent
        .first()
        .ok_or_else(|| invalid("git dependency alias without a commit"))?;
    if independent.len() == 1 {
        return Ok(first.clone());
    }
    let mut command = super::git_command(mirror);
    // A fixed author and date give the same merge for the same commits.
    for role in ["AUTHOR", "COMMITTER"] {
        command
            .env(format!("GIT_{role}_NAME"), "ck-motor")
            .env(format!("GIT_{role}_EMAIL"), "ck-motor@example.invalid")
            .env(format!("GIT_{role}_DATE"), "2000-01-01T00:00:00Z");
    }
    command
        .args(["commit-tree", "-m", "ck-motor dependency alias"])
        .arg(format!("{first}^{{tree}}"));
    for parent in &independent {
        command.args(["-p", parent]);
    }
    let merged = output(&mut command)?;
    if !merged.status.success() {
        return Err(invalid(String::from_utf8_lossy(&merged.stderr)));
    }
    Ok(String::from_utf8_lossy(&merged.stdout).trim().to_owned())
}

/// Those of `objects` that `mirror` has and that are commits, found with one Git
/// process: a mirror keeps a ref for every commit a build ever locked.
fn present_commits(mirror: &Path, objects: &[&str]) -> io::Result<BTreeSet<String>> {
    if objects.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut command = super::git_command(mirror);
    command.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
    let mut input = objects.join("\n");
    input.push('\n');
    let checked = super::git_input(command, input.as_bytes())?;
    if !checked.status.success() {
        return Err(invalid(String::from_utf8_lossy(&checked.stderr)));
    }
    // A missing object is answered with its name and the word "missing".
    Ok(String::from_utf8_lossy(&checked.stdout)
        .lines()
        .filter_map(|line| line.strip_suffix(" commit"))
        .map(str::to_owned)
        .collect())
}

/// Whether every step that sets up a dependency mirror was finished.
fn mirror_complete(mirror: &Path) -> bool {
    super::mirror_has_repository(mirror)
        && mirror.join("objects").is_dir()
        // The last setting an import writes when it creates a mirror. Naming the
        // file keeps Git from reading a repository above an unfinished mirror.
        && mirror.join("config").to_str().is_some_and(|config| {
            git(mirror, &["config", "--file", config, "--get", "maintenance.auto"])
                .is_ok_and(|value| value == "false")
        })
}

/// Let `repository` read the objects of `mirror` without copying them.
fn borrow_objects(repository: &Path, mirror: &Path) -> io::Result<()> {
    let objects = std::path::absolute(mirror.join("objects"))?;
    let objects = objects
        .to_str()
        .filter(|path| !path.contains('\n'))
        .ok_or_else(|| invalid("dependency mirror path"))?;
    // Git writes this file with forward slashes on every platform.
    #[cfg(windows)]
    let objects = objects.replace('\\', "/");
    fs::write(
        repository.join("objects/info/alternates"),
        format!("{objects}\n"),
    )
}

impl Trees {
    /// `commit` can also be the ID of the snapshot's tree.
    #[cfg(target_os = "linux")]
    pub(crate) fn checkout_dependency_lockfiles(
        &self,
        repository: &str,
        commit: &str,
        siblings: &[SiblingSnapshot],
    ) -> Vec<String> {
        std::iter::once((repository, commit))
            .chain(siblings.iter().map(|s| {
                (
                    crate::caller_path::sibling(s).caller.text().as_str(),
                    s.tree_hash.as_str(),
                )
            }))
            .flat_map(|(repository, commit)| {
                snapshot_lockfiles(&self.mirror(repository), commit).unwrap_or_default()
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn dependency_fetch_routes_for_lockfiles(
        &self,
        dependencies: &[GitDependency],
        lockfiles: &[String],
    ) -> io::Result<(BTreeMap<String, PathBuf>, Vec<String>)> {
        let mut declarations = dependencies.to_vec();
        let mut others = BTreeSet::new();
        for lockfile in lockfiles {
            for dependency in locked_dependencies(lockfile)? {
                if dependencies.iter().any(|d| d.url == dependency.url) {
                    declarations.push(dependency);
                } else {
                    others.insert(dependency.url);
                }
            }
        }
        self.dependency_routes_checked(&declarations, &others, None)
    }

    pub fn dependency_mirror(&self, url: &str) -> PathBuf {
        self.state
            .join("git-deps")
            .join(format!("{}.git", name(url)))
    }
    pub fn dependency_lock(&self, mirror: &Path) -> Arc<Mutex<()>> {
        self.mirror_lock(mirror)
    }
    pub fn have_dependencies(&self, urls: Vec<String>) -> io::Result<Vec<GitDependencyCandidates>> {
        let mut reply = Vec::new();
        for url in urls.into_iter().collect::<BTreeSet<_>>() {
            if !valid_url(&url) {
                return Err(invalid("invalid git dependency URL"));
            }
            let mirror = self.dependency_mirror(&url);
            let lock = self.dependency_lock(&mirror);
            let _guard = crate::setup_log::lock_wait("dependency_mirror", || {
                crate::setup_control::lock(&lock)
            })?;
            let listed = git(
                &mirror,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/ck-motor/dep/",
                ],
            )
            .unwrap_or_default();
            let pinned: Vec<_> = listed
                .lines()
                .filter_map(|line| line.split_once(' '))
                .filter(|(oid, reference)| {
                    valid_commit(oid) && *reference == format!("refs/ck-motor/dep/{oid}")
                })
                .map(|(oid, _)| oid)
                .collect();
            let present = present_commits(&mirror, &pinned).unwrap_or_default();
            let commits = pinned
                .into_iter()
                .filter(|oid| present.contains(*oid))
                .map(str::to_owned)
                .collect();
            reply.push(GitDependencyCandidates { url, commits });
        }
        Ok(reply)
    }

    /// Validate every dependency bundle in its own new repository before any
    /// mirror import. A bundle without prerequisites must carry its full history,
    /// which the empty repository proves. A bundle with prerequisites may only
    /// continue history that this URL's mirror already holds and has checked: the
    /// repository then borrows the mirror's objects and gets a ref for each
    /// prerequisite, so Git checks the new history down to them.
    pub fn validate_dependency_bundles(
        &self,
        directory: &Path,
        dependencies: &[GitDependency],
    ) -> io::Result<()> {
        validate_dependencies(dependencies)?;
        for d in dependencies {
            let Some(b) = &d.bundle else { continue };
            let spool = directory.join(b.index.to_string());
            let prerequisites = dependency_prerequisites(&spool, d.commits[0].len())?;
            let mirror = self.dependency_mirror(&d.url);
            let lock = self.dependency_lock(&mirror);
            // Held until this bundle is checked, so nothing removes the mirror
            // or its objects while the validation repository borrows them.
            let _guard = if prerequisites.is_empty() {
                None
            } else {
                let guard = crate::setup_log::lock_wait("dependency_mirror", || {
                    crate::setup_control::lock(&lock)
                })?;
                require_checked_history(&mirror, &d.url, &prerequisites)?;
                Some(guard)
            };
            let reference = format!("refs/ck-motor/dep/{}", d.commits[0]);
            let expected = format!("{} {reference}", d.commits[0]);
            let validation = directory.join(format!("validate-dependency-{}", b.index));
            fs::create_dir_all(&validation)?;
            git(
                &validation,
                &[
                    "init",
                    "--bare",
                    if d.commits[0].len() == 64 {
                        "--object-format=sha256"
                    } else {
                        "--object-format=sha1"
                    },
                ],
            )?;
            if !prerequisites.is_empty() {
                borrow_objects(&validation, &mirror)?;
                let refs: Vec<_> = prerequisites
                    .iter()
                    .map(|commit| (format!("refs/ck-motor/held/{commit}"), commit.clone()))
                    .collect();
                super::update_refs(&validation, &refs)?;
            }
            let spool = spool.to_str().ok_or_else(|| invalid("bundle path"))?;
            let heads = git(&validation, &["bundle", "list-heads", spool])?;
            if heads != expected {
                return Err(invalid(
                    "dependency bundle must have exactly its declared ref",
                ));
            }
            git(&validation, &["check-ref-format", &reference])?;
            git(&validation, &["bundle", "verify", spool])?;
            super::transfer::fetch(
                &validation,
                &[
                    "-c",
                    "gc.auto=0",
                    "fetch",
                    "--progress",
                    "--no-auto-maintenance",
                    "--no-tags",
                    spool,
                    &format!("{reference}:{reference}"),
                ],
            )?;
            if git(&validation, &["cat-file", "-t", &d.commits[0]])? != "commit" {
                return Err(invalid("dependency object is not a commit"));
            }
        }
        Ok(())
    }

    pub fn import_dependencies(
        &self,
        directory: &Path,
        dependencies: &[GitDependency],
    ) -> io::Result<()> {
        for d in dependencies {
            let mirror = self.dependency_mirror(&d.url);
            let lock = self.dependency_lock(&mirror);
            let _guard = crate::setup_log::lock_wait("dependency_mirror", || {
                crate::setup_control::lock(&lock)
            })?;
            // A stop while the mirror was being set up can leave a folder
            // without a usable repository. `git init` adds what is missing and
            // keeps the objects that are there.
            if d.bundle.is_some() && !mirror_complete(&mirror) {
                fs::create_dir_all(&mirror)?;
                git(
                    &mirror,
                    &[
                        "init",
                        "--bare",
                        if d.commits[0].len() == 64 {
                            "--object-format=sha256"
                        } else {
                            "--object-format=sha1"
                        },
                    ],
                )?;
                git(&mirror, &["config", "gc.auto", "0"])?;
                git(&mirror, &["config", "maintenance.auto", "false"])?;
            }
            if let Some(b) = &d.bundle {
                let spool = directory.join(b.index.to_string());
                let reference = format!("refs/ck-motor/dep/{}", d.commits[0]);
                super::transfer::fetch(
                    &mirror,
                    &[
                        "-c",
                        "gc.auto=0",
                        "fetch",
                        "--progress",
                        "--no-auto-maintenance",
                        "--no-tags",
                        "--no-write-fetch-head",
                        spool.to_str().ok_or_else(|| invalid("bundle path"))?,
                        &format!("{reference}:{reference}"),
                    ],
                )?;
            }
            let mut refs = Vec::new();
            for commit in &d.commits {
                git(
                    &mirror,
                    &["cat-file", "-e", &format!("{commit}^{{commit}}")],
                )
                .map_err(|_| {
                    crate::engine::missing_history(format!("dependency {} commit {commit}", d.url))
                })?;
                refs.push((format!("refs/ck-motor/dep/{commit}"), commit.clone()));
            }
            super::update_refs(&mirror, &refs)?;
            super::write_mirror_identity(&mirror, "motor.dependency-url", &d.url)?;
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn dependency_routes(
        &self,
        dependencies: &[GitDependency],
    ) -> io::Result<(BTreeMap<String, PathBuf>, Vec<String>)> {
        self.dependency_routes_checked(dependencies, &BTreeSet::new(), None)
    }
    /// `others` are addresses that the same Cargo run fetches without a copy.
    fn dependency_routes_checked(
        &self,
        dependencies: &[GitDependency],
        others: &BTreeSet<String>,
        check: Option<&dyn Fn() -> io::Result<()>>,
    ) -> io::Result<(BTreeMap<String, PathBuf>, Vec<String>)> {
        validate_dependencies(dependencies)?;
        let grouped = dependency_commits(dependencies);
        let mut copies = BTreeMap::new();
        let mut missing = Vec::new();
        for (url, commits) in &grouped {
            if let Some(check) = check {
                check()?;
            }
            let mirror = self.dependency_mirror(url);
            let lock = self.dependency_lock(&mirror);
            let _guard = if let Some(check) = check {
                crate::setup_log::lock_wait("dependency_mirror", || loop {
                    check()?;
                    match lock.try_lock() {
                        Ok(guard) => break Ok(guard),
                        Err(std::sync::TryLockError::WouldBlock) => {
                            std::thread::park_timeout(std::time::Duration::from_millis(10))
                        }
                        Err(e) => break Err(invalid(e)),
                    }
                })?
            } else {
                crate::setup_log::lock_wait("dependency_mirror", || {
                    crate::setup_control::lock(&lock)
                })?
            };
            let absent: Vec<_> = commits
                .iter()
                .filter(|c| {
                    !git(
                        &mirror,
                        &["rev-parse", "--verify", &format!("refs/ck-motor/dep/{c}")],
                    )
                    .is_ok_and(|oid| oid == **c)
                        || !git(&mirror, &["cat-file", "-t", c]).is_ok_and(|t| t == "commit")
                })
                .collect();
            missing.extend(
                absent
                    .iter()
                    .map(|c| format!("git dependency {url} missing commit {c}")),
            );
            if absent.is_empty() {
                copies.insert(url.clone(), mirror);
            }
        }
        let wanted: BTreeSet<_> = grouped.keys().chain(others).map(String::as_str).collect();
        Ok((usable_routes(copies, &wanted), missing))
    }
}

/// Leaves out copies that would send Git to the wrong repository. Git rewrites
/// every address that starts with a copy's address, and the longest one wins. So
/// a copy is usable if each longer address in `wanted` has a usable copy too.
fn usable_routes(
    copies: BTreeMap<String, PathBuf>,
    wanted: &BTreeSet<&str>,
) -> BTreeMap<String, PathBuf> {
    let mut longest_first: Vec<_> = copies.into_iter().collect();
    longest_first.sort_by_key(|(url, _)| std::cmp::Reverse(url.len()));
    let mut routes = BTreeMap::new();
    for (url, mirror) in longest_first {
        if hidden_by(&url, wanted.iter().copied(), &routes).is_none() {
            routes.insert(url, mirror);
        }
    }
    routes
}

/// An address that starts with `url` but isn't rewritten itself.
fn hidden_by<'a>(
    url: &str,
    wanted: impl IntoIterator<Item = &'a str>,
    routes: &BTreeMap<String, PathBuf>,
) -> Option<&'a str> {
    wanted
        .into_iter()
        .find(|other| *other != url && other.starts_with(url) && !routes.contains_key(*other))
}

/// A line for the caller about each dependency that was uploaded in vain.
#[cfg(target_os = "linux")]
pub(crate) fn unused_copies(
    dependencies: &[GitDependency],
    lockfiles: &[String],
    routes: &BTreeMap<String, PathBuf>,
) -> Vec<String> {
    let locked: Vec<_> = lockfiles
        .iter()
        .filter_map(|lockfile| locked_dependencies(lockfile).ok())
        .flatten()
        .chain(dependencies.iter().cloned())
        .map(|dependency| dependency.url)
        .collect();
    dependencies
        .iter()
        .map(|dependency| dependency.url.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|url| !routes.contains_key(*url))
        .filter_map(|url| {
            let other = hidden_by(url, locked.iter().map(String::as_str), routes)?;
            Some(format!(
                "the uploaded copy of Git dependency {url} is not used, because the address of {other} starts the same and has no usable copy; Cargo has to fetch {url} itself"
            ))
        })
        .collect()
}

/// Construct Git's transport settings only for the trusted child. No account
/// configuration or inherited Git variable may supply a credential or a rewrite.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn fetch_command(
    state: &Path,
    workspace: &Path,
    routes: &BTreeMap<String, PathBuf>,
    cargo: &Path,
    rustup: &Path,
) -> io::Result<Command> {
    fetch_command_with_lock(state, workspace, routes, cargo, rustup, true)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn fetch_command_with_lock(
    state: &Path,
    workspace: &Path,
    routes: &BTreeMap<String, PathBuf>,
    cargo: &Path,
    rustup: &Path,
    locked: bool,
) -> io::Result<Command> {
    let empty_home = state.join("fetch-home");
    fs::create_dir_all(&empty_home)?;
    let mut cmd = Command::new("cargo");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // New cache entries must have the same owner as startup-validated
        // entries, including when this command runs outside a snapshot helper.
        cmd.uid(unsafe { libc::geteuid() });
    }
    cmd.arg("fetch");
    if locked {
        cmd.arg("--locked");
    }
    cmd.arg("--manifest-path")
        .arg(workspace.join("Cargo.toml"))
        .current_dir(state);
    if !routes.is_empty() {
        cmd.args(["--config", "net.git-fetch-with-cli=true"]);
    }
    cmd.env("CARGO_HOME", cargo)
        .env("RUSTUP_HOME", rustup)
        // Retry an unreachable registry for about 40 seconds instead of ten: a
        // failure here ends a job that may have waited long for its server.
        .env("CARGO_NET_RETRY", "6")
        // The archive lower is append-only for its lifetime: Cargo may fill a
        // new/empty .crate, but must not age-delete a published archive. Index,
        // source trees and Git are private job state, not live lowers. Manual
        // archive repair/cleanup must drain and retire the lower first.
        .env("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never")
        // Empty overrides also disable wrappers configured in CARGO_HOME. Merely
        // unsetting these variables lets Cargo resurrect the shared sccache.
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "");
    configure_fetch_git(&mut cmd, &empty_home, routes)?;
    Ok(cmd)
}

#[cfg(any(unix, test))]
pub(crate) fn configure_fetch_git(
    cmd: &mut Command,
    empty_home: &Path,
    routes: &BTreeMap<String, PathBuf>,
) -> io::Result<()> {
    let inherited: BTreeSet<_> = std::env::vars_os()
        .map(|(k, _)| k)
        .chain(cmd.get_envs().map(|(k, _)| k.to_owned()))
        .collect();
    for key in inherited {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("HOME", empty_home)
        .env("XDG_CONFIG_HOME", empty_home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "file:https:http")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", routes.len().to_string());
    for (i, (url, mirror)) in routes.iter().enumerate() {
        if !valid_url(url) {
            return Err(invalid("invalid git dependency URL"));
        }
        let transport =
            url::Url::from_directory_path(mirror).map_err(|_| invalid("dependency mirror path"))?;
        cmd.env(
            format!("GIT_CONFIG_KEY_{i}"),
            format!("url.{transport}.insteadOf"),
        )
        .env(format!("GIT_CONFIG_VALUE_{i}"), url);
    }
    Ok(())
}

fn locked_sources(lockfile: &str) -> io::Result<Vec<(String, String, Option<String>)>> {
    if lockfile.is_empty() {
        return Ok(Vec::new());
    }
    let lock: toml::Value = toml::from_str(lockfile).map_err(invalid)?;
    let mut sources = Vec::new();
    for package in lock
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(source) = package
            .get("source")
            .and_then(toml::Value::as_str)
            .and_then(|s| s.strip_prefix("git+"))
        else {
            continue;
        };
        let (fetch, commit) = source
            .rsplit_once('#')
            .ok_or_else(|| invalid("git dependency lacks locked commit"))?;
        let url = fetch.split('?').next().unwrap().to_owned();
        if !valid_url(&url) || !valid_commit(commit) {
            return Err(invalid("invalid locked git source"));
        }
        let parsed = url::Url::parse(fetch).map_err(invalid)?;
        let queries: Vec<_> = parsed.query_pairs().collect();
        let alias = if queries.iter().any(|(k, _)| k == "rev") {
            None
        } else if let Some((_, branch)) = queries.iter().find(|(k, _)| k == "branch") {
            Some(format!("refs/heads/{branch}"))
        } else if let Some((_, tag)) = queries.iter().find(|(k, _)| k == "tag") {
            Some(format!("refs/tags/{tag}"))
        } else {
            Some("refs/heads/ck-motor-default".into())
        };
        sources.push((url, commit.to_owned(), alias));
    }
    Ok(sources)
}

#[cfg(any(unix, test))]
pub(crate) fn locked_dependencies(lockfile: &str) -> io::Result<Vec<GitDependency>> {
    // Cargo records a source on every package, but a bundle transports a
    // repository commit, shared by all packages locked to that source.
    Ok(locked_sources(lockfile)?
        .into_iter()
        .map(|(url, commit, _)| (url, commit))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|(url, commit)| GitDependency {
            url,
            commits: vec![commit],
            bundle: None,
        })
        .collect())
}

impl Trees {
    #[cfg(any(windows, test))]
    pub fn dependency_fetch_routes(
        &self,
        dependencies: &[GitDependency],
        lockfile: &str,
    ) -> io::Result<(BTreeMap<String, PathBuf>, Vec<String>)> {
        self.dependency_fetch_routes_checked(dependencies, lockfile, None)
    }
    pub(crate) fn dependency_fetch_routes_checked(
        &self,
        dependencies: &[GitDependency],
        lockfile: &str,
        check: Option<&dyn Fn() -> io::Result<()>>,
    ) -> io::Result<(BTreeMap<String, PathBuf>, Vec<String>)> {
        let mut declarations = dependencies.to_vec();
        for (url, commit, _) in locked_sources(lockfile)? {
            if dependencies.iter().any(|d| d.url == url) {
                declarations.push(GitDependency {
                    url,
                    commits: vec![commit],
                    bundle: None,
                });
            }
        }
        self.dependency_routes_checked(&declarations, &BTreeSet::new(), check)
    }

    /// The caller holds each mapped mirror's lock until Cargo fetch finishes.
    /// Aliases are derived only from committed lockfiles.
    pub fn refresh_dependency_aliases(
        &self,
        lockfile: &str,
        routes: &BTreeMap<String, PathBuf>,
    ) -> io::Result<()> {
        self.refresh_dependency_aliases_for_lockfiles(&[lockfile], routes)
    }

    pub(crate) fn refresh_dependency_aliases_for_lockfiles(
        &self,
        lockfiles: &[impl AsRef<str>],
        routes: &BTreeMap<String, PathBuf>,
    ) -> io::Result<()> {
        let mut aliases: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        let mut pinned: BTreeMap<(usize, String, String), String> = BTreeMap::new();
        let mut heads: BTreeMap<String, String> = BTreeMap::new();
        let sources = lockfiles
            .iter()
            .map(|lockfile| locked_sources(lockfile.as_ref()))
            .collect::<io::Result<Vec<_>>>()?;
        for (lockfile, (url, commit, alias)) in sources
            .into_iter()
            .enumerate()
            .flat_map(|(index, sources)| sources.into_iter().map(move |source| (index, source)))
        {
            let Some(mirror) = routes.get(&url) else {
                continue;
            };
            if git(
                mirror,
                &[
                    "rev-parse",
                    "--verify",
                    &format!("refs/ck-motor/dep/{commit}"),
                ],
            )? != commit
                || git(mirror, &["cat-file", "-t", &commit])? != "commit"
            {
                return Err(invalid(format!(
                    "git dependency {url} missing commit {commit}"
                )));
            }
            let revision_alias = format!("refs/heads/ck-motor-rev/{commit}");
            aliases
                .entry((url.clone(), revision_alias.clone()))
                .or_default()
                .insert(commit.clone());
            heads
                .entry(url.clone())
                .and_modify(|head| {
                    if head != "refs/heads/ck-motor-default" && revision_alias < *head {
                        *head = revision_alias.clone();
                    }
                })
                .or_insert(revision_alias);
            if let Some(alias) = alias {
                git(mirror, &["check-ref-format", &alias]).map_err(|e| {
                    invalid(format!("git dependency {url} invalid ref {alias}: {e}"))
                })?;
                // Cargo writes one commit per branch into a lock file. Another
                // lock file of the checkout, such as a nested project's, may
                // have been updated at another time and pin another commit.
                if pinned
                    .insert((lockfile, url.clone(), alias.clone()), commit.clone())
                    .is_some_and(|previous| previous != commit)
                {
                    return Err(invalid(format!(
                        "git dependency {url} conflicting ref {alias}"
                    )));
                }
                aliases
                    .entry((url.clone(), alias.clone()))
                    .or_default()
                    .insert(commit);
                if alias == "refs/heads/ck-motor-default" {
                    heads.insert(url, alias);
                }
            }
        }
        for mirror in routes.values() {
            let refs = git(
                mirror,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/heads/",
                    "refs/tags/",
                ],
            )?;
            for reference in refs.lines() {
                git(mirror, &["update-ref", "-d", reference])?;
            }
            crate::filesystem::set_directory_modified(mirror, std::time::SystemTime::now())?;
        }
        for ((url, alias), commits) in aliases {
            let mirror = &routes[&url];
            let target = alias_target(mirror, &commits)?;
            git(mirror, &["update-ref", &alias, &target])?;
        }
        // Cargo 1.99 requests HEAD even for an explicit branch, tag or rev.
        // Without a default source, choose the lexicographically smallest locked
        // commit's revision alias so HEAD resolves without depending on input order.
        for (url, alias) in heads {
            git(&routes[&url], &["symbolic-ref", "HEAD", &alias])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod cache_gc_tests {
    use super::*;
    #[test]
    fn trusted_fetch_disables_automatic_shared_cache_cleanup() {
        let scratch = cortexkit_test_support::ScratchDir::new("trusted-fetch-no-gc");
        let command = fetch_command(
            scratch.path(),
            scratch.path(),
            &BTreeMap::new(),
            scratch.path(),
            scratch.path(),
        )
        .unwrap();
        let setting = command
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new("CARGO_CACHE_AUTO_CLEAN_FREQUENCY"))
            .and_then(|(_, value)| value);
        assert_eq!(setting, Some(std::ffi::OsStr::new("never")));
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;

    #[test]
    fn bundled_commit_uniqueness_is_scoped_to_the_dependency_url() {
        let dependency = GitDependency {
            url: "https://example.invalid/dependency".into(),
            commits: vec!["a".repeat(40)],
            bundle: Some(motor_protocol::BundleManifest {
                index: 1,
                repository: "https://example.invalid/dependency".into(),
                length: 1,
                sha256: "b".repeat(64),
            }),
        };
        let mut alias = dependency.clone();
        alias.url.push_str(".git");
        alias.bundle.as_mut().unwrap().repository = alias.url.clone();
        alias.bundle.as_mut().unwrap().index = 2;
        validate_dependencies(&[dependency.clone(), alias]).unwrap();
        let error = validate_dependencies(&[dependency.clone(), dependency.clone()])
            .unwrap_err()
            .to_string();
        assert!(error.contains(&dependency.url), "{error}");
        assert!(error.contains(&dependency.commits[0]), "{error}");
        let mut multiple = dependency.clone();
        multiple.commits.push("c".repeat(40));
        let error = validate_dependencies(std::slice::from_ref(&multiple))
            .unwrap_err()
            .to_string();
        for commit in &multiple.commits {
            assert!(error.contains(commit), "{error}");
        }
        let mut wrong_url = dependency;
        wrong_url
            .bundle
            .as_mut()
            .unwrap()
            .repository
            .push_str(".git");
        assert!(validate_dependencies(&[wrong_url]).is_err());
    }
}
