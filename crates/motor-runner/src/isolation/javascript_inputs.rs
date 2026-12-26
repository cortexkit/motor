//! Which tracked files decide what a package manager installs, besides the
//! manifests that take part and the local dependencies they name.
//!
//! An install is stored under a key made of its inputs and given to every later
//! job with the same key. A file that is missing here gives one commit the
//! packages of another.

use super::*;

/// Whether the package manager of `install` reads `path` because of its name.
/// Settings below the project count too, because members can have their own.
fn steers(path: &Path, install: &JavascriptInstall) -> bool {
    if path == install.directory.join(install.lockfile) {
        return true;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let manager = javascript_manager(install.lockfile);
    let read = matches!(
        name,
        "package.json" | ".npmrc" | "bunfig.toml" | "pnpm-workspace.yaml"
    ) || match manager {
        // npm prefers it to package-lock.json.
        "npm" => name == "npm-shrinkwrap.json",
        // Its variables can appear in bunfig.toml and .npmrc, and name a registry.
        "bun" => name.starts_with(".env"),
        // Members can have lockfiles of their own, which the project's install uses.
        _ => {
            name.starts_with(".pnpmfile")
                || matches!(name, "package.yaml" | "package.json5" | "pnpm-lock.yaml")
        }
    };
    read && (path.starts_with(&install.directory)
        || install
            .directory
            .starts_with(path.parent().unwrap_or(Path::new(""))))
}

/// The files that `file`, a setting or a link in the checkout, stands for: itself
/// and what a link leads to. Nothing if it doesn't end at a tracked file.
fn tracked_file(
    workspace: &Path,
    tracked: &JavascriptTree,
    beside: &Path,
    name: &str,
) -> Vec<PathBuf> {
    javascript_local_dependency(workspace, tracked, beside, &format!("file:{name}"))
        .ok()
        .filter(|files| {
            files
                .iter()
                .all(|file| tracked.objects[file].kind == "blob")
        })
        .unwrap_or_default()
}

/// The files that steer `install` by their name, and the tracked files that
/// their settings name, such as a program in `git=./tools/git`. Every word that
/// is the path of a tracked file counts, whatever its setting means.
pub(super) fn steering_files(
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> BTreeSet<PathBuf> {
    let project = install.directory.join("package.json");
    let mut files = BTreeSet::new();
    for path in tracked.paths.iter().filter(|path| steers(path, install)) {
        files.insert(path.clone());
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let read = tracked_file(workspace, tracked, path, name);
        files.extend(read.iter().cloned());
        let settings = matches!(name, ".npmrc" | "bunfig.toml" | "pnpm-workspace.yaml")
            || name.starts_with(".env");
        let Some(file) = read.last().filter(|_| settings) else {
            continue;
        };
        let text = fs::read(workspace.join(file)).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        let separator = |c: char| c.is_whitespace() || "=:;,\"'[]{}".contains(c);
        for word in text.split(separator).filter(|word| !word.is_empty()) {
            for beside in [path, &project] {
                files.extend(tracked_file(workspace, tracked, beside, word));
            }
        }
    }
    files
}

/// The patches that the manifest at `path` has Bun apply. Bun reads them from the
/// project's own manifest, or from that of the workspace around it. `bun.lock`
/// names a patch but holds nothing of its content. pnpm's lockfile has a hash of
/// each patch, and npm has no patches.
pub(super) fn patches(
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
    path: &Path,
    manifest: &serde_json::Value,
) -> io::Result<Vec<PathBuf>> {
    let directory = path.parent().unwrap_or(Path::new(""));
    if javascript_manager(install.lockfile) != "bun" || !install.directory.starts_with(directory) {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    let named = manifest
        .get("patchedDependencies")
        .and_then(|value| value.as_object());
    for patch in named.into_iter().flat_map(|named| named.values()) {
        // Bun skips a value that isn't text.
        let Some(patch) = patch.as_str() else {
            continue;
        };
        files.extend(
            javascript_local_dependency(workspace, tracked, path, &format!("file:{patch}"))
                .map_err(javascript_install_failure)?,
        );
    }
    Ok(files)
}

/// The workspace members of a pnpm project whose manifest is a `package.yaml` or
/// `package.json5`. Motor doesn't read these, so it doesn't know which local
/// dependencies they name.
pub(super) fn unread_members(
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> BTreeSet<PathBuf> {
    if javascript_manager(install.lockfile) != "pnpm" {
        return BTreeSet::new();
    }
    let members = match tracked.pnpm_workspaces.get(&install.directory) {
        Some(Ok(text)) => pnpm_workspaces(text),
        _ => return BTreeSet::new(),
    };
    tracked
        .paths
        .iter()
        .filter(|path| path.ends_with("package.yaml") || path.ends_with("package.json5"))
        .filter_map(|path| path.parent())
        .filter(|directory| is_workspace_member(&members, &install.directory, directory, false))
        .map(Path::to_path_buf)
        .collect()
}

/// The folders beside `node_modules` that npm installs into: a `file:` package
/// that is part of the project and needs another version than the project does.
/// The lockfile lists what goes there as `vendor/lib/node_modules/<name>`.
pub(super) fn npm_folders(
    workspace: &Path,
    tracked: &JavascriptTree,
    install: &JavascriptInstall,
) -> BTreeSet<PathBuf> {
    let mut folders = BTreeSet::new();
    if javascript_manager(install.lockfile) != "npm" {
        return folders;
    }
    for lockfile in ["package-lock.json", "npm-shrinkwrap.json"] {
        let lockfile = install.directory.join(lockfile);
        if !tracked.objects.contains_key(&lockfile) {
            continue;
        }
        let text = fs::read(workspace.join(&lockfile)).unwrap_or_default();
        let Ok(lock) = serde_json::from_slice::<serde_json::Value>(&text) else {
            continue;
        };
        let packages = lock
            .get("packages")
            .and_then(|packages| packages.as_object());
        for package in packages.into_iter().flat_map(|packages| packages.keys()) {
            let Some((folder, _)) = package.split_once("/node_modules/") else {
                continue;
            };
            let folder = install.directory.join(folder);
            // Only a folder of the checkout is in the list, in this spelling. One
            // inside node_modules never is.
            let is_folder = |object: &JavascriptObject| object.kind == "tree";
            if tracked.objects.get(&folder).is_some_and(is_folder) {
                folders.insert(folder);
            }
        }
    }
    folders
}

/// Whether the install of `outer`, a pnpm project, has also installed `inner`, a
/// project with a lockfile of its own in one of its members' folders. pnpm does
/// so for `sharedWorkspaceLockfile: false`, and an install in the member alone
/// would work on the whole workspace again, for which the runner hands over too
/// little.
pub(super) fn installed_with(
    workspace: &Path,
    tracked: &JavascriptTree,
    outer: &JavascriptInstall,
    inner: &JavascriptInstall,
) -> bool {
    let pnpm = |install: &JavascriptInstall| javascript_manager(install.lockfile) == "pnpm";
    if !pnpm(outer) || !pnpm(inner) {
        return false;
    }
    let Some(Ok(text)) = tracked.pnpm_workspaces.get(&outer.directory) else {
        return false;
    };
    let members = pnpm_workspaces(text);
    if !is_workspace_member(&members, &outer.directory, &inner.directory, false) {
        return false;
    }
    // A settings file that Motor can't read counts as naming every folder. Then
    // only what the install left behind shows a member.
    let certain = members.iter().all(|pattern| pattern != "**");
    certain || fs::symlink_metadata(workspace.join(&inner.directory).join("node_modules")).is_ok()
}

#[cfg(test)]
#[path = "javascript_inputs_tests.rs"]
mod tests;
