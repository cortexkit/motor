use crate::{
    child_process::{never_ask, quiet_ssh, GitGroup},
    local_files::{is_locked, set_modified},
    snapshot::{command, git},
};
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    thread,
    time::{Duration, Instant, SystemTime},
};

const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone)]
pub(crate) struct Cache {
    root: PathBuf,
    #[cfg(test)]
    fixture_source: Option<(String, reqwest::Url)>,
    #[cfg(test)]
    waiting: Option<std::sync::mpsc::SyncSender<()>>,
}

#[derive(Debug)]
pub(crate) struct FetchFailure {
    url: String,
    commit: String,
    problem: &'static str,
    reason: io::Error,
}

impl FetchFailure {
    fn with_reason(url: &str, commit: &str, reason: io::Error) -> io::Error {
        io::Error::other(Self {
            url: display_url(url),
            commit: commit.into(),
            problem: "is not on this computer and could not be fetched",
            reason,
        })
    }

    /// The copy on this computer lacks something that the job needs.
    pub(crate) fn unreadable(url: &str, commit: &str, reason: io::Error) -> io::Error {
        io::Error::other(Self {
            url: display_url(url),
            commit: commit.into(),
            problem: "can't be read from its copy on this computer",
            reason,
        })
    }

    pub(crate) fn missing(url: &str, commit: &str) -> io::Error {
        Self::with_reason(
            url,
            commit,
            io::Error::other("commit is missing from both local Git caches"),
        )
    }
}

impl std::fmt::Display for FetchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "locked git dependency {} at {} {} ({}); fetch it with `cargo fetch` in this checkout, or run the job with network access",
            self.url, self.commit, self.problem, self.reason
        )
    }
}

impl std::error::Error for FetchFailure {}

impl Cache {
    pub fn new(storage_root: &Path) -> Self {
        Self {
            root: storage_root.join("git-deps"),
            #[cfg(test)]
            fixture_source: None,
            #[cfg(test)]
            waiting: None,
        }
    }

    #[cfg(test)]
    /// Fetch fixture history locally while keeping the declared URL and its validation.
    pub(crate) fn with_fixture_source(mut self, url: &str, path: &Path) -> Self {
        self.fixture_source = Some((url.into(), reqwest::Url::from_file_path(path).unwrap()));
        self
    }

    pub(crate) fn repository(&self, url: &str) -> PathBuf {
        let digest = format!("{:x}", Sha256::digest(url));
        self.root.join(format!("{}.git", &digest[..16]))
    }

    #[cfg(test)]
    pub(crate) fn hold_fetch_lock(&mut self, url: &str) -> (File, std::sync::mpsc::Receiver<()>) {
        fs::create_dir_all(&self.root).unwrap();
        let file = open_lock(&self.repository(url)).unwrap();
        FileExt::lock_exclusive(&file).unwrap();
        let (waiting, arrived) = std::sync::mpsc::sync_channel(1);
        self.waiting = Some(waiting);
        (file, arrived)
    }

