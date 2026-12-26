//! Provenance-partitioned host storage with serialized quota enforcement.
use super::{bounded_file, protected_directory};
use crate::setup_control;
use motor_winagent::bun::{Check, Integrity, RefusalKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, PoisonError, Weak,
    },
    time::{Duration, Instant},
};

pub(super) const DEFAULT_QUOTA: u64 = 16 * 1024 * 1024 * 1024;
const MAX_OBJECTS: usize = 65_536;
// Reconcile with the files on disk periodically without scanning for every blob.
const RECOUNT_AFTER: usize = 64;
static ACTIVE_PINS: AtomicUsize = AtomicUsize::new(0);
type SharedUsage = Mutex<Option<Usage>>;
// The runner's daemon.lock gives one process ownership of its state directory.
// Preparations in that process share a tally for each store instead of keeping
// separate snapshots. Weak entries let the tally go when the last lease drops.
static STORE_USAGE: Mutex<BTreeMap<PathBuf, Weak<SharedUsage>>> = Mutex::new(BTreeMap::new());
#[cfg(test)]
thread_local! {
    pub(super) static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Provenance {
    pub registry: String,
    pub origin: String,
    pub scope: Option<String>,
    pub credentialed: bool,
}
impl Provenance {
    pub fn partition(&self, root: &Path) -> PathBuf {
        let origin = format!(
            "{:x}",
            Sha256::digest(format!("{}\n{}", self.registry, self.credentialed).as_bytes())
        );
        let scope = self.scope.as_ref().map_or_else(
            || "_public".into(),
            |scope| format!("{:x}", Sha256::digest(scope.as_bytes())),
        );
        root.join(origin).join(scope)
    }
}

#[derive(Default, Debug)]
pub(crate) struct Lease {
    job_id: Option<uuid::Uuid>,
    // Workspaces can request the same blob repeatedly. Keep one shared lock
    // per store path, bounded by the store's object limit, not by lockfile rows.
    pins: BTreeMap<PathBuf, File>,
    usage: Option<(PathBuf, Arc<SharedUsage>)>,
}

#[derive(Debug)]
struct Usage {
    bytes: u64,
    objects: usize,
    additions: usize,
}

impl Usage {
    fn fits(&self, quota: u64, bytes: u64, objects: usize) -> bool {
        self.bytes.checked_add(bytes).is_some_and(|n| n <= quota)
            && self.objects + objects <= MAX_OBJECTS
    }
}

impl Lease {
    pub(super) fn for_job(job_id: uuid::Uuid) -> Self {
        Self {
            job_id: Some(job_id),
            pins: BTreeMap::new(),
            usage: None,
        }
    }

    fn shared_usage(&mut self, root: &Path) -> Arc<SharedUsage> {
        if let Some((_, usage)) = self
            .usage
            .as_ref()
            .filter(|(path, _)| path.as_path() == root)
        {
            return Arc::clone(usage);
        }
        let mut stores = STORE_USAGE.lock().unwrap_or_else(PoisonError::into_inner);
        let usage = stores.get(root).and_then(Weak::upgrade).unwrap_or_else(|| {
            stores.retain(|_, usage| usage.strong_count() != 0);
            let usage = Arc::new(Mutex::new(None));
            stores.insert(root.to_owned(), Arc::downgrade(&usage));
            usage
        });
        self.usage = Some((root.to_owned(), Arc::clone(&usage)));
        usage
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let pins = std::mem::take(&mut self.pins);
        let released = pins.len();
        drop(pins);
        let total = ACTIVE_PINS.fetch_sub(released, Ordering::Relaxed) - released;
        tracing::info!(job_id = ?self.job_id, released_pins = released, runner_pins = total,
            "Bun package lease dropped");
    }
}
pub(crate) fn log_pin_usage() {
    // Compare tracked leases with the kernel on Linux so an untracked open
    // descriptor is visible too. Never emit registry paths or credentials.
    #[cfg(target_os = "linux")]
    let open_pin_fds = fs::read_dir("/proc/self/fd").ok().map(|entries| {
        entries
            .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
            .filter(|path| {
                let path = path.to_string_lossy();
                path.contains("/bun-cas/")
                    && (path.ends_with(".pin") || path.ends_with(".pin (deleted)"))
            })
            .count()
    });
    #[cfg(not(target_os = "linux"))]
    let open_pin_fds: Option<usize> = None;
    tracing::info!(
        runner_pins = ACTIVE_PINS.load(Ordering::Relaxed),
        ?open_pin_fds,
        "Bun package pin usage"
    );
}
#[cfg(test)]
impl Lease {
    pub(crate) fn for_test(reference: File) -> Self {
        ACTIVE_PINS.fetch_add(1, Ordering::Relaxed);
        Self {
            pins: BTreeMap::from([(PathBuf::new(), reference)]),
            job_id: None,
            usage: None,
        }
    }
    pub(crate) fn pin_count(&self) -> usize {
        self.pins.len()
    }
    // Only the Linux descriptor-count test uses it (it reads /proc/self/fd).
    #[cfg(target_os = "linux")]
    pub(crate) fn prepare_for_test(root: &Path) -> Self {
        let source = Provenance {
            registry: "https://registry.npmjs.org/".into(),
            origin: "https://registry.npmjs.org".into(),
            scope: None,
            credentialed: false,
        };
        let mut lease = Self::default();
        for body in [b"first".as_slice(), b"second", b"third"] {
            let integrity = Integrity {
                algorithm: "sha256".into(),
                hex: format!("{:x}", Sha256::digest(body)),
            };
            get(root, &source, &integrity, 1024, &mut lease, || {
                Ok(body.to_vec())
            })
            .unwrap();
        }
        lease
    }
}

fn contended(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

fn lock(root: &Path) -> io::Result<File> {
    setup_control::check()?;
    protected_directory(root)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("publication.lock"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        setup_control::check()?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if contended(&error) && Instant::now() < deadline => {
                setup_control::pause(Duration::from_millis(10))?;
            }
            Err(error) => return Err(error),
        }
    }
}
fn provenance(root: &Path, expected: &Provenance, create: bool) -> io::Result<PathBuf> {
    let partition = expected.partition(root);
    protected_directory(partition.parent().unwrap())?;
    protected_directory(&partition)?;
    let path = partition.join("provenance.json");
    if path.exists() {
        let actual: Provenance = serde_json::from_slice(&bounded_file(&path, 16 * 1024)?)?;
        if actual != *expected {
            return Err(io::Error::other("Bun provenance mismatch"));
        }
    } else {
        if !create {
            return Err(io::Error::other("Bun blob has no recorded provenance"));
        }
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        file.write_all(&serde_json::to_vec(expected)?)?;
        file.sync_all()?;
    }
    Ok(partition)
}
fn pin(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("pin"))
}
fn replace_recency(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // The publication lock serializes writers. The counter and each sidecar
    // have different stems, and the .tmp suffix keeps them out of blob scans.
    let temporary = path.with_extension("tmp");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    drop(file);
    // No disk flush is needed: after a power cut an empty counter triggers
    // one recount, and an empty .used file only makes that blob evict earlier.
    fs::rename(temporary, path)
}
fn touch(root: &Path, path: &Path) -> io::Result<()> {
    let counter = root.join("access-counter");
    let previous = match fs::read_to_string(&counter)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        Some(previous) => previous,
        None => {
            // A lost counter must not make a new hit look older than the surviving blobs.
            let mut entries = Vec::new();
            blobs(root, &mut entries)?;
            entries
                .into_iter()
                .map(|(used, _, _)| used)
                .max()
                .unwrap_or(0)
        }
    };
    let next = previous
        .checked_add(1)
        .ok_or_else(|| io::Error::other("Bun access counter exhausted"))?
        .to_string();
    // Stopping between the renames can skip a value but cannot reuse it.
    replace_recency(&counter, next.as_bytes())?;
    replace_recency(&path.with_extension("used"), next.as_bytes())
}
fn blobs(root: &Path, output: &mut Vec<(u64, PathBuf, u64)>) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        setup_control::check()?;
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_symlink() {
            return Err(io::Error::other("Bun store link"));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(io::Error::other("Bun store reparse point"));
            }
        }
        if metadata.is_dir() {
            blobs(&entry.path(), output)?;
        } else {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.len(), 64 | 128) && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                let used = fs::read_to_string(entry.path().with_extension("used"))
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                output.push((used, entry.path(), metadata.len()));
            }
        }
    }
    Ok(())
}
fn prune(mut directory: &Path, root: &Path) -> io::Result<()> {
    while directory != root {
        let entries = fs::read_dir(directory)?
            .map(|entry| {
                setup_control::check()?;
                entry
            })
            .collect::<io::Result<Vec<_>>>()?;
        if entries.len() == 1 && entries[0].file_name() == "provenance.json" {
            fs::remove_file(entries[0].path())?;
        } else if !entries.is_empty() {
            break;
        }
        fs::remove_dir(directory)?;
        directory = directory
            .parent()
            .ok_or_else(|| io::Error::other("Bun store parent"))?;
    }
    Ok(())
}
fn lock_usage(shared: &SharedUsage) -> MutexGuard<'_, Option<Usage>> {
    shared.lock().unwrap_or_else(|error| {
        // A panic may have changed the files without updating the tally.
        let mut usage = error.into_inner();
        *usage = None;
        shared.clear_poison();
        usage
    })
}
fn ensure_room(
    usage: &mut Option<Usage>,
    root: &Path,
    quota: u64,
    bytes: u64,
    adding: bool,
) -> io::Result<()> {
    let objects = usize::from(adding);
    if usage.as_ref().is_none_or(|usage| {
        !usage.fits(quota, bytes, objects) || (adding && usage.additions >= RECOUNT_AFTER)
    }) {
        *usage = None;
        *usage = Some(make_room(root, quota, bytes, objects)?);
    }
    Ok(())
}
fn make_room(root: &Path, quota: u64, bytes: u64, objects: usize) -> io::Result<Usage> {
    #[cfg(test)]
    SCANS.set(SCANS.get() + 1);
    let mut entries = Vec::new();
    blobs(root, &mut entries)?;
    let size = entries.iter().try_fold(0u64, |n, entry| {
        n.checked_add(entry.2)
            .ok_or_else(|| io::Error::other("Bun size overflow"))
    })?;
    let mut usage = Usage {
        bytes: size,
        objects: entries.len(),
        additions: 0,
    };
    if usage.fits(quota, bytes, objects) {
        return Ok(usage);
    }
    entries.sort();
    for (_, path, evicted_bytes) in entries {
        setup_control::check()?;
        if usage.fits(quota, bytes, objects) {
            return Ok(usage);
        }
        let reference = pin(&path)?;
        match fs2::FileExt::try_lock_exclusive(&reference) {
            Ok(()) => {
                fs::remove_file(&path)?;
                let _ = fs::remove_file(path.with_extension("used"));
                let _ = fs::remove_file(path.with_extension("pin"));
                usage.bytes -= evicted_bytes;
                usage.objects -= 1;
                drop(reference);
                prune(path.parent().unwrap(), root)?;
            }
            Err(error) if contended(&error) => (),
            Err(error) => return Err(error),
        }
    }
    if usage.fits(quota, bytes, objects) {
        Ok(usage)
    } else {
        Err(io::Error::other(
            "Bun host quota is occupied by active jobs",
        ))
    }
}
fn mismatch(
    root: &Path,
    source: &Provenance,
    integrity: &Integrity,
    bytes: &[u8],
) -> io::Result<()> {
    let directory = root.join("quarantine");
    protected_directory(&directory)?;
    // One bounded diagnostic replaces the previous mismatch; rejected bodies
    // are never retained and cannot consume the package-store byte budget.
    fs::write(
        directory.join("last-mismatch.json"),
        serde_json::to_vec(&serde_json::json!({
            "origin": source.origin, "scope": source.scope, "expected": integrity,
            "actual_sha256": format!("{:x}", Sha256::digest(bytes)), "size": bytes.len()
        }))?,
    )
}

