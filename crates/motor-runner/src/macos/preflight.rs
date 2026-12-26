use super::{fs::Dir, Control, Trees};
use crate::javascript::{is_workspace_member, package_workspaces};
use crate::storage::invalid;
use motor_protocol::GitDependency;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Component, Path, PathBuf},
};

// A Git source is only an identifier that Cargo rewrites to a local mirror.
// Accept the same schemes as the Linux runner, including an ssh username
// such as `git@`; a password must never reach the job.
fn git_source(source: &str) -> bool {
    crate::workspace::dependencies::valid_url(source)
}

/// Whether the disk that holds the staged inputs opens a folder under another
/// spelling of its name. Macs come with such a disk.
const DISK_IGNORES_CASE: bool = cfg!(target_os = "macos");

#[derive(Clone, Copy)]
enum Presence {
    Required,
    AllowMissing,
}

fn local(source: &str, base: &Path, roots: &[PathBuf]) -> io::Result<PathBuf> {
    local_directory(source, base, roots, Presence::Required)
}

fn local_directory(
    source: &str,
    base: &Path,
    roots: &[PathBuf],
    presence: Presence,
) -> io::Result<PathBuf> {
    if Path::new(source).is_absolute() || source.contains(['\\', '\0']) {
        return Err(invalid(format!(
            "absolute or invalid local dependency: {source}"
        )));
    }
    let resolved = lexical(source, base)
        .ok_or_else(|| invalid(format!("invalid local dependency: {source}")))?;
    if !roots.iter().any(|root| resolved.starts_with(root)) {
        return Err(invalid(format!("out-of-tree local dependency: {source}")));
    }
    if let Err(e) = Dir::open(&resolved, false) {
        // Cargo's workspace exclusions may name directories absent from the snapshot.
        if !matches!(presence, Presence::AllowMissing) || e.raw_os_error() != Some(libc::ENOENT) {
            return Err(invalid(format!("local dependency {source}: {e}")));
        }
        return Ok(resolved);
    }
    // Checked manifests are looked up by their exact path, so a folder that only
    // opens because the disk ignores case would escape the checks. Cargo compares
    // exclusions by their exact names, so for one another spelling does nothing.
    if matches!(presence, Presence::Required) && !spelled_as_on_disk(&resolved, roots)? {
        return Err(invalid(format!(
            "local dependency {source}: the folder is spelled differently on disk; use the same upper and lower case letters"
        )));
    }
    Ok(resolved)
}
/// Whether every folder on the way from its root to `path` is listed on the
/// disk under exactly the name `path` uses.
fn spelled_as_on_disk(path: &Path, roots: &[PathBuf]) -> io::Result<bool> {
    let Some(root) = roots.iter().find(|root| path.starts_with(root)) else {
        return Ok(false);
    };
    let mut folder = Dir::open(root, false)?;
    for name in path.strip_prefix(root).map_err(invalid)? {
        if !folder.names()?.iter().any(|exact| exact == name) {
            return Ok(false);
        }
        folder = folder.child(name, false)?;
    }
    Ok(true)
}
/// `source` relative to `base`, without looking at the disk.
fn lexical(source: &str, base: &Path) -> Option<PathBuf> {
    let mut resolved = base.to_path_buf();
    for c in Path::new(source).components() {
        match c {
            Component::Normal(n) => resolved.push(n),
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(resolved)
}
fn cargo(value: &toml::Value, base: &Path, roots: &[PathBuf]) -> io::Result<()> {
    if let Some(workspace) = value
        .get("package")
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str)
    {
        local(workspace, base, roots)?;
    }
    cargo_values(value, base, roots)
}
fn cargo_values(value: &toml::Value, base: &Path, roots: &[PathBuf]) -> io::Result<()> {
    if let Some(table) = value.as_table() {
        if let Some(workspace) = table.get("workspace").and_then(toml::Value::as_table) {
            for (key, presence) in [
                ("members", Presence::Required),
                ("default-members", Presence::Required),
                ("exclude", Presence::AllowMissing),
            ] {
                if let Some(paths) = workspace.get(key).and_then(toml::Value::as_array) {
                    for path in paths {
                        workspace_path(
                            path.as_str()
                                .ok_or_else(|| invalid("invalid cargo workspace member"))?,
                            base,
                            roots,
                            presence,
                        )?;
                    }
                }
            }
        }
        if let Some(path) = table.get("path").and_then(toml::Value::as_str) {
            // Target source files are allowed as well as dependency directories,
            // which can have a name like that, too.
            let is_folder = lexical(path, base).is_some_and(|path| Dir::open(&path, false).is_ok());
            let path_to_check = if path.ends_with(".rs") && !is_folder {
                Path::new(path)
                    .parent()
                    .unwrap_or(Path::new("."))
                    .to_str()
                    .unwrap_or("")
            } else {
                path
            };
            local(path_to_check, base, roots)?;
            if Path::new(path).is_absolute() {
                return Err(invalid(format!("absolute local dependency: {path}")));
            }
        }
        if let Some(source) = table.get("git").and_then(toml::Value::as_str) {
            if !git_source(source) {
                return Err(invalid(format!("unsupported dependency source: {source}")));
            }
        }
        if let Some(source) = table.get("registry").and_then(toml::Value::as_str) {
            if source != "crates-io" {
                return Err(invalid(format!("unsupported registry: {source}")));
            }
        }
        for child in table.values() {
            cargo_values(child, base, roots)?;
        }
    } else if let Some(array) = value.as_array() {
        for child in array {
            cargo_values(child, base, roots)?;
        }
    }
    Ok(())
}
fn lock(text: &str) -> io::Result<()> {
    let value: toml::Value = toml::from_str(text).map_err(invalid)?;
    for p in value
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(source) = p.get("source").and_then(toml::Value::as_str) {
            if matches!(
                source,
                "registry+https://github.com/rust-lang/crates.io-index"
                    | "sparse+https://index.crates.io/"
            ) {
                continue;
            }
            if source.strip_prefix("git+").is_some_and(git_source) {
                continue;
            }
            return Err(invalid(format!(
                "unsupported locked dependency source: {source}"
            )));
        }
    }
    Ok(())
}
/// Checks a package source. Returns the folder a local source names.
fn npm(source: &str, base: &Path, roots: &[PathBuf]) -> io::Result<Option<PathBuf>> {
    if let Some(relative) = source
        .strip_prefix("file:")
        .or_else(|| source.strip_prefix("link:"))
    {
        return local(relative, base, roots)
            .map(Some)
            .map_err(|e| invalid(format!("package source {source}: {e}")));
    }
    if let Some(relative) = source.strip_prefix("workspace:") {
        if matches!(relative, "*" | "^" | "~")
            || relative
                .bytes()
                .all(|c| c.is_ascii_digit() || b".^~*>=<| -".contains(&c))
        {
            return Ok(None);
        }
        return local(relative, base, roots).map(Some);
    }
    // An npm alias (`npm:<name>@<range>`) also parses as a URL with an `npm`
    // scheme, so it is checked as a registry range below, not as a URL.
    if let Some(url) = (!source.starts_with("npm:"))
        .then(|| url::Url::parse(source).ok())
        .flatten()
    {
        if url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && (matches!(
                url.host_str(),
                Some("registry.npmjs.org" | "registry.yarnpkg.com" | "codeload.github.com")
            ) || (url.host_str() == Some("github.com") && url.path().contains("/archive/")))
        {
            return Ok(None);
        }
        return Err(invalid(format!("unsupported package dependency: {source}")));
    }
    let range = source.strip_prefix("npm:").unwrap_or(source);
    if !range.is_empty()
        && range
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"@/._-*^~><=| +".contains(&c))
        && (!range.contains('/') || source.starts_with("npm:"))
        && !range.starts_with('.')
    {
        return Ok(None);
    }
    Err(invalid(format!("unsupported package dependency: {source}")))
}
/// Checks the sources a `package.json` names. Returns the folders of its local
/// dependencies.
fn package(value: &serde_json::Value, base: &Path, roots: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut locals = Vec::new();
    if let Some(workspaces) = value.get("workspaces") {
        let entries = workspaces
            .as_array()
            .or_else(|| {
                workspaces
                    .get("packages")
                    .and_then(serde_json::Value::as_array)
            })
            .ok_or_else(|| invalid("invalid package workspaces"))?;
        for entry in entries {
            workspace_path(
                entry
                    .as_str()
                    .ok_or_else(|| invalid("invalid package workspace member"))?,
                base,
                roots,
                Presence::Required,
            )?;
        }
    }
    for key in [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
        "overrides",
        "resolutions",
    ] {
        if let Some(deps) = value.get(key).and_then(serde_json::Value::as_object) {
            for (name, version) in deps {
                npm_values(version, base, roots, &mut locals)
                    .map_err(|e| invalid(format!("package {name}: {e}")))?;
            }
        }
    }
    // Bun reads catalogs beside or inside `workspaces`.
    for holder in [Some(value), value.get("workspaces")].into_iter().flatten() {
        for key in ["catalog", "catalogs"] {
            if let Some(catalog) = holder.get(key) {
                npm_values(catalog, base, roots, &mut locals)
                    .map_err(|e| invalid(format!("package {key}: {e}")))?;
            }
        }
    }
    Ok(locals)
}
/// `catalog:` and `catalog:<name>` point to a version in the project's own
/// catalogs, which `package` checks where they are defined.
fn catalog_reference(source: &str) -> bool {
    source.strip_prefix("catalog:").is_some_and(|name| {
        name.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"@/._-".contains(&c))
    })
}
fn workspace_path(
    source: &str,
    base: &Path,
    roots: &[PathBuf],
    presence: Presence,
) -> io::Result<()> {
    let pattern = source.strip_prefix('!').unwrap_or(source);
    let path = if let Some(index) = pattern.find(['*', '?', '[', '{']) {
        let (prefix, suffix) = pattern.split_at(index);
        if suffix.split('/').any(|p| p == "..") {
            return Err(invalid(format!("out-of-tree workspace pattern: {source}")));
        }
        prefix.rsplit_once('/').map_or(
            ".",
            |(parent, _)| if parent.is_empty() { "/" } else { parent },
        )
    } else {
        pattern
    };
    local_directory(path, base, roots, presence)
        .map_err(|e| invalid(format!("workspace {source}: {e}")))?;
    Ok(())
}
fn npm_values(
    value: &serde_json::Value,
    base: &Path,
    roots: &[PathBuf],
    locals: &mut Vec<PathBuf>,
) -> io::Result<()> {
    match value {
        serde_json::Value::String(s) if catalog_reference(s) => Ok(()),
        serde_json::Value::String(s) => {
            locals.extend(npm(s, base, roots)?);
            Ok(())
        }
        serde_json::Value::Object(o) => {
            for v in o.values() {
                npm_values(v, base, roots, locals)?;
            }
            Ok(())
        }
        _ => Err(invalid("invalid dependency specification")),
    }
}
// Bun's text lock is JSON with comments and trailing commas, not arbitrary JS.
fn bun_json(text: &str) -> io::Result<serde_json::Value> {
    let mut bytes = text.as_bytes().to_vec();
    let mut i = 0;
    let mut quoted = false;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            quoted = !quoted;
            i += 1;
            continue;
        }
        if quoted && bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if !quoted && bytes.get(i..i + 2) == Some(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                bytes[i] = b' ';
                i += 1;
            }
            continue;
        }
        if !quoted && bytes.get(i..i + 2) == Some(b"/*") {
            bytes[i] = b' ';
            bytes[i + 1] = b' ';
            i += 2;
            while i + 1 < bytes.len() && &bytes[i..i + 2] != b"*/" {
                bytes[i] = b' ';
                i += 1;
            }
            if i + 1 >= bytes.len() {
                return Err(invalid("unterminated bun lock comment"));
            }
            bytes[i] = b' ';
            bytes[i + 1] = b' ';
            i += 2;
            continue;
        }
        i += 1;
    }
    quoted = false;
    i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            quoted = !quoted;
        } else if quoted && bytes[i] == b'\\' {
            i += 2;
            continue;
        } else if !quoted && bytes[i] == b',' {
            let next = bytes[i + 1..].iter().find(|c| !c.is_ascii_whitespace());
            if matches!(next, Some(b']' | b'}')) {
                bytes[i] = b' ';
            }
        }
        i += 1;
    }
    serde_json::from_slice(&bytes).map_err(invalid)
}
/// Checks the sources in a `bun.lock`. Returns the folders of the workspace
/// members and local packages it names.
fn bun(value: &serde_json::Value, base: &Path, roots: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut locals = Vec::new();
    if let Some(workspaces) = value
        .get("workspaces")
        .and_then(serde_json::Value::as_object)
    {
        for (path, workspace) in workspaces {
            let base = if path.is_empty() {
                base.to_path_buf()
            } else {
                local(path, base, roots)?
            };
            locals.extend(package(workspace, &base, roots)?);
            locals.push(base);
        }
    }
    if let Some(packages) = value.get("packages").and_then(serde_json::Value::as_object) {
        for (name, tuple) in packages {
            let tuple = tuple
                .as_array()
                .ok_or_else(|| invalid(format!("invalid bun lock package: {name}")))?;
            let spec = tuple
                .first()
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| invalid(format!("invalid bun lock package: {name}")))?;
            let source = spec
                .strip_prefix('@')
                .unwrap_or(spec)
                .split_once('@')
                .map_or(spec, |(_, version)| version);
            locals.extend(
                npm(source, base, roots)
                    .map_err(|e| invalid(format!("locked package {name}: {e}")))?,
            );
            for metadata in tuple.iter().filter(|v| v.is_object()) {
                locals.extend(package(metadata, base, roots)?);
            }
            if let Some(resolved) = tuple
                .get(1)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            {
                locals.extend(npm(resolved, base, roots)?);
            }
        }
    }
    Ok(locals)
}
/// The patch files an installation root's `package.json` and `bun.lock` name in
/// `patchedDependencies`, as plain paths below that root. Any other path is left
/// out. The names are caller input, so only patch files qualify: anything else
/// could place a file Bun reads as settings, such as `.env` or `yarn.lock`, in
/// the folder where the host runs it. Unreadable files are left to `validate`.
pub(super) fn patch_files(root: &Dir) -> BTreeSet<PathBuf> {
    let manifest = root
        .text("package.json".as_ref())
        .and_then(|text| serde_json::from_str(&text).map_err(invalid));
    let lock = root
        .text("bun.lock".as_ref())
        .and_then(|text| bun_json(&text));
    [manifest, lock]
        .into_iter()
        .flatten()
        .flat_map(|value: serde_json::Value| {
            value
                .get("patchedDependencies")
                .and_then(serde_json::Value::as_object)
                .into_iter()
                .flat_map(serde_json::Map::values)
                .filter_map(|path| patch_path(path.as_str()?))
                .collect::<Vec<_>>()
        })
        .collect()
}
fn patch_path(text: &str) -> Option<PathBuf> {
    if text.contains('\0') || !(text.ends_with(".patch") || text.ends_with(".diff")) {
        return None;
    }
    let mut path = PathBuf::new();
    for part in Path::new(text).components() {
        match part {
            Component::CurDir => {}
            Component::Normal(name) if !name.to_str().is_some_and(super::fs::excluded_input) => {
                path.push(name)
            }
            _ => return None,
        }
    }
    (path.components().count() <= super::fs::MAX_TREE_DEPTH).then_some(path)
}
pub(super) const MAX_NESTED_CARGO_FETCHES: usize = 16;

