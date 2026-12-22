//! `motor-runner seed-git`: give a machine image the published Git history of
//! public repositories, so a job's first upload carries only what is new.
//!
//! `script/boat-image/git-seed.py` writes one bundle per repository and per
//! pinned Git dependency, plus a manifest. The import below goes through the
//! same functions as a job's upload, so the mirrors get the names, layout,
//! ownership and modes the runner expects.
//!
//! Errors name an entry by its number in the manifest. Image build output is
//! kept, and a manifest's paths name the operator's account.
use crate::workspace::{self, dependencies, Trees};
use fs2::FileExt;
use motor_protocol::{BundleManifest, GitDependency, RepositoryCandidates};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const USAGE: &str = "usage: motor-runner seed-git --state-root DIR [--instance NAME] \
--manifest FILE --manifest-sha256 HEX (--bundles DIR | --check)";

/// The one ref a repository bundle carries. An upload's refs must start with
/// `refs/ck-motor/` too, which `Trees::fetch` checks.
const BUNDLE_REF: &str = "refs/ck-motor/seed";

/// More than any real manifest needs; it bounds what a wrong path can read.
const MANIFEST_LIMIT: u64 = 4 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    captured_at: String,
    entries: Vec<Entry>,
    total_bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Repository,
    Dependency,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    kind: Kind,
    /// A repository's path on the callers' machines, which names its mirror.
    path: Option<String>,
    /// A dependency's URL exactly as the caller's lockfile spells it.
    url: Option<String>,
    commit: String,
    bytes: u64,
    /// Also the bundle's file name: `<sha256>.bundle`.
    sha256: String,
}

enum Source<'a> {
    Repository(&'a str),
    Dependency(&'a str),
}

fn refused(detail: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail.to_string())
}

fn hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Entry {
    fn source(&self) -> io::Result<Source<'_>> {
        match (&self.kind, &self.path, &self.url) {
            (Kind::Repository, Some(path), None)
                if path.starts_with('/') && !path.chars().any(char::is_control) =>
            {
                Ok(Source::Repository(path))
            }
            (Kind::Dependency, None, Some(url)) if dependencies::valid_url(url) => {
                Ok(Source::Dependency(url))
            }
            _ => Err(refused("needs one valid path or URL for its kind")),
        }
    }

    /// Copy this entry's bundle into `output`, refusing unless its size and
    /// digest are the manifest's.
    fn copy(&self, bundles: &Path, output: &mut impl Write) -> io::Result<()> {
        let mut input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(bundles.join(format!("{}.bundle", self.sha256)))?;
        let metadata = input.metadata()?;
        if !metadata.is_file() || metadata.len() != self.bytes {
            return Err(refused("bundle size differs from the manifest"));
        }
        let mut digest = Sha256::new();
        let mut buffer = vec![0; 1 << 20];
        loop {
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
            output.write_all(&buffer[..n])?;
        }
        if format!("{:x}", digest.finalize()) != self.sha256 {
            return Err(refused("bundle SHA-256 differs from the manifest"));
        }
        output.flush()
    }
}

