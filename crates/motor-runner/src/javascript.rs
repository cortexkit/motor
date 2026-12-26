//! Platform-independent discovery of tracked JavaScript install roots.
use std::path::Path;
#[cfg(any(target_os = "linux", windows, test))]
use std::{collections::BTreeMap, io, path::PathBuf};

#[cfg(any(target_os = "linux", windows, test))]
pub(crate) const JAVASCRIPT_LOCKFILES: [&str; 4] = [
    "bun.lock",
    "bun.lockb",
    "package-lock.json",
    "pnpm-lock.yaml",
];
#[cfg(any(target_os = "linux", windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct JavascriptInstall {
    pub directory: PathBuf,
    pub lockfile: &'static str,
}

#[cfg(any(target_os = "linux", windows, test))]
pub(crate) fn discover_javascript_installs(
    paths: &[PathBuf],
) -> io::Result<Vec<JavascriptInstall>> {
    let mut directories: BTreeMap<PathBuf, (bool, [bool; 4])> = BTreeMap::new();
    for path in paths {
        let name = path.file_name().unwrap_or_default();
        if name == "package.json" || JAVASCRIPT_LOCKFILES.iter().any(|lock| name == *lock) {
            let entry = directories
                .entry(path.parent().unwrap_or(Path::new("")).to_path_buf())
                .or_default();
            if name == "package.json" {
                entry.0 = true;
            } else if let Some(i) = JAVASCRIPT_LOCKFILES.iter().position(|lock| name == *lock) {
                entry.1[i] = true;
            }
        }
    }
    let mut installs = Vec::new();
    for (directory, (manifest, locks)) in directories {
        let lockfile = locks
            .iter()
            .position(|present| *present)
            .map(|i| JAVASCRIPT_LOCKFILES[i]);
        let label = if directory.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &directory
        };
        match (manifest, lockfile) {
            (false, Some(lockfile)) => return Err(io::Error::other(format!(
                "workspace directory {} has {} but no package.json; refusing an unlocked JavaScript install", label.display(), directory.join(lockfile).display()
            ))),
            (true, None) if directory.as_os_str().is_empty() => return Err(io::Error::other(
                "workspace directory . has package.json but no supported JavaScript lockfile (expected bun.lock, bun.lockb, package-lock.json, or pnpm-lock.yaml); refusing an unlocked JavaScript install"
            )),
            (true, Some(lockfile)) => installs.push(JavascriptInstall { directory, lockfile }),
            _ => {}
        }
    }
    installs.sort_by(|a, b| {
        (a.directory.components().count(), &a.directory)
            .cmp(&(b.directory.components().count(), &b.directory))
    });
    Ok(installs)
}

/// The one-line warning, ending in a newline, for a job that starts without the
/// dependencies of a failed install. `lockfile` is relative to `repository`.
/// Only the end of `detail` is kept: package managers print the cause last.
#[cfg(unix)]
pub(crate) fn install_failure_warning(repository: &str, lockfile: &Path, detail: &str) -> String {
    let prefix = format!(
        "warning: JavaScript install failed for {repository:?} using {lockfile:?}; running without installed dependencies: "
    );
    let tail = failure_tail(detail, 4096usize.saturating_sub(prefix.len() + 1));
    format!("{prefix}{tail}\n")
}

#[cfg(unix)]
pub(crate) fn failure_tail(detail: &str, max_bytes: usize) -> String {
    // Reserve room for replacing up to nineteen newlines with " | ".
    let mut start = detail.len().saturating_sub(max_bytes.saturating_sub(38));
    while !detail.is_char_boundary(start) {
        start += 1;
    }
    let lines = detail[start..].lines().rev().take(20).collect::<Vec<_>>();
    lines
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