#[derive(Default)]
pub(super) struct Validated {
    pub(super) routes: BTreeMap<String, PathBuf>,
    pub(super) nested_cargo: Vec<PathBuf>,
    /// Nested Cargo projects left out because a manifest they need can't be
    /// parsed.
    pub(super) nested_unreadable: Vec<PathBuf>,
    pub(super) nested_limit_reached: bool,
}

/// The manifests in the staged inputs, by folder. One that doesn't parse, such
/// as a template with placeholders, matters only when the build reads it.
#[derive(Default)]
struct Manifests {
    cargo: BTreeMap<PathBuf, Result<toml::Value, String>>,
    package: BTreeMap<PathBuf, Result<serde_json::Value, String>>,
}

fn parse<T, E: std::fmt::Display>(
    text: io::Result<String>,
    parse: impl FnOnce(&str) -> Result<T, E>,
) -> io::Result<Result<T, String>> {
    match text {
        Ok(text) => Ok(parse(&text).map_err(|error| error.to_string())),
        // The file is not UTF-8.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(Err(error.to_string())),
        Err(error) => Err(error),
    }
}

/// The folders whose manifests Cargo can read because of this one: every path
/// it names, the members of the workspace it declares, and the enclosing
/// workspace it can inherit from.
fn cargo_neighbours(
    value: &toml::Value,
    base: &Path,
    roots: &[PathBuf],
    manifests: &Manifests,
) -> Vec<PathBuf> {
    fn paths(value: &toml::Value, base: &Path, found: &mut Vec<PathBuf>) {
        if let Some(table) = value.as_table() {
            if let Some(path) = table.get("path").and_then(toml::Value::as_str) {
                found.extend(lexical(path, base));
            }
            for child in table.values() {
                paths(child, base, found);
            }
        } else if let Some(array) = value.as_array() {
            for child in array {
                paths(child, base, found);
            }
        }
    }
    let mut found = Vec::new();
    paths(value, base, &mut found);
    found.extend(
        value
            .get("package")
            .and_then(|package| package.get("workspace"))
            .and_then(toml::Value::as_str)
            .and_then(|path| lexical(path, base)),
    );
    let Some(workspace) = value.get("workspace") else {
        for directory in base.ancestors().skip(1) {
            if !roots.iter().any(|root| directory.starts_with(root)) {
                break;
            }
            if let Some(manifest) = manifests.cargo.get(directory) {
                // Cargo looks no further than the first workspace, and stops
                // at a manifest it can't parse.
                if !matches!(manifest, Ok(manifest) if manifest.get("workspace").is_none()) {
                    found.push(directory.to_path_buf());
                    break;
                }
            }
        }
        return found;
    };
    let list = |key: &str| {
        workspace
            .get(key)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
    };
    let members: Vec<_> = list("members").chain(list("default-members")).collect();
    // To Cargo a leading `!` is part of the name, not an exclusion.
    let patterns: Vec<_> = members
        .iter()
        .map(|member| match member.strip_prefix('!') {
            Some(rest) => [format!("?{rest}")],
            None => [(*member).to_owned()],
        })
        .collect();
    let below = |directory: &Path, path: &str| {
        lexical(path, base).is_some_and(|path| directory.starts_with(path))
    };
    for directory in manifests.cargo.keys() {
        // `exclude` applies to what a pattern matched, not to a named member. It
        // is compared with the member as the pattern spells it, so it can't be
        // relied on when that isn't the spelling on the disk.
        let excluded = !members.iter().any(|member| below(directory, member))
            && list("exclude").any(|path| below(directory, path));
        if patterns.iter().any(|pattern| {
            is_workspace_member(pattern, base, directory, DISK_IGNORES_CASE)
                && !(excluded && is_workspace_member(pattern, base, directory, false))
        }) {
            found.push(directory.clone());
        }
    }
    found
}