impl Manifest {
    fn read(path: &Path, sha256: &str) -> io::Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MANIFEST_LIMIT + 1)
            .read_to_end(&mut bytes)?;
        if format!("{:x}", Sha256::digest(&bytes)) != sha256 {
            return Err(refused("Git seed manifest SHA-256 mismatch"));
        }
        let manifest: Self = serde_json::from_slice(&bytes).map_err(refused)?;
        if manifest.schema != 1 || manifest.entries.is_empty() {
            return Err(refused("unsupported or empty Git seed manifest"));
        }
        let mut sources = BTreeSet::new();
        let mut files = BTreeMap::new();
        for (index, entry) in manifest.entries.iter().enumerate() {
            let source = entry.source().map_err(at(index))?;
            if !dependencies::valid_commit(&entry.commit) || !hex_digest(&entry.sha256) {
                return Err(at(index)(refused("has an invalid commit or SHA-256")));
            }
            // A repository has one seeded commit; a dependency can be pinned
            // at several.
            let unique = match source {
                Source::Repository(path) => sources.insert((path, "")),
                Source::Dependency(url) => sources.insert((url, entry.commit.as_str())),
            };
            if !unique {
                return Err(at(index)(refused("repeats an earlier entry")));
            }
            if *files.entry(&entry.sha256).or_insert(entry.bytes) != entry.bytes {
                return Err(at(index)(refused("gives a bundle a second size")));
            }
        }
        if files.values().sum::<u64>() != manifest.total_bytes {
            return Err(refused("Git seed manifest total differs from its entries"));
        }
        Ok(manifest)
    }

    /// Entries the runner would not report as held, by number.
    fn missing(&self, trees: &Trees) -> io::Result<Vec<usize>> {
        let mut missing = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            let commits = match entry.source()? {
                Source::Repository(path) => {
                    trees
                        .have(vec![RepositoryCandidates {
                            repository: path.to_owned(),
                            commits: vec![entry.commit.clone()],
                        }])
                        .remove(0)
                        .commits
                }
                Source::Dependency(url) => {
                    trees
                        .have_dependencies(vec![url.to_owned()])?
                        .remove(0)
                        .commits
                }
            };
            if !commits.contains(&entry.commit) {
                missing.push(index + 1);
            }
        }
        Ok(missing)
    }

    fn require_held(&self, trees: &Trees) -> io::Result<()> {
        let missing = self.missing(trees)?;
        if missing.is_empty() {
            return Ok(());
        }
        Err(refused(format!(
            "the runner would not report {} of {} Git seed entries as held: {missing:?}",
            missing.len(),
            self.entries.len()
        )))
    }

    /// Counts only: the image inventory records this and must not name a path.
    fn report(&self, started: Instant) -> serde_json::Value {
        let repositories = self
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, Kind::Repository))
            .count();
        serde_json::json!({
            "captured_at": self.captured_at,
            "entries": self.entries.len(),
            "repositories": repositories,
            "dependencies": self.entries.len() - repositories,
            "bytes": self.total_bytes,
            "seconds": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        })
    }
}

fn at(index: usize) -> impl Fn(io::Error) -> io::Error {
    move |error| {
        io::Error::new(
            error.kind(),
            format!("Git seed entry {}: {error}", index + 1),
        )
    }
}

/// The instance's state directory, which the runner creates when it first
/// starts. Requiring it here means this command never decides its layout.
fn state_directory(state_root: &Path, instance: &str) -> io::Result<PathBuf> {
    let mut parts = Path::new(instance).components();
    if !matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(refused("invalid runner instance name"));
    }
    let state = fs::canonicalize(state_root)?.join(instance);
    let metadata = fs::symlink_metadata(&state).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "no runner state directory {}; start the runner once first: {error}",
                state.display()
            ),
        )
    })?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(refused(
            "seed-git must run as the account that owns the runner state directory",
        ));
    }
    Ok(state)
}

fn trees(state: &Path) -> Trees {
    Trees {
        mirrors: state.join("mirrors"),
        state: state.to_path_buf(),
        compacting: Arc::default(),
        mirror_locks: Mutex::default(),
    }
}