pub(super) enum GetError {
    Refused(RefusalKind, Check),
    Stopped(io::Error),
}

fn cache_error(check: Check) -> impl FnOnce(io::Error) -> GetError {
    move |error| {
        if setup_control::is_stopped(&error) {
            GetError::Stopped(error)
        } else {
            GetError::Refused(RefusalKind::BunCacheMissing, check)
        }
    }
}

#[cfg(test)]
pub(super) fn get(
    root: &Path,
    source: &Provenance,
    integrity: &Integrity,
    quota: u64,
    lease: &mut Lease,
    download: impl FnMut() -> Result<Vec<u8>, RefusalKind>,
) -> Result<Vec<u8>, RefusalKind> {
    get_checked(root, source, integrity, quota, lease, download).map_err(|error| match error {
        GetError::Refused(kind, _) => kind,
        GetError::Stopped(error) => panic!("unexpected stop in store test: {error}"),
    })
}

pub(super) fn get_checked(
    root: &Path,
    source: &Provenance,
    integrity: &Integrity,
    quota: u64,
    lease: &mut Lease,
    mut download: impl FnMut() -> Result<Vec<u8>, RefusalKind>,
) -> Result<Vec<u8>, GetError> {
    if !integrity.valid() {
        return Err(GetError::Refused(RefusalKind::BunLockInvalid, Check::Lock));
    }
    let publish_error = || cache_error(Check::CachePublish);
    let publication = lock(root).map_err(cache_error(Check::CacheLock))?;
    let partition = source.partition(root);
    let directory = partition.join(&integrity.algorithm);
    let path = directory.join(&integrity.hex);
    if path.exists() {
        provenance(root, source, false).map_err(cache_error(Check::CacheProvenance))?;
        #[cfg(windows)]
        super::protection::check(&path, 0).map_err(cache_error(Check::CacheProtection))?;
    }
    setup_control::check().map_err(GetError::Stopped)?;
    let cached = match bounded_file(&path, motor_winagent::bun::MAX_BLOB_BYTES) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(cache_error(Check::CacheRead)(error)),
    };
    drop(publication);
    let bytes = match cached {
        Some(bytes) => bytes,
        None => {
            setup_control::check().map_err(GetError::Stopped)?;
            let result = download();
            setup_control::check().map_err(GetError::Stopped)?;
            result.map_err(|kind| GetError::Refused(kind, Check::Download))?
        }
    };
    let _publication = lock(root).map_err(cache_error(Check::CacheLock))?;
    let shared = lease.shared_usage(root);
    // Keep the publication lock through the room check, link, and accounting
    // update so no preparation can reserve space from an outdated tally.
    let mut usage = lock_usage(&shared);
    if !integrity.verify(&bytes) {
        mismatch(root, source, integrity, &bytes).map_err(publish_error())?;
        if path.exists() {
            let reference = pin(&path).map_err(publish_error())?;
            if fs2::FileExt::try_lock_exclusive(&reference).is_ok() {
                let _ = fs::remove_file(&path);
                *usage = None;
            }
        }
        return Err(GetError::Refused(
            RefusalKind::BunIntegrityMismatch,
            Check::Integrity,
        ));
    }
    let reference = if path.exists() {
        let reference = if lease.pins.contains_key(&path) {
            None
        } else {
            let reference = pin(&path).map_err(publish_error())?;
            fs2::FileExt::lock_shared(&reference).map_err(publish_error())?;
            Some(reference)
        };
        ensure_room(&mut usage, root, quota, 0, false).map_err(cache_error(Check::CacheQuota))?;
        reference
    } else {
        ensure_room(&mut usage, root, quota, bytes.len() as u64, true)
            .map_err(cache_error(Check::CacheQuota))?;
        provenance(root, source, true).map_err(cache_error(Check::CacheProvenance))?;
        protected_directory(&directory).map_err(publish_error())?;
        let reference = pin(&path).map_err(publish_error())?;
        fs2::FileExt::lock_shared(&reference).map_err(publish_error())?;
        Some(reference)
    };
    if !path.exists() {
        let temporary = directory.join(format!(".{}", uuid::Uuid::now_v7()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(publish_error())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(publish_error())?;
        fs::hard_link(&temporary, &path).map_err(publish_error())?;
        if let Some(usage) = &mut *usage {
            usage.bytes += bytes.len() as u64;
            usage.objects += 1;
            usage.additions += 1;
        }
        fs::remove_file(temporary).map_err(publish_error())?;
    }
    touch(root, &path).map_err(publish_error())?;
    if let Some(reference) = reference {
        let previous = lease.pins.insert(path, reference);
        if previous.is_none() {
            let total = ACTIVE_PINS.fetch_add(1, Ordering::Relaxed) + 1;
            // A large lockfile takes over a thousand pins. Log only a lease's
            // first one; the drop line reports how many the job held in total.
            if lease.pins.len() == 1 {
                tracing::info!(job_id = ?lease.job_id, lease_pins = 1, runner_pins = total,
                    "Bun package pin acquired");
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoned_usage_is_recounted_before_reserving_space() {
        let scratch = cortexkit_test_support::ScratchDir::new("bun-poisoned-usage");
        let root = scratch.path();
        let _publication = lock(root).unwrap();
        let shared = Mutex::new(Some(Usage {
            bytes: 0,
            objects: 0,
            additions: 0,
        }));
        assert!(std::panic::catch_unwind(|| {
            let _usage = shared.lock().unwrap();
            fs::write(root.join("a".repeat(64)), b"aa").unwrap();
            panic!("interrupted before updating store usage");
        })
        .is_err());

        let mut usage = lock_usage(&shared);
        ensure_room(&mut usage, root, 4, 1, true).unwrap();
        let usage = usage.as_ref().unwrap();
        assert_eq!((usage.bytes, usage.objects), (2, 1));
        assert!(!shared.is_poisoned());
    }
}