/// Checks every manifest Cargo can read for the project in `start`. Returns the
/// path and error of one that doesn't parse.
fn check_cargo(
    start: &Path,
    roots: &[PathBuf],
    manifests: &Manifests,
    control: &Control,
) -> io::Result<Option<String>> {
    let mut pending = vec![start.to_path_buf()];
    let mut visited = BTreeSet::new();
    let mut unreadable = None;
    while let Some(directory) = pending.pop() {
        control.check()?;
        if !visited.insert(directory.clone()) {
            continue;
        }
        match manifests.cargo.get(&directory) {
            None => {}
            Some(Ok(value)) => {
                cargo(value, &directory, roots)?;
                pending.extend(cargo_neighbours(value, &directory, roots, manifests));
            }
            Some(Err(error)) => {
                unreadable = Some(format!(
                    "{}: {error}",
                    directory.join("Cargo.toml").display()
                ));
            }
        }
    }
    Ok(unreadable)
}

/// Checks the lockfile and every manifest Bun can read for an install in
/// `root`, the only folder of a checkout where the host runs it. It runs Bun
/// only beside a `package.json`; without one, no lockfile is read either.
fn check_javascript(
    root: &Path,
    roots: &[PathBuf],
    manifests: &Manifests,
    control: &Control,
) -> io::Result<()> {
    let folder = Dir::open(root, false)?;
    if !folder.contains("package.json".as_ref())? {
        return Ok(());
    }
    if folder.contains("bun.lockb".as_ref())? {
        return Err(invalid(format!(
            "unsupported binary Bun lockfile: {}; convert it with `bun install --save-text-lockfile` and commit bun.lock",
            root.join("bun.lockb").display()
        )));
    }
    let mut pending = vec![root.to_path_buf()];
    if folder.contains("bun.lock".as_ref())? {
        pending.extend(bun(
            &bun_json(&folder.text("bun.lock".as_ref())?)?,
            root,
            roots,
        )?);
    }
    if let Some(Ok(manifest)) = manifests.package.get(root) {
        let patterns = package_workspaces(manifest);
        pending.extend(
            manifests
                .package
                .keys()
                .filter(|directory| {
                    is_workspace_member(&patterns, root, directory, DISK_IGNORES_CASE)
                })
                .cloned(),
        );
    }
    let mut visited = BTreeSet::new();
    while let Some(directory) = pending.pop() {
        control.check()?;
        if !visited.insert(directory.clone()) {
            continue;
        }
        match manifests.package.get(&directory) {
            None => {}
            Some(Ok(value)) => pending.extend(package(value, &directory, roots)?),
            Some(Err(error)) => {
                return Err(invalid(format!(
                    "{}: {error}",
                    directory.join("package.json").display()
                )))
            }
        }
    }
    Ok(())
}