    pub fn find(&self, url: &str, commit: &str, fetch: bool) -> io::Result<Option<PathBuf>> {
        match self.find_inner(url, commit, fetch) {
            Ok(cached) => Ok(cached),
            Err(reason) => {
                tracing::warn!(url = display_url(url), commit, %reason, "locked git dependency unavailable");
                if fetch {
                    Err(FetchFailure::with_reason(url, commit, reason))
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn find_inner(&self, url: &str, commit: &str, fetch: bool) -> io::Result<Option<PathBuf>> {
        let path = self.repository(url);
        if !fetch {
            // Fetches add objects without removing existing commits. The
            // caller refreshes required entries before it contacts the runner,
            // so startup cleanup won't remove them during a transfer.
            if has_commit(&path, commit) {
                touch(&path)?;
                return Ok(Some(path));
            }
            return Ok(None);
        }
        Self::check_transport(url)?;
        fs::create_dir_all(&self.root)?;
        let file = open_lock(&path)?;
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => {}
            Err(error) if is_locked(&error) => {
                #[cfg(test)]
                if let Some(waiting) = &self.waiting {
                    waiting.send(()).unwrap();
                }
                FileExt::lock_exclusive(&file)?;
            }
            Err(error) => return Err(error),
        }

        if !has_commit(&path, commit) {
            self.fetch(&path, url, commit)?;
        }
        touch(&path)?;
        Ok(Some(path))
    }

    fn check_transport(url: &str) -> io::Result<&'static str> {
        if url.starts_with("https://") || url.starts_with("ssh://") {
            return Ok("https:ssh");
        }
        Err(io::Error::other("only HTTPS and SSH URLs are supported"))
    }

    fn fetch(&self, path: &Path, url: &str, commit: &str) -> io::Result<()> {
        let protocols = Self::check_transport(url)?;
        #[cfg(test)]
        let (fetch_url, protocols) = self
            .fixture_source
            .as_ref()
            .filter(|(fixture_url, _)| fixture_url == url)
            .map_or((url, protocols), |(_, source)| (source.as_str(), "file"));
        #[cfg(not(test))]
        let fetch_url = url;
        let started = Instant::now();
        let result = (|| {
            if !path.join("HEAD").is_file() || !path.join("objects").is_dir() {
                fs::create_dir_all(path)?;
                let format = if commit.len() == 64 { "sha256" } else { "sha1" };
                git(
                    path,
                    &["init", "--bare", &format!("--object-format={format}")],
                )?;
            }
            tracing::info!(
                url = display_url(url),
                commit,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "fetching locked git dependency"
            );
            fetch_history(path, fetch_url, commit, protocols)?;
            if !git(path, &["--git-dir=.", "cat-file", "-t", commit]).is_ok_and(|t| t == "commit") {
                return Err(io::Error::other("fetched object is not a commit"));
            }
            // A commit fetched by hash may not belong to an advertised branch.
            // Keep it reachable when a later fetch overwrites FETCH_HEAD. The ref
            // also says that the fetch came to its end.
            git(
                path,
                &[
                    "--git-dir=.",
                    "update-ref",
                    &format!("refs/ck-motor/dep/{commit}"),
                    commit,
                ],
            )?;
            Ok(())
        })();
        tracing::info!(
            url = display_url(url),
            commit,
            elapsed_ms = started.elapsed().as_millis() as u64,
            success = result.is_ok(),
            "finished fetching locked git dependency"
        );
        result
    }

    pub fn cleanup(&self) {
        if let Err(error) = self.prune(SystemTime::now()) {
            tracing::warn!(%error, "could not prune the locked git dependency cache");
        }
    }

    fn prune(&self, now: SystemTime) -> io::Result<()> {
        let entries = match fs::read_dir(&self.root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() || !cache_name(&entry.file_name()) {
                continue;
            }
            let path = entry.path();
            if !expired(&path, now)? {
                continue;
            }
            let file = open_lock(&path)?;
            match FileExt::try_lock_exclusive(&file) {
                Err(error) if is_locked(&error) => continue,
                result => result?,
            }
            // Another job may have used it between the first mtime check and the lock.
            if expired(&path, now)? {
                fs::remove_dir_all(&path)?;
            }
            // Keep the lock file: an existing waiter may already hold its inode open.
        }
        Ok(())
    }
}

fn display_url(url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        if parsed.password().is_some() && parsed.set_password(None).is_ok() {
            return parsed.into();
        }
    }
    url.replace(['\n', '\r'], " ")
}

/// Whether the cache has this commit with everything that belongs to it. Git unpacks a
/// small fetch as it arrives, the commit first, so after a cut connection the commit
/// alone proves nothing. Only a complete fetch writes the ref.
fn has_commit(path: &Path, commit: &str) -> bool {
    let reference = format!("refs/ck-motor/dep/{commit}");
    path.join("HEAD").is_file()
        && git(
            path,
            &[
                "--git-dir=.",
                "rev-parse",
                "--verify",
                "--quiet",
                &reference,
            ],
        )
        .is_ok_and(|found| found == commit)
}

fn touch(path: &Path) -> io::Result<()> {
    set_modified(path, SystemTime::now())
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("git.lock"))
}

