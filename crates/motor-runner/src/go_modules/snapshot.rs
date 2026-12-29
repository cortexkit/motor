use super::{
    manifest::{self, Destination, Kind, Local, Manifest},
    Control, InputError,
};
use crate::{
    caller_path::HostPath,
    workspace::{self, TreeEntry},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const MAX_FILE: usize = 4 * 1024 * 1024;
const MAX_INPUTS: usize = 16 * 1024 * 1024;
const MAX_MODULES: usize = 32;

#[derive(Debug)]
pub(super) struct LocatedManifest {
    pub(super) path: PathBuf,
    pub(super) manifest: Manifest,
}

#[derive(Debug)]
pub(super) struct SumFile {
    pub(super) path: PathBuf,
    pub(super) bytes: Vec<u8>,
}

#[derive(Debug)]
pub(super) struct Selected {
    pub(super) workspace: Option<LocatedManifest>,
    pub(super) modules: Vec<Arc<LocatedManifest>>,
    pub(super) sums: Vec<SumFile>,
    pub(super) unavailable_local: bool,
}

/// Keeps one budget across selection and later reads of reachable local
/// replacements, including negative lookups so a missing module is not probed
/// repeatedly. The only paths consulted are paths in the main snapshot.
pub(super) struct Reader<'a> {
    objects: HostPath<'a>,
    tree: &'a str,
    control: &'a Control<'a>,
    kept: Option<Arc<Vec<u8>>>,
    modules: BTreeMap<PathBuf, Option<Arc<LocatedManifest>>>,
    remaining: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(objects: HostPath<'a>, tree: &'a str, control: &'a Control<'a>) -> Self {
        Self {
            objects,
            tree,
            control,
            kept: workspace::kept_tree_entries(tree),
            modules: BTreeMap::new(),
            remaining: MAX_INPUTS,
        }
    }

    /// A workspace anywhere above cwd takes precedence over a closer go.mod.
    /// A go.work from another subtree never participates.
    pub(super) fn select(&mut self, cwd: &Path) -> Result<Option<Selected>, InputError> {
        self.control.check()?;
        git_path(cwd)?;
        if let Some((dir, entry)) = self.enclosing(cwd, "go.work")? {
            if self.entry(&dir.join("vendor/modules.txt"))?.is_some() {
                return Ok(None);
            }
            return self.select_workspace(dir, entry).map(Some);
        }
        let Some((dir, _)) = self.enclosing(cwd, "go.mod")? else {
            return Ok(None);
        };
        if self.entry(&dir.join("vendor/modules.txt"))?.is_some() {
            return Ok(None);
        }
        let main = self.module(dir, true)?.ok_or(InputError::Syntax)?;
        let sums = if main.manifest.requires.is_empty() {
            Vec::new()
        } else {
            self.sum(main.path.with_file_name("go.sum"))?
                .into_iter()
                .collect()
        };
        Ok(Some(Selected {
            workspace: None,
            unavailable_local: unavailable_replacement(&main.manifest),
            modules: vec![main],
            sums,
        }))
    }

    fn select_workspace(&mut self, dir: &Path, entry: TreeEntry) -> Result<Selected, InputError> {
        let workspace = LocatedManifest {
            path: dir.join("go.work"),
            manifest: self.parse(&entry, Kind::Workspace(dir))?,
        };
        let mut unavailable_local = unavailable_replacement(&workspace.manifest);
        let mut modules = Vec::new();
        let mut unique = BTreeSet::new();
        for member in &workspace.manifest.uses {
            self.control.check()?;
            match member {
                Local::InSnapshot(dir) if unique.insert(dir) => match self.module(dir, true)? {
                    Some(module) => {
                        unavailable_local |= unavailable_replacement(&module.manifest);
                        modules.push(module);
                    }
                    None => unavailable_local = true,
                },
                Local::Unavailable(_) => unavailable_local = true,
                Local::InSnapshot(_) => {}
            }
        }
        let mut sums = Vec::new();
        if modules
            .iter()
            .any(|module| !module.manifest.requires.is_empty())
        {
            for path in modules
                .iter()
                .map(|module| module.path.with_file_name("go.sum"))
                .chain(std::iter::once(dir.join("go.work.sum")))
            {
                sums.extend(self.sum(path)?);
            }
        }
        Ok(Selected {
            workspace: Some(workspace),
            modules,
            sums,
            unavailable_local,
        })
    }

    /// A non-member supplies requirements only; it cannot extend policy or
    /// checksums. The caller treats `None` as an unavailable local replacement,
    /// never as permission to request its logical remote name.
    pub(super) fn local_replacement(
        &mut self,
        target: &Local,
    ) -> Result<Option<Arc<LocatedManifest>>, InputError> {
        match target {
            Local::InSnapshot(dir) => self.module(dir, false),
            Local::Unavailable(_) => Ok(None),
        }
    }

    fn module(
        &mut self,
        dir: &Path,
        main: bool,
    ) -> Result<Option<Arc<LocatedManifest>>, InputError> {
        self.control.check()?;
        if let Some(module) = self.modules.get(dir) {
            return Ok(module.clone());
        }
        if self.modules.len() >= MAX_MODULES {
            return Err(InputError::Limit);
        }
        let path = dir.join("go.mod");
        let module = match self.entry(&path)? {
            Some(entry) if entry.is_regular() => {
                let kind = if main {
                    Kind::Main(dir)
                } else {
                    Kind::RequirementsOnly
                };
                Some(Arc::new(LocatedManifest {
                    path,
                    manifest: self.parse(&entry, kind)?,
                }))
            }
            _ => None,
        };
        self.modules.insert(dir.to_owned(), module.clone());
        Ok(module)
    }

    fn sum(&mut self, path: PathBuf) -> Result<Option<SumFile>, InputError> {
        let Some(entry) = self.entry(&path)? else {
            return Ok(None);
        };
        Ok(Some(SumFile {
            path,
            bytes: self.read(&entry)?,
        }))
    }

    fn enclosing<'p>(
        &self,
        cwd: &'p Path,
        name: &str,
    ) -> Result<Option<(&'p Path, TreeEntry)>, InputError> {
        for dir in cwd.ancestors() {
            if let Some(entry) = self.entry(&dir.join(name))? {
                return Ok(Some((dir, entry)));
            }
        }
        Ok(None)
    }

    fn entry(&self, path: &Path) -> Result<Option<TreeEntry>, InputError> {
        self.control.check()?;
        let path = git_path(path)?;
        let check = || self.control.check_snapshot_read();
        let result = if let Some(kept) = &self.kept {
            workspace::snapshot_listing_entry(kept, &path, &check)
        } else {
            workspace::snapshot_path_entry(
                self.objects,
                self.tree,
                &path,
                self.control.deadline,
                &check,
            )
        };
        self.checked(result)
    }

    fn parse(&mut self, entry: &TreeEntry, kind: Kind<'_>) -> Result<Manifest, InputError> {
        manifest::parse(&self.read(entry)?, kind, self.control)
    }

    fn read(&mut self, entry: &TreeEntry) -> Result<Vec<u8>, InputError> {
        self.control.check()?;
        if !entry.is_regular() {
            return Err(InputError::Syntax);
        }
        let result = workspace::snapshot_blob_bounded(
            self.objects,
            &entry.oid,
            self.remaining.min(MAX_FILE),
            self.control.deadline,
            &|| self.control.check_snapshot_read(),
        );
        let bytes = self.checked(result)?;
        self.remaining -= bytes.len();
        Ok(bytes)
    }

    fn checked<T>(&self, result: io::Result<T>) -> Result<T, InputError> {
        self.control.check()?;
        result.map_err(|error| match error.kind() {
            io::ErrorKind::Interrupted => InputError::Stopped(error),
            io::ErrorKind::FileTooLarge => InputError::Limit,
            _ => InputError::Snapshot,
        })
    }
}

fn git_path(path: &Path) -> Result<String, InputError> {
    let mut git = String::new();
    for part in path.components() {
        let Component::Normal(name) = part else {
            if part == Component::CurDir {
                continue;
            }
            return Err(InputError::Snapshot);
        };
        let name = name.to_str().ok_or(InputError::Snapshot)?;
        if name.contains('\0') || git.is_empty() && name.as_bytes().get(1) == Some(&b':') {
            return Err(InputError::Snapshot);
        }
        if !git.is_empty() {
            git.push('/');
        }
        git.push_str(name);
    }
    Ok(git)
}

fn unavailable_replacement(manifest: &Manifest) -> bool {
    manifest
        .replaces
        .values()
        .any(|destination| matches!(destination, Destination::Local(Local::Unavailable(_))))
}