fn import_entry(
    trees: &Trees,
    entry: &Entry,
    bundles: &Path,
    spool: &Path,
    created: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let (mirror, reference, repository) = match entry.source()? {
        Source::Repository(path) => (trees.mirror(path), BUNDLE_REF.to_owned(), path),
        Source::Dependency(url) => (
            trees.dependency_mirror(url),
            format!("refs/ck-motor/dep/{}", entry.commit),
            url,
        ),
    };
    let pinned = match entry.kind {
        Kind::Repository => format!("{}{}", workspace::SEED_REFS, entry.commit),
        Kind::Dependency => reference.clone(),
    };
    if mirror.exists() {
        // An image rebuilt from an earlier seeded one may already hold it.
        if workspace::git(&mirror, &["rev-parse", "--verify", &pinned])
            .is_ok_and(|commit| commit == entry.commit)
        {
            return Ok(());
        }
    } else {
        created.push(mirror);
    }
    if spool.exists() {
        fs::remove_dir_all(spool)?;
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(spool)?;
    // An upload's spool holds each bundle under its index. The digest is taken
    // again on this copy, so a file changed since the first pass is refused.
    let bundle = spool.join("0");
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&bundle)?;
    entry.copy(bundles, &mut copy)?;
    drop(copy);
    if !workspace::bundle_prerequisites(&bundle)?.is_empty() {
        return Err(refused("bundle does not carry its full history"));
    }
    let heads = workspace::git(spool, &["bundle", "list-heads", "0"])?;
    if heads != format!("{} {reference}", entry.commit) {
        return Err(refused("bundle does not carry exactly the manifest commit"));
    }
    let manifest = BundleManifest {
        index: 0,
        repository: repository.to_owned(),
        length: entry.bytes,
        sha256: entry.sha256.clone(),
    };
    match entry.kind {
        Kind::Repository => {
            trees.fetch(spool, &[manifest], repository, &entry.commit, "", &[])?;
            trees.pin_seed(repository, &entry.commit)
        }
        Kind::Dependency => {
            let dependency = [GitDependency {
                url: repository.to_owned(),
                commits: vec![entry.commit.clone()],
                bundle: Some(manifest),
            }];
            trees.validate_dependency_bundles(spool, &dependency)?;
            trees.import_dependencies(spool, &dependency)
        }
    }
}

/// Import every entry, or refuse and remove every mirror this call created.
fn import(state: &Path, manifest: &Manifest, bundles: &Path) -> io::Result<()> {
    // The runner holds this lock for its whole life. Without it, this command
    // could write into mirrors a runner is reading, pruning or repacking.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join("daemon.lock"))?;
    lock.try_lock_exclusive().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("a runner is using this state directory; stop it before seeding: {error}"),
        )
    })?;
    for (index, entry) in manifest.entries.iter().enumerate() {
        entry.copy(bundles, &mut io::sink()).map_err(at(index))?;
    }
    let trees = trees(state);
    // Startup empties `spools`, so a killed import leaves nothing there.
    let spool = state.join("spools/git-seed");
    let mut created = Vec::new();
    let mut result = manifest
        .entries
        .iter()
        .enumerate()
        .try_for_each(|(index, entry)| {
            import_entry(&trees, entry, bundles, &spool, &mut created).map_err(at(index))
        });
    // A fetch into a mirror that already had several packs repacks it on
    // another thread; the process must not exit halfway through.
    while !trees.compacting.lock().unwrap().is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    if result.is_ok() {
        result = manifest.require_held(&trees);
    }
    let mut leftovers = vec![spool];
    if result.is_err() {
        leftovers.append(&mut created);
    }
    for path in leftovers {
        match fs::remove_dir_all(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                result = result.and(Err(error));
            }
            _ => {}
        }
    }
    result
}

/// Run `seed-git` and return its one-line JSON report.
///
/// `--check` changes nothing and takes no lock, so it also works while the
/// runner serves jobs.
pub fn command(args: &[String]) -> io::Result<String> {
    let started = Instant::now();
    let usage = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
    let mut instance = "main".to_owned();
    let (mut state_root, mut manifest, mut sha256, mut bundles) = (None, None, None, None);
    let mut check = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--check" {
            check = true;
            continue;
        }
        let value = args.next().ok_or_else(usage)?;
        match arg.as_str() {
            "--state-root" => state_root = Some(PathBuf::from(value)),
            "--instance" => instance.clone_from(value),
            "--manifest" => manifest = Some(PathBuf::from(value)),
            "--manifest-sha256" => sha256 = Some(value),
            "--bundles" => bundles = Some(PathBuf::from(value)),
            _ => return Err(usage()),
        }
    }
    let (Some(state_root), Some(manifest), Some(sha256)) = (state_root, manifest, sha256) else {
        return Err(usage());
    };
    if check == bundles.is_some() {
        return Err(usage());
    }
    let manifest = Manifest::read(&manifest, sha256)?;
    let state = state_directory(&state_root, &instance)?;
    match bundles {
        Some(bundles) => import(&state, &manifest, &bundles)?,
        None => manifest.require_held(&trees(&state))?,
    }
    Ok(manifest.report(started).to_string())
}