fn cache_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_suffix(".git"))
        .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn expired(path: &Path, now: SystemTime) -> io::Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(now
            .duration_since(metadata.modified()?)
            .is_ok_and(|age| age >= RETENTION)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// How the person's own Git reaches a server over SSH: their key can be known only
/// to the program that they set there.
fn ssh_of_the_person(path: &Path) -> String {
    let variable = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let setting = |name| {
        git(path, &["config", "--get", name])
            .ok()
            .filter(|value| !value.is_empty())
    };
    quiet_ssh(
        variable("GIT_SSH_COMMAND").or_else(|| setting("core.sshCommand")),
        variable("GIT_SSH"),
        variable("GIT_SSH_VARIANT").or_else(|| setting("ssh.variant")),
    )
}

/// Fetch the pinned commit with its history, which the bundle for the runner needs
/// whole. Some servers give out only branches and tags; then all of them are fetched.
fn fetch_history(path: &Path, url: &str, commit: &str, protocols: &str) -> io::Result<()> {
    let deadline = Instant::now() + FETCH_TIMEOUT;
    match fetch_refs(path, url, &[commit], protocols, deadline) {
        // Git ends with the same status whether the server refused the commit or
        // wasn't there, so a server that can't be reached is asked twice.
        Err(error) if error.kind() != io::ErrorKind::TimedOut => {
            let all = [
                "+refs/heads/*:refs/remotes/origin/*",
                "+refs/tags/*:refs/tags/*",
            ];
            fetch_refs(path, url, &all, protocols, deadline)
        }
        result => result,
    }
}

fn fetch_refs(
    path: &Path,
    url: &str,
    wanted: &[&str],
    protocols: &str,
    deadline: Instant,
) -> io::Result<()> {
    let mut command = command(path);
    never_ask(&mut command, &ssh_of_the_person(path))
        .args([
            "--git-dir=.",
            "fetch",
            "--no-tags",
            "--no-auto-maintenance",
            "--no-recurse-submodules",
            "--",
            url,
        ])
        .args(wanted)
        // Git configuration can rewrite URLs. Apply the same restriction to
        // the transport Git actually opens, not just the lockfile string.
        .env("GIT_ALLOW_PROTOCOL", protocols)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Git knows the proxy from the environment, not the one from the computer's
    // settings. Git's own setting `http.proxy` still comes first.
    if let Some(proxy) = crate::hosted::proxy::for_repository(url) {
        command.env("https_proxy", proxy);
    }
    let mut group = GitGroup::spawn(&mut command)?;
    let failure = loop {
        match group.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(io::Error::other(format!("git fetch failed ({status})")))
            }
            Ok(None) if Instant::now() >= deadline => {
                break io::Error::new(
                    io::ErrorKind::TimedOut,
                    "git fetch timed out after 120 seconds",
                );
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => break error,
        }
    };
    // Transport and credential helpers can outlive Git unless the whole group
    // is killed.
    group.kill();
    Err(failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn unsupported_urls_are_refused_before_starting_git() {
        let scratch = ScratchDir::new("motor-dependency-url");
        let cache = Cache::new(&scratch);
        let commit = "1".repeat(40);
        let captured = crate::logging::Captured::default();
        let _guard = crate::logging::scoped(captured.clone());
        for url in [
            "file:///somewhere/repo.git",
            "http://example.invalid/repo.git",
        ] {
            let Err(error) = cache.find(url, &commit, true) else {
                panic!("unsupported URL was not refused: {url}");
            };
            let detail = error.to_string();
            assert!(detail.contains(&format!("{url} at {commit}")), "{detail}");
            assert!(
                detail.contains("only HTTPS and SSH URLs are supported"),
                "{detail}"
            );
            assert!(!cache.root.exists(), "git cache was opened for {url}");
        }
        assert!(!captured.text().contains("fetching locked git dependency"));
    }

    #[test]
    fn a_fetch_over_ssh_takes_the_program_that_the_person_set() {
        let scratch = ScratchDir::new("motor-dependency-ssh");
        let folder = scratch.join("my keys");
        let repository = scratch.join("cache.git");
        fs::create_dir(&folder).unwrap();
        fs::create_dir(&repository).unwrap();
        let shell = |path: &Path| path.to_str().unwrap().replace('\\', "/");
        let (ssh, called) = (folder.join("ssh"), scratch.join("called"));
        let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", shell(&called));
        fs::write(&ssh, script).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        git(&repository, &["init", "-q", "--bare"]).unwrap();
        // A setting of this repository stands for one in the person's own file.
        let own = format!("'{}' -i key", shell(&ssh));
        git(&repository, &["config", "core.sshCommand", &own]).unwrap();
        let url = "ssh://git@example.invalid/Acme/Shared-Lib.git";
        fetch_history(&repository, url, &"1".repeat(40), "https:ssh").unwrap_err();
        let called = fs::read_to_string(&called).unwrap();
        assert!(called.starts_with("-i key -o BatchMode=yes "), "{called}");
        assert!(called.contains("git@example.invalid"), "{called}");
    }

    #[test]
    fn only_the_pinned_commit_is_fetched_unless_the_server_refuses_it() {
        let scratch = ScratchDir::new("motor-dependency-pinned");
        let source = scratch.join("source");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q", "-b", "main"]).unwrap();
        let commit = |message: &str| {
            let identity = [
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ];
            let commit = ["commit", "-q", "--allow-empty", "-m", message];
            git(&source, &[&identity[..], &commit[..]].concat()).unwrap();
            git(&source, &["rev-parse", "HEAD"]).unwrap()
        };
        let before = commit("before");
        let pinned = commit("pinned");
        let newer = commit("newer");
        let url = reqwest::Url::from_file_path(&source).unwrap();
        // With the oldest protocol, Git's server gives out only what a branch or a
        // tag points at.
        for (protocol, whole) in [("2", false), ("0", true)] {
            let cache = scratch.join(format!("cache-{protocol}.git"));
            fs::create_dir(&cache).unwrap();
            git(&cache, &["init", "-q", "--bare"]).unwrap();
            git(&cache, &["config", "protocol.version", protocol]).unwrap();
            fetch_history(&cache, url.as_str(), &pinned, "file").unwrap();
            let has = |commit: &str| git(&cache, &["cat-file", "-e", commit]).is_ok();
            assert!(has(&pinned) && has(&before));
            assert_eq!(has(&newer), whole, "protocol {protocol}");
        }
    }

    #[test]
    fn a_dependency_whose_fetch_was_cut_is_fetched_again() {
        let scratch = ScratchDir::new("motor-dependency-cut");
        let source = scratch.join("source");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q", "-b", "main"]).unwrap();
        fs::write(source.join("lib.rs"), "pub fn f() {}\n").unwrap();
        git(&source, &["add", "lib.rs"]).unwrap();
        let identity = [
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ];
        git(
            &source,
            &[&identity[..], &["commit", "-qm", "one"]].concat(),
        )
        .unwrap();
        let commit = git(&source, &["rev-parse", "HEAD"]).unwrap();
        let url = "https://example.invalid/dependency.git";
        let cache = Cache::new(&scratch.join("state")).with_fixture_source(url, &source);
        // The commit arrived, and its files didn't.
        let path = cache.repository(url);
        fs::create_dir_all(&path).unwrap();
        git(&path, &["init", "-q", "--bare"]).unwrap();
        let object = format!("objects/{}/{}", &commit[..2], &commit[2..]);
        fs::create_dir_all(path.join(&object).parent().unwrap()).unwrap();
        fs::copy(source.join(".git").join(&object), path.join(&object)).unwrap();
        assert_eq!(git(&path, &["cat-file", "-t", &commit]).unwrap(), "commit");
        git(&path, &["rev-list", "--objects", &commit]).unwrap_err();

        assert_eq!(cache.find(url, &commit, false).unwrap(), None);
        assert_eq!(
            cache.find(url, &commit, true).unwrap().as_ref(),
            Some(&path)
        );
        git(&path, &["rev-list", "--objects", &commit]).unwrap();
        // From now on it needs no network.
        assert_eq!(cache.find(url, &commit, false).unwrap(), Some(path));
    }

    #[test]
    fn concurrent_fetch_waits_for_the_lock_and_reuses_the_commit() {
        let scratch = ScratchDir::new("motor-dependency-lock");
        let source = scratch.join("remote");
        fs::create_dir(&source).unwrap();
        git(&source, &["init"]).unwrap();
        git(
            &source,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "locked",
            ],
        )
        .unwrap();
        let commit = git(&source, &["rev-parse", "HEAD"]).unwrap();
        let url = "https://example.invalid/dependency.git";
        let cache = Cache::new(&scratch).with_fixture_source(url, &source);
        let path = cache.repository(url);
        let mut second = cache.clone();
        let (lock, arrived) = second.hold_fetch_lock(url);
        thread::scope(|scope| {
            let waiter = scope.spawn(|| second.find(url, &commit, true));
            arrived.recv_timeout(Duration::from_secs(5)).unwrap();
            let fetched = cache.fetch(&path, url, &commit);
            let reused = cache.find(url, &commit, false).unwrap();
            let removed = fs::remove_dir_all(&source);
            drop(lock);
            fetched.unwrap();
            removed.unwrap();
            assert_eq!(
                reused.as_ref(),
                Some(&path),
                "lookup must not wait for the fetch lock"
            );
            let result = waiter.join().unwrap().unwrap().expect("cached commit");
            assert_eq!(result, path);
            assert!(has_commit(&result, &commit));
        });
    }

    #[test]
    fn cleanup_removes_old_repositories_but_keeps_fresh_and_locked_ones() {
        let scratch = ScratchDir::new("motor-dependency-retention");
        let cache = Cache::new(&scratch);
        let now = SystemTime::now();
        let old = now - Duration::from_secs(31 * 24 * 60 * 60);
        let make = |name, modified| {
            let path = cache.repository(name);
            fs::create_dir_all(&path).unwrap();
            set_modified(&path, modified).unwrap();
            path
        };
        let stale = make("https://example.invalid/stale", old);
        let fresh = make("https://example.invalid/fresh", now);
        let busy = make("https://example.invalid/busy", old);
        let file = open_lock(&busy).unwrap();
        FileExt::lock_exclusive(&file).unwrap();

        cache.prune(now).unwrap();
        assert!(!stale.exists());
        assert!(fresh.is_dir());
        assert!(busy.is_dir());
        drop(file);
        cache.prune(now).unwrap();
        assert!(!busy.exists());
    }
}
