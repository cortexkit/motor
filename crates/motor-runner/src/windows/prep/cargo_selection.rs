use super::{registry_lock::*, *};

pub(crate) struct Lock {
    pub manifest: String,
    #[cfg(any(windows, test))]
    pub packages: Vec<RegistryPackage>,
}

pub(super) struct Selection {
    pub strict: Vec<Lock>,
    pub optional: Vec<Lock>,
}

struct SnapshotFiles<'a> {
    plan: &'a Plan,
    job_root: &'a Path,
    roots: &'a [PathBuf],
    members: BTreeSet<PathBuf>,
    regular: BTreeSet<PathBuf>,
}

pub(super) fn select(
    plan: &Plan,
    roots: &[PathBuf],
    members: &BTreeSet<String>,
    regular: &BTreeSet<String>,
    networked_fetch: bool,
) -> io::Result<Selection> {
    select_with_warning(
        plan,
        roots,
        members,
        regular,
        networked_fetch,
        |path, error| warn_skipped(&plan.staging, path, error),
    )
}

fn select_with_warning(
    plan: &Plan,
    roots: &[PathBuf],
    members: &BTreeSet<String>,
    regular: &BTreeSet<String>,
    networked_fetch: bool,
    mut skip: impl FnMut(&Path, io::Error),
) -> io::Result<Selection> {
    let root = plan.staging.join(mapped(&plan.workspace)?);
    let cwd = plan.staging.join(mapped(
        plan.caller_cwd.as_deref().unwrap_or(&plan.workspace),
    )?);
    if !cwd.starts_with(&root) {
        return Err(invalid("cwd outside Cargo checkout"));
    }
    let absolute = |names: &BTreeSet<String>| {
        names
            .iter()
            .map(|name| {
                setup_control::check()?;
                Ok(plan.staging.join(name))
            })
            .collect::<io::Result<_>>()
    };
    let files = SnapshotFiles {
        plan,
        job_root: &root,
        roots,
        members: absolute(members)?,
        regular: absolute(regular)?,
    };
    let (strict, strict_roots) =
        super::super::prep_error::step("validate manifests", &plan.staging, || {
            if !networked_fetch {
                validate_configs(&root, &cwd)?;
            }
            let mut strict_roots = vec![root.clone()];
            for dir in checkout_ancestors(&root, &cwd) {
                if let Some(manifest) = files.manifest(dir)? {
                    let workspace = files.workspace_root(dir, &manifest)?;
                    // A sibling may supply a path dependency, but is never a job root.
                    if workspace != root && workspace.starts_with(&root) {
                        strict_roots.push(workspace);
                    }
                    break;
                }
            }
            let mut strict = Vec::new();
            for dir in &strict_roots {
                if !networked_fetch {
                    validate_configs(&root, dir)?;
                }
                files.validate_workspace(dir, networked_fetch)?;
                if let Some(lock) = files.lock(dir, !networked_fetch)? {
                    strict.push(lock);
                }
            }
            Ok((strict, strict_roots))
        })?;

    let mut optional = Vec::new();
    for name in members {
        setup_control::check()?;
        let Some(dir) = name.strip_suffix("/Cargo.lock") else {
            continue;
        };
        let dir = plan.staging.join(dir);
        if !dir.starts_with(&root)
            || strict_roots.contains(&dir)
            || !files.members.contains(&dir.join("Cargo.toml"))
        {
            continue;
        }
        let candidate = (|| {
            if !networked_fetch {
                validate_configs(&root, &dir)?;
            }
            files.validate_workspace(&dir, true)?;
            let manifest = files
                .manifest(&dir)?
                .ok_or_else(|| invalid("nested Cargo.toml is missing"))?;
            if !files.workspace_root(&dir, &manifest)?.starts_with(&root) {
                return Err(invalid(
                    "nested Cargo workspace resolves to a sibling checkout",
                ));
            }
            files
                .lock(&dir, true)?
                .ok_or_else(|| invalid("nested Cargo.lock is missing"))
        })();
        setup_control::check()?;
        match candidate {
            Ok(lock) => optional.push(lock),
            Err(error) if setup_control::is_stopped(&error) => return Err(error),
            Err(error) => skip(&plan.staging.join(name), error),
        }
    }
    for name in ["cargo-home", "home", "fetch-temp"] {
        let path = plan.staging.join(name);
        fs::create_dir_all(&path)
            .map_err(|error| error_at_path("create preparation directory", &path, error))?;
    }
    Ok(Selection { strict, optional })
}

