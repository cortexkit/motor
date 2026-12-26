//! Reclaim superseded workspace crate outputs before an exclusive job starts.

use crate::{backend::Setup, cargo_gc, workspace, Config};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A checkout with more lock files than this is not swept.
const MAX_LOCKFILES: usize = 128;

#[derive(Deserialize)]
struct Lockfile {
    version: Option<u32>,
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
}

fn read_lockfile(mirror: &Path, oid: &str) -> io::Result<Lockfile> {
    let bytes = workspace::snapshot_lockfile(mirror, oid)?;
    let lock: Lockfile = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
        .ok_or_else(|| io::Error::other("cannot parse snapshot Cargo.lock"))?;
    // Older Cargo lockfiles have no format version, but an empty or unrelated
    // TOML document must not be mistaken for removal of every local package.
    if lock.version.is_none() && lock.package.is_empty() {
        return Err(io::Error::other(
            "no package list or format version in Cargo.lock",
        ));
    }
    Ok(lock)
}

fn packages(lock: &Lockfile) -> BTreeMap<&str, Option<&Package>> {
    let mut names = BTreeMap::new();
    for package in &lock.package {
        names
            .entry(package.name.as_str())
            .and_modify(|entry| *entry = None)
            .or_insert(Some(package));
    }
    names
}

fn safe_package_name(name: &str) -> bool {
    // Cargo allows a wider alphabet, but the output walker recognizes only
    // ASCII names. Require an identifier start as well as a safe path component.
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// The packages of each lock file of one snapshot, by the lock file's path. A
/// name that one lock file has twice maps to `None`.
type Locks<'a> = BTreeMap<&'a [u8], BTreeMap<&'a str, Option<&'a Package>>>;

/// The versions of a local crate in all lock files of a snapshot, or `None` if
/// one of them has the name twice or from elsewhere.
fn local_versions<'a>(locks: &Locks<'a>, name: &str) -> Option<BTreeSet<&'a str>> {
    locks
        .values()
        .filter_map(|packages| packages.get(name))
        .map(|package| {
            package
                .filter(|package| package.source.is_none())
                .map(|package| package.version.as_str())
        })
        .collect()
}

struct Crates<'a> {
    changed: BTreeSet<&'a str>,
    names: BTreeSet<&'a str>,
    normalized: BTreeMap<String, BTreeSet<&'a str>>,
}

impl<'a> Crates<'a> {
    /// All projects of a checkout build into its top `target`, and an output
    /// doesn't say which version it is. A crate counts as changed only if none of
    /// its earlier versions is still in any lock file.
    fn between(old: &Locks<'a>, new: &Locks<'a>) -> Self {
        let names: BTreeSet<_> = old
            .values()
            .chain(new.values())
            .flat_map(|packages| packages.keys().copied())
            .collect();
        let mut normalized = BTreeMap::<_, BTreeSet<_>>::new();
        for &name in &names {
            normalized
                .entry(name.replace('-', "_"))
                .or_default()
                .insert(name);
        }
        let changed = names
            .iter()
            .copied()
            .filter(|name| {
                // A lock file that is gone may only be untracked now, and its
                // project may still build.
                let known = old
                    .iter()
                    .filter(|(_, packages)| packages.contains_key(name))
                    .all(|(path, _)| new.contains_key(path));
                let (Some(before), Some(after)) =
                    (local_versions(old, name), local_versions(new, name))
                else {
                    return false;
                };
                known && safe_package_name(name) && !before.is_empty() && before.is_disjoint(&after)
            })
            .collect();
        Self {
            changed,
            names,
            normalized,
        }
    }

    fn changed_target(&self, stem: &str, lib: Option<&str>, exact: bool) -> bool {
        // Distinct package names can share a Rust target spelling, or a binary
        // name can look like a lib-prefixed target. An ambiguous output stays.
        let mut owners = self
            .normalized
            .get(stem)
            .into_iter()
            .flatten()
            .copied()
            .chain(
                lib.and_then(|lib| self.normalized.get(lib))
                    .into_iter()
                    .flatten()
                    .copied(),
            )
            .chain(exact.then(|| self.names.get(stem).copied()).flatten());
        owners
            .next()
            .is_some_and(|first| self.changed.contains(first) && owners.all(|owner| owner == first))
    }
}

pub(crate) fn prepare(config: &Config, trees: &workspace::Trees, s: &Setup, checkout: &Path) {
    if !config.per_job || config.boat_profile {
        return;
    }
    let Some(previous) = s
        .previous_snapshot
        .as_deref()
        .filter(|commit| !commit.is_empty())
    else {
        return;
    };
    let incoming = &s.request.snapshot_commit;
    if previous == incoming {
        return;
    }
    let mirror = trees.mirror(
        crate::caller_path::request(&s.request)
            .caller_repository_root
            .text(),
    );
    if let Err(error) = sweep(config, &mirror, checkout, previous, incoming) {
        tracing::warn!(workspace = %checkout.display(), %error, "Cargo version sweep skipped or incomplete");
    }
}