/// Checks what Cargo and Bun will read on the host before either runs: the
/// manifests of the projects they prepare, and every Cargo.lock.
pub(super) fn validate(
    roots: &[PathBuf],
    deps: &[GitDependency],
    trees: &Trees,
    control: &Control,
) -> io::Result<Validated> {
    struct Walk<'a> {
        deps: &'a [GitDependency],
        trees: &'a Trees,
        control: &'a Control,
        manifests: Manifests,
        routes: BTreeMap<String, PathBuf>,
        /// Folders with their own Cargo.lock that no workspace encloses.
        nested: Vec<PathBuf>,
    }
    fn walk(
        dir: &Dir,
        base: &Path,
        found: &mut Walk<'_>,
        enclosing_workspace: bool,
    ) -> io::Result<()> {
        // Read the manifest before the subfolders, so they know whether an
        // enclosing workspace already owns them.
        let manifest_name = std::ffi::OsStr::new("Cargo.toml");
        let has_manifest = dir.contains(manifest_name)?;
        let mut declares_workspace = false;
        if has_manifest {
            let manifest = parse(dir.text(manifest_name), |text| {
                toml::from_str::<toml::Value>(text)
            })?;
            declares_workspace = manifest
                .as_ref()
                .is_ok_and(|manifest| manifest.get("workspace").is_some());
            found.manifests.cargo.insert(base.to_path_buf(), manifest);
        }
        let mut cargo_lock = false;
        // The prep copy already drops target/ and .git/ and bounds tree depth.
        for name in dir.names()? {
            found.control.check()?;
            let path = base.join(&name);
            if dir.kind(&name)? == libc::S_IFDIR {
                walk(
                    &dir.child(&name, false)?,
                    &path,
                    found,
                    enclosing_workspace || declares_workspace,
                )?;
                continue;
            }
            match name.to_str() {
                Some("Cargo.lock") => {
                    let text = dir.text(&name)?;
                    lock(&text)?;
                    let control = found.control;
                    let (routes, missing) = found.trees.dependency_fetch_routes_checked(
                        found.deps,
                        &text,
                        Some(&|| control.check()),
                    )?;
                    if !missing.is_empty() {
                        return Err(invalid(missing.join("; ")));
                    }
                    found.routes.extend(routes);
                    cargo_lock = true;
                }
                Some("package.json") => {
                    let manifest = parse(dir.text(&name), |text| {
                        serde_json::from_str::<serde_json::Value>(text)
                    })?;
                    found.manifests.package.insert(base.to_path_buf(), manifest);
                }
                _ => {}
            }
        }
        // A lockfile marks a separate workspace only when Cargo would treat
        // the folder as its own root: it declares `[workspace]`, or no
        // enclosing manifest does. A package inside an enclosing workspace
        // (such as a vendored crate wired in through `[patch]`) can carry
        // its upstream lockfile, which Cargo ignores there and which can't be
        // fetched on its own.
        let own_root = declares_workspace || !enclosing_workspace;
        if has_manifest && cargo_lock && own_root {
            found.nested.push(base.to_path_buf());
        }
        Ok(())
    }
    let mut found = Walk {
        deps,
        trees,
        control,
        manifests: Manifests::default(),
        routes: BTreeMap::new(),
        nested: Vec::new(),
    };
    for root in roots {
        walk(&Dir::open(root, false)?, root, &mut found, false)?;
    }
    let mut validated = Validated {
        routes: found.routes,
        ..Validated::default()
    };
    for root in roots {
        if let Some(error) = check_cargo(root, roots, &found.manifests, control)? {
            return Err(invalid(error));
        }
        check_javascript(root, roots, &found.manifests, control)?;
    }
    for folder in found.nested {
        if roots.contains(&folder) {
            continue;
        }
        if validated.nested_cargo.len() == MAX_NESTED_CARGO_FETCHES {
            validated.nested_limit_reached = true;
            break;
        }
        // Cargo must not read what couldn't be checked, so a project with a
        // manifest that doesn't parse isn't fetched.
        if check_cargo(&folder, roots, &found.manifests, control)?.is_some() {
            validated.nested_unreadable.push(folder);
        } else {
            validated.nested_cargo.push(folder);
        }
    }
    Ok(validated)
}