pub(in crate::windows) fn warn_skipped(staging: &Path, lockfile: &Path, error: io::Error) {
    #[cfg(unix)]
    eprintln!(
        "{}",
        super::super::prep_error::nested_warning(
            staging,
            lockfile.parent().unwrap_or(lockfile),
            "skip nested Cargo workspace",
            error,
        )
    );
    #[cfg(windows)]
    tracing::warn!(workspace = %lockfile.parent().and_then(|path| path.strip_prefix(staging).ok()).unwrap_or(lockfile).display(),
        reason = %super::super::prep_error::diagnostic_reason(staging, &error),
        "skipping nested Cargo workspace");
}

impl SnapshotFiles<'_> {
    fn manifest(&self, dir: &Path) -> io::Result<Option<toml::Value>> {
        setup_control::check()?;
        let path = dir.join("Cargo.toml");
        if !self.members.contains(&path) {
            return Ok(None);
        }
        if !self.regular.contains(&path) {
            return Err(invalid(format!(
                "manifest is not a tracked regular file: {}",
                path.display()
            )));
        }
        toml::from_str(&fs::read_to_string(&path)?)
            .map(Some)
            .map_err(|error| invalid(format!("{}: {error}", path.display())))
    }

    fn lock(&self, dir: &Path, require_packages: bool) -> io::Result<Option<Lock>> {
        let path = dir.join("Cargo.lock");
        // Check the physical name even if the spelling in the snapshot differs.
        // On Windows a case alias might resolve to a file outside the tracked set.
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && self.regular.contains(&path) => {}
            Ok(_) if dir == self.job_root => {
                return Err(invalid("root Cargo.lock is not a tracked regular file"));
            }
            Ok(_) => return Err(invalid("Cargo.lock is not a tracked regular file")),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound && !self.members.contains(&path) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        }
        let manifest = dir.join("Cargo.toml");
        if !self.regular.contains(&manifest) {
            return Err(invalid("Cargo.lock has no tracked regular Cargo.toml"));
        }
        let contents = fs::read_to_string(path)?;
        validate_lock(&contents, &self.plan.routes)?;
        let value: toml::Value = toml::from_str(&contents).map_err(invalid)?;
        if require_packages
            && value
                .get("package")
                .and_then(toml::Value::as_array)
                .is_none()
        {
            return Err(invalid("Cargo.lock has no package entries"));
        }
        let packages = locked_registry_packages(&contents)?;
        #[cfg(not(any(windows, test)))]
        drop(packages);
        Ok(Some(Lock {
            manifest: manifest
                .strip_prefix(&self.plan.staging)
                .map_err(invalid)?
                .to_str()
                .ok_or_else(|| invalid("manifest path is not UTF-8"))?
                .replace('\\', "/"),
            #[cfg(any(windows, test))]
            packages,
        }))
    }

    fn workspace_root(&self, dir: &Path, manifest: &toml::Value) -> io::Result<PathBuf> {
        if manifest.get("workspace").is_some() {
            return Ok(dir.into());
        }
        if let Some(path) = manifest
            .get("package")
            .and_then(|v| v.get("workspace"))
            .and_then(toml::Value::as_str)
        {
            let workspace = super::super::local_path::resolve(dir, self.roots, path)?;
            if !self.regular.contains(&workspace.join("Cargo.toml")) {
                return Err(invalid("package workspace has no tracked Cargo.toml"));
            }
            return Ok(workspace);
        }
        let root = self
            .roots
            .iter()
            .find(|root| dir.starts_with(root))
            .ok_or_else(|| invalid("manifest is outside the tracked checkouts"))?;
        for candidate in checkout_ancestors(root, dir).skip(1) {
            if let Some(workspace) = self
                .manifest(candidate)?
                .and_then(|v| workspace_table(&v).cloned())
            {
                let exclude = patterns(&workspace, "exclude")?;
                if !excluded(&exclude, dir.strip_prefix(candidate).unwrap()) {
                    return Ok(candidate.into());
                }
            }
        }
        Ok(dir.into())
    }

    fn validate_workspace(&self, root: &Path, validate_git: bool) -> io::Result<()> {
        let routes = validate_git.then_some(&self.plan.routes);
        let mut pending = vec![root.to_path_buf()];
        if let Some(workspace) = self
            .manifest(root)?
            .and_then(|v| workspace_table(&v).cloned())
        {
            let include = patterns(&workspace, "members")?;
            let exclude = patterns(&workspace, "exclude")?;
            for path in self.regular.iter().filter(|_| !include.is_empty()) {
                setup_control::check()?;
                if path.file_name().is_none_or(|name| name != "Cargo.toml") {
                    continue;
                }
                let dir = path.parent().unwrap();
                let Ok(relative) = dir.strip_prefix(root) else {
                    continue;
                };
                if matches_pattern(&include, relative) && !excluded(&exclude, relative) {
                    pending.push(dir.into());
                }
            }
        }
        let mut seen = BTreeSet::new();
        while let Some(dir) = pending.pop() {
            setup_control::check()?;
            if !seen.insert(dir.clone()) {
                continue;
            }
            if let Some(manifest) = self.manifest(&dir)? {
                validate_dependencies(
                    &manifest,
                    &dir,
                    self.roots,
                    routes,
                    &self.regular,
                    &mut pending,
                )?;
                if dir != root && manifest.get("package").is_some() {
                    // A path dependency can inherit fields from its own workspace.
                    pending.push(self.workspace_root(&dir, &manifest)?);
                }
            }
        }
        Ok(())
    }
}