fn sweep(
    config: &Config,
    mirror: &Path,
    checkout: &Path,
    previous: &str,
    incoming: &str,
) -> io::Result<()> {
    let old = workspace::snapshot_lockfiles(mirror, previous)?;
    let new = workspace::snapshot_lockfiles(mirror, incoming)?;
    if old == new {
        return Ok(());
    }
    if old.len().max(new.len()) > MAX_LOCKFILES {
        return Err(io::Error::other("too many Cargo.lock files"));
    }
    // Most lock files are the same in both snapshots, so read each blob once.
    let mut contents = BTreeMap::new();
    for oid in old.values().chain(new.values()) {
        if !contents.contains_key(oid) {
            contents.insert(oid, read_lockfile(mirror, oid)?);
        }
    }
    let locks = |files| -> Locks<'_> {
        let files: &BTreeMap<Vec<u8>, String> = files;
        files
            .iter()
            .map(|(path, oid)| (path.as_slice(), packages(&contents[oid])))
            .collect()
    };
    let crates = Crates::between(&locks(&old), &locks(&new));
    if crates.changed.is_empty() {
        return Ok(());
    }
    let _tree = crate::tree_access::lock_for_setup(crate::caller_path::host(checkout))?;
    config.source_seals.check_host(checkout)?;
    let target = checkout.join("target");
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_dir() => metadata,
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let device = metadata.dev();
    let outputs = select(&target, device, &crates)?;
    if !outputs.is_empty() {
        let bytes_freed =
            crate::engine::remove_swept_build_paths(config, &target, &outputs, device)?;
        tracing::info!(workspace = %checkout.display(), crates = ?crates.changed, bytes_freed,
            "Cargo version sweep removed superseded outputs");
    }
    Ok(())
}

fn select(target: &Path, device: u64, crates: &Crates<'_>) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for profile in cargo_gc::stale_profiles(target, Some(device))? {
        if profile == target.join("bd") {
            continue;
        }
        for dir in ["deps", ".fingerprint", "build", "incremental"] {
            for path in cargo_gc::directories_on(&profile.join(dir), Some(device))? {
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let metadata = fs::symlink_metadata(&path)?;
                if metadata.dev() != device {
                    continue;
                }
                let selected = match dir {
                    "deps"
                        if metadata.is_file() || (metadata.is_dir() && name.ends_with(".dSYM")) =>
                    {
                        cargo_gc::dep_parts(name).is_some_and(|(stem, _)| {
                            let lib = stem.strip_prefix("lib").filter(|_| name.contains('.'));
                            crates.changed_target(stem, lib, true)
                        })
                    }
                    "incremental" if metadata.is_dir() => {
                        name.rsplit_once('-').is_some_and(|(stem, hash)| {
                            // rustc encodes the u64 crate ID in fixed-width lowercase base 36.
                            hash.len() == 13
                                && hash
                                    .bytes()
                                    .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
                                && crates.changed_target(stem, None, false)
                        })
                    }
                    "build" if metadata.is_dir() && crates.names.contains(name) => {
                        // A package name can end in a hash; do not treat its
                        // directory as another crate's name-hash unit.
                        crates.changed.contains(name) && v2_package(&path, device)?
                    }
                    "build" | ".fingerprint" if metadata.is_dir() => cargo_gc::unit_parts(name)
                        .is_some_and(|(package, _)| crates.changed.contains(package)),
                    _ => false,
                };
                if selected && physical_tree(&path, device)? {
                    paths.push(path);
                }
            }
        }
    }
    Ok(paths)
}

fn v2_package(path: &Path, device: u64) -> io::Result<bool> {
    let units = cargo_gc::directories_on(path, Some(device))?;
    for unit in &units {
        if cargo_gc::hex_component(unit, 16).is_none() {
            return Ok(false);
        }
        let children = cargo_gc::directories_on(unit, Some(device))?;
        if !cargo_gc::v2_unit_shape(&children) {
            return Ok(false);
        }
    }
    Ok(!units.is_empty())
}

fn physical_tree(path: &Path, device: u64) -> io::Result<bool> {
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.dev() != device || !(metadata.is_dir() || metadata.is_file()) {
            return Ok(false);
        }
        if metadata.is_dir() {
            pending.extend(cargo_gc::directories_on(&path, Some(device))?);
        }
    }
    Ok(true)
}