pub(super) fn validate_links(root: &Path, roots: &[PathBuf], control: &Control) -> io::Result<()> {
    fn walk(
        dir: &Dir,
        base: &Path,
        roots: &[PathBuf],
        control: &Control,
        depth: usize,
    ) -> io::Result<()> {
        if depth >= super::fs::MAX_TREE_DEPTH {
            return Err(invalid("node_modules tree depth limit exceeded"));
        }
        for name in dir.names()? {
            control.check()?;
            let path = base.join(&name);
            match dir.kind(&name)? {
                libc::S_IFDIR => walk(&dir.child(&name, false)?, &path, roots, control, depth + 1)?,
                libc::S_IFLNK => {
                    let target = dir.link(&name)?;
                    let text = target.to_str().ok_or_else(|| {
                        invalid(format!("non-UTF8 node_modules link: {}", path.display()))
                    })?;
                    resolve_link(lexical_link(text, base, roots, &path)?, roots, &path)?;
                }
                libc::S_IFREG => {}
                _ => {
                    return Err(invalid(format!(
                        "special node_modules file: {}",
                        path.display()
                    )))
                }
            }
        }
        Ok(())
    }
    for installation in installations(root, control)? {
        walk(
            &Dir::open(&installation, false)?,
            &installation,
            roots,
            control,
            0,
        )?;
    }
    Ok(())
}
pub(super) fn installations(root: &Path, control: &Control) -> io::Result<Vec<PathBuf>> {
    fn walk(
        dir: &Dir,
        base: &Path,
        found: &mut Vec<PathBuf>,
        control: &Control,
        depth: usize,
    ) -> io::Result<()> {
        if depth >= super::fs::MAX_TREE_DEPTH {
            return Err(invalid("installation tree depth limit exceeded"));
        }
        for name in dir.names()? {
            control.check()?;
            let path = base.join(&name);
            if name == "node_modules" {
                dir.child(&name, false).map_err(|e| {
                    invalid(format!("node_modules directory {}: {e}", path.display()))
                })?;
                found.push(path);
            } else if dir.kind(&name)? == libc::S_IFDIR {
                walk(&dir.child(&name, false)?, &path, found, control, depth + 1)?;
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    walk(&Dir::open(root, false)?, root, &mut found, control, 0)?;
    Ok(found)
}
fn lexical_link(text: &str, base: &Path, roots: &[PathBuf], link: &Path) -> io::Result<PathBuf> {
    if Path::new(text).is_absolute() {
        return Err(invalid(format!(
            "absolute node_modules link: {} -> {text}",
            link.display()
        )));
    }
    let mut target = base.to_path_buf();
    for part in Path::new(text).components() {
        match part {
            Component::Normal(n) => target.push(n),
            Component::ParentDir => {
                target.pop();
            }
            Component::CurDir => {}
            _ => return Err(invalid("invalid node_modules link")),
        }
    }
    if !roots.iter().any(|root| target.starts_with(root)) {
        return Err(invalid(format!(
            "escaping node_modules link: {} -> {text}",
            link.display()
        )));
    }
    Ok(target)
}

fn resolve_link(mut target: PathBuf, roots: &[PathBuf], link: &Path) -> io::Result<()> {
    // Inspect every hop, including symlinks in ancestors, without asking the kernel to follow one.
    'chain: for _ in 0..40 {
        let components: Vec<_> = target
            .components()
            .filter_map(|c| {
                if let Component::Normal(n) = c {
                    Some(n.to_os_string())
                } else {
                    None
                }
            })
            .collect();
        let mut dir = Dir::open(Path::new("/"), false)?;
        let mut prefix = PathBuf::from("/");
        for (index, name) in components.iter().enumerate() {
            let kind = dir
                .kind(name)
                .map_err(|e| invalid(format!("node_modules link {}: {e}", link.display())))?;
            if kind == libc::S_IFLNK {
                let text = dir.link(name)?;
                target = lexical_link(
                    text.to_str()
                        .ok_or_else(|| invalid("non-UTF8 node_modules link"))?,
                    &prefix,
                    roots,
                    link,
                )?;
                for remaining in &components[index + 1..] {
                    target.push(remaining);
                }
                continue 'chain;
            }
            prefix.push(name);
            if index + 1 < components.len() {
                dir = dir
                    .child(name, false)
                    .map_err(|e| invalid(format!("node_modules link {}: {e}", link.display())))?;
            }
        }
        return Ok(());
    }
    Err(invalid(format!(
        "cyclic node_modules link: {}",
        link.display()
    )))
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    #[test]
    fn deep_node_modules_are_refused_before_unbounded_walk() {
        let scratch = crate::test_helpers::CanonicalScratchDir::new("deep-module-validation");
        let root = scratch.join("tree");
        let modules = root.join("node_modules");
        let mut dir = Dir::open(&modules, true).unwrap();
        for _ in 0..(super::super::fs::MAX_TREE_DEPTH + 16) {
            dir = dir.child("d".as_ref(), true).unwrap();
        }
        drop(dir);
        let control = super::super::Control {
            cancel: super::super::Cancellation::default(),
            deadline: std::time::Instant::now() + super::super::PREP_TIMEOUT,
        };
        assert!(validate_links(&root, std::slice::from_ref(&root), &control)
            .unwrap_err()
            .to_string()
            .contains("depth limit"));
    }
    #[test]
    fn unterminated_bun_block_comments_are_refusals_not_panics() {
        for text in ["/*", "{} /*", "/*x", "{\"packages\":{}} /*"] {
            let result = std::panic::catch_unwind(|| bun_json(text));
            let error = result
                .expect("untrusted lockfile must not panic")
                .unwrap_err();
            assert!(error.to_string().contains("unterminated"), "{error}");
        }
        assert!(bun_json("{} /* closed */").is_ok());
    }
    #[test]
    fn package_workspace_string_cannot_leave_validated_prep_roots() {
        let scratch = crate::test_helpers::CanonicalScratchDir::new("package-workspace-preflight");
        let root = scratch.join("tree");
        std::fs::create_dir(&root).unwrap();
        for workspace in ["/outside", "../../outside", "../outside"] {
            let value: toml::Value = toml::from_str(&format!(
                "[package]\nname='test'\nworkspace={workspace:?}\n"
            ))
            .unwrap();
            let error = cargo(&value, &root, std::slice::from_ref(&root))
                .unwrap_err()
                .to_string();
            assert!(error.contains(workspace), "{error}");
        }
        let value: toml::Value = toml::from_str("[package]\nname='test'\nworkspace='.'\n").unwrap();
        cargo(&value, &root, std::slice::from_ref(&root)).unwrap();
        let metadata:toml::Value=toml::from_str("[package]\nname='test'\n[package.metadata]\nworkspace='/not-a-cargo-workspace-pointer'\n").unwrap();
        cargo(&metadata, &root, std::slice::from_ref(&root)).unwrap();
    }

    #[test]
    fn folders_are_found_only_under_their_spelling_on_the_disk() {
        let scratch = crate::test_helpers::CanonicalScratchDir::new("folder-spelling");
        let root = scratch.join("checkout");
        std::fs::create_dir_all(root.join("nested/dep.rs")).unwrap();
        let roots = std::slice::from_ref(&root);
        for (path, expected) in [
            ("", true),
            ("nested", true),
            ("nested/dep.rs", true),
            ("NESTED/dep.rs", false),
            ("nested/DEP.rs", false),
        ] {
            assert_eq!(
                spelled_as_on_disk(&root.join(path), roots).unwrap(),
                expected,
                "{path}"
            );
        }
        // A folder named like a source file is checked as a folder.
        let manifest =
            toml::from_str("[dependencies]\ndep = { path = 'nested/dep.rs' }\n").unwrap();
        cargo(&manifest, &root, roots).unwrap();
    }

    #[test]
    fn nested_cargo_workspace_can_exclude_an_absent_directory() {
        let scratch = crate::test_helpers::CanonicalScratchDir::new("cargo-workspace-exclude");
        let root = scratch.join("checkout");
        let base = root.join("isolated/shared");
        std::fs::create_dir_all(base.join("dependency")).unwrap();
        let manifest = toml::from_str(
            "[package]\nname = 'shared'\nversion = '0.1.0'\n\
             [dependencies]\ndependency = { path = 'dependency' }\n\
             [workspace]\nexclude = ['handoff']\n",
        )
        .unwrap();
        cargo(&manifest, &base, std::slice::from_ref(&root)).unwrap();
    }

    #[test]
    fn missing_workspace_members_still_fail_preflight() {
        let scratch = crate::test_helpers::CanonicalScratchDir::new("missing-workspace-member");
        let roots = &[scratch.to_path_buf()];
        for key in ["members", "default-members"] {
            let manifest = toml::from_str(&format!("[workspace]\n{key} = ['missing']\n")).unwrap();
            let error = cargo(&manifest, scratch.as_ref(), roots).unwrap_err();
            assert!(error.to_string().contains("workspace missing:"), "{error}");
        }
        let manifest = serde_json::json!({"workspaces": ["missing"]});
        let error = package(&manifest, scratch.as_ref(), roots).unwrap_err();
        assert!(error.to_string().contains("workspace missing:"), "{error}");
    }

    #[test]
    fn cargo_workspace_exclusions_still_refuse_unsafe_paths() {
        let scratch = crate::test_helpers::CanonicalScratchDir::new("unsafe-workspace-exclude");
        let roots = &[scratch.to_path_buf()];
        std::os::unix::fs::symlink("missing", scratch.join("link")).unwrap();
        for exclusion in ["/outside", "../outside", "link"] {
            let manifest =
                toml::from_str(&format!("[workspace]\nexclude = [{exclusion:?}]\n")).unwrap();
            let error = cargo(&manifest, scratch.as_ref(), roots).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("workspace {exclusion}:")),
                "{error}"
            );
        }
    }
}

#[cfg(test)]
mod npm_source_tests {
    use super::npm;
    use std::path::Path;

    #[test]
    fn npm_aliases_are_registry_ranges_and_other_schemes_are_refused() {
        let base = Path::new("/Users/motor/main");
        for accepted in [
            "npm:string-width@^4.2.0",
            "npm:@scope/name@1.2.3",
            "^4.2.0",
            "https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz",
        ] {
            npm(accepted, base, &[]).unwrap_or_else(|e| panic!("{accepted}: {e}"));
        }
        for refused in [
            "npm:../outside",
            "ssh://host/repo.git",
            "http://registry.npmjs.org/x.tgz",
        ] {
            assert!(npm(refused, base, &[]).is_err(), "{refused} accepted");
        }
    }
}