fn checkout_ancestors<'a>(root: &'a Path, dir: &'a Path) -> impl Iterator<Item = &'a Path> {
    dir.ancestors()
        .take_while(move |path| path.starts_with(root))
}

fn workspace_table(value: &toml::Value) -> Option<&toml::Table> {
    value.get("workspace").and_then(toml::Value::as_table)
}

fn patterns(table: &toml::Table, key: &str) -> io::Result<Vec<glob::Pattern>> {
    table
        .get(key)
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .map(|value| {
            setup_control::check()?;
            let value = value
                .as_str()
                .ok_or_else(|| invalid(format!("invalid workspace {key}")))?;
            let pattern = value.trim_start_matches("./").trim_end_matches('/');
            glob::Pattern::new(pattern).map_err(invalid)
        })
        .collect()
}

fn matches_pattern(patterns: &[glob::Pattern], relative: &Path) -> bool {
    patterns.iter().any(|pattern| {
        pattern.matches_path_with(
            relative,
            glob::MatchOptions {
                require_literal_separator: true,
                ..glob::MatchOptions::new()
            },
        )
    })
}

fn excluded(patterns: &[glob::Pattern], relative: &Path) -> bool {
    relative
        .ancestors()
        .any(|dir| matches_pattern(patterns, dir))
}

pub(super) fn validate_configs(root: &Path, dir: &Path) -> io::Result<()> {
    for dir in checkout_ancestors(root, dir) {
        setup_control::check()?;
        let cargo = dir.join(".cargo");
        match fs::symlink_metadata(&cargo) {
            Ok(metadata) if metadata.is_dir() => {
                crate::filesystem::identity(&cargo)?;
            }
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        for name in ["config", "config.toml"] {
            let path = cargo.join(name);
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !metadata.is_file() {
                return Err(invalid(format!(
                    "Cargo config is not a regular file: {}",
                    path.display()
                )));
            }
            crate::filesystem::identity(&path)?;
            let config: toml::Value =
                toml::from_str(&fs::read_to_string(&path)?).map_err(|error| {
                    invalid(format!("invalid Cargo config {}: {error}", path.display()))
                })?;
            for key in ["source", "registry", "registries"] {
                if let Some(value) = config.get(key) {
                    let names = value
                        .as_table()
                        .map(|table| table.keys().cloned().collect::<Vec<_>>().join(", "))
                        .filter(|names| !names.is_empty())
                        .unwrap_or_else(|| "invalid table".into());
                    return Err(invalid(format!(
                        "unsupported repository Cargo {key} configuration in {}: {names}",
                        path.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
