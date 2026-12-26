use super::*;

/// Where a checkout is cloned before its `.git` moves into the checkout.
const CLONE_DIRECTORY: &str = ".motor-clone";

/// Checkouts whose preparation didn't come to an end. A killed step can leave a
/// checkout in any state: a `.git` without its HEAD, a lock file nobody owns,
/// half of `node_modules`. The next preparation therefore starts from an empty
/// checkout and keeps only `target`. The steps that write there recover on their
/// own, because a runner restart can interrupt them too, and without the build
/// output the next build of the checkout would start cold.
///
/// The marks are files in the runner's state. A checkout is marked before its
/// first change and until its last one, so nobody has to notice that a machine
/// or a runner went down in between. For a job's own machine this covers the end
/// of that machine, not of the server it runs on: the server can lose the mark
/// together with other data it hadn't written to its disk yet. The next
/// preparation compares the checkout with the snapshot in any case.
impl Trees {
    fn interrupted_mark(&self, checkout: &Path) -> PathBuf {
        self.state
            .join("interrupted-checkouts")
            .join(name(&checkout.to_string_lossy()))
    }

    pub(crate) fn mark_interrupted(&self, checkout: &Path) -> io::Result<()> {
        let mark = self.interrupted_mark(checkout);
        let directory = mark.parent().expect("marks have a directory");
        if !directory.is_dir() {
            fs::create_dir_all(directory)?;
            crate::filesystem::sync_directory(&self.state)?;
        }
        // The path is only there for a person who looks at the file.
        let mut file = fs::File::create(&mark)?;
        file.write_all(checkout.to_string_lossy().as_bytes())?;
        file.sync_all()?;
        // Without this the file can be missing after this machine went down,
        // although its contents were flushed.
        crate::filesystem::sync_directory(directory)
    }

    /// Marks `checkout` before a preparation changes it, and resets it first if
    /// an earlier one never finished. The mark goes with the returned value.
    pub(super) fn change_checkout(&self, checkout: &Path) -> io::Result<Changes<'_>> {
        if self.is_interrupted(checkout) {
            self.reset_interrupted(checkout)?;
        } else {
            self.mark_interrupted(checkout)?;
        }
        Ok(Changes {
            trees: self,
            checkout: checkout.to_path_buf(),
            usable: false,
            flush: false,
        })
    }

    pub(crate) fn is_interrupted(&self, checkout: &Path) -> bool {
        self.interrupted_mark(checkout).exists()
    }

    /// Moves the mark along with a checkout that changed its path.
    #[cfg(target_os = "linux")]
    pub(crate) fn adopt_interrupted(&self, from: &Path, to: &Path) -> io::Result<()> {
        if self.is_interrupted(from) {
            self.mark_interrupted(to)?;
            fs::remove_file(self.interrupted_mark(from))?;
        }
        Ok(())
    }

    /// Empties a marked checkout except for `target`.
    fn reset_interrupted(&self, checkout: &Path) -> io::Result<()> {
        tracing::info!(checkout = %checkout.display(), "resetting a checkout whose preparation didn't finish");
        match fs::read_dir(checkout) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let directory = entry.file_type()?.is_dir();
                    if directory && entry.file_name() == "target" {
                        continue;
                    }
                    crate::setup_control::check()?;
                    if directory {
                        fs::remove_dir_all(entry.path())?;
                    } else {
                        fs::remove_file(entry.path())?;
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

/// A checkout that is being changed and is marked for that time.
pub(crate) struct Changes<'a> {
    trees: &'a Trees,
    checkout: PathBuf,
    /// The checkout holds the requested files, so the next preparation can
    /// continue from it even if a later step fails.
    pub(super) usable: bool,
    /// Write everything to the machine's disk before the mark goes. Without it,
    /// files that only the memory of a job's machine held are lost with it.
    pub(crate) flush: bool,
}

impl Drop for Changes<'_> {
    fn drop(&mut self) {
        // A stopped step can have left anything, and so can one that panicked.
        if !self.usable || std::thread::panicking() || crate::setup_control::check().is_err() {
            return;
        }
        let removed = self.flushed().and_then(|()| {
            match fs::remove_file(self.trees.interrupted_mark(&self.checkout)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        });
        if let Err(error) = removed {
            tracing::warn!(checkout = %self.checkout.display(), %error, "cannot take the mark off a prepared checkout; its next preparation starts anew");
        }
    }
}

impl Changes<'_> {
    fn flushed(&self) -> io::Result<()> {
        if !self.flush {
            return Ok(());
        }
        #[cfg(any(target_os = "linux", test))]
        crate::setup_log::timed("flush disk", || {
            crate::clean_end::flush_disk(&self.trees.state)
        })?;
        Ok(())
    }
}

/// Clones `mirror` to `checkout`, which may hold a `target` directory already.
/// Git itself clones only to an empty directory.
pub(super) fn clone_checkout(mirror: &Path, checkout: &Path) -> io::Result<()> {
    let mirror_text = mirror.to_str().ok_or_else(|| invalid("mirror path"))?;
    let clone = |destination: &Path| {
        let destination = destination
            .to_str()
            .ok_or_else(|| invalid("workspace path"))?;
        git(
            mirror,
            &[
                "clone",
                "--shared",
                "--no-checkout",
                mirror_text,
                destination,
            ],
        )
        .map(drop)
    };
    if !checkout.join("target").is_dir() {
        return clone(checkout);
    }
    let temporary = checkout.join(CLONE_DIRECTORY);
    clone(&temporary)?;
    fs::rename(temporary.join(".git"), checkout.join(".git"))?;
    fs::remove_dir(&temporary)
}

/// Ordinary snapshot directories cannot be repositories: caller-side nested
/// repositories are excluded or represented by gitlinks. Remove job-created Git
/// metadata only there, leaving gitlinks and ignored build directories alone.
pub(super) fn remove_nested_git_metadata(
    objects: &Path,
    workspace: &Path,
    tree: &str,
) -> io::Result<bool> {
    let directories = tree_entries(objects, tree)?;
    let mut removed = false;
    for entry in directories.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let tab = entry
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(|| invalid("missing snapshot directory path"))?;
        if !entry[..tab].starts_with(b"040000 tree ") {
            continue;
        }
        let relative = change_path(&entry[tab + 1..]);
        // The runner owns root target, even if an older commit contains it.
        if relative.starts_with("target") {
            continue;
        }
        let mut directory = workspace.to_path_buf();
        let mut exists = true;
        for component in relative.components() {
            if !matches!(component, std::path::Component::Normal(_)) {
                return Err(invalid("invalid snapshot directory path"));
            }
            directory.push(component);
            // Do not follow a job-created symlink out of the checkout, even
            // when the snapshot expects an ordinary directory at that path.
            match fs::symlink_metadata(&directory) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    exists = false;
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    exists = false;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if !exists {
            continue;
        }
        let metadata_path = directory.join(".git");
        match fs::symlink_metadata(&metadata_path) {
            Ok(metadata) => {
                if metadata.is_dir() {
                    fs::remove_dir_all(&metadata_path)?;
                } else {
                    fs::remove_file(&metadata_path)?;
                }
                removed = true;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository(path: &Path) {
        fs::create_dir_all(path).unwrap();
        git(path, &["init", "-q"]).unwrap();
    }

    #[test]
    fn reset_preserves_gitlinks_ignored_repositories_and_root_target() {
        let scratch = crate::test_helpers::CanonicalScratchDir::new("nested-git-reset");
        let workspace = scratch.join("workspace");
        repository(&workspace);
        fs::write(workspace.join(".gitignore"), "cache/\n").unwrap();
        for name in ["source/deep\nname", "target"] {
            fs::create_dir_all(workspace.join(name)).unwrap();
            fs::write(workspace.join(name).join("input"), "source").unwrap();
        }
        git(&workspace, &["add", "."]).unwrap();
        git(
            &workspace,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "source",
            ],
        )
        .unwrap();
        let head = git(&workspace, &["rev-parse", "HEAD"]).unwrap();
        git(
            &workspace,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},submodule"),
            ],
        )
        .unwrap();
        let tree = git(&workspace, &["write-tree"]).unwrap();
        for name in ["source/deep\nname", "target", "cache", "submodule"] {
            repository(&workspace.join(name));
        }

        assert!(remove_nested_git_metadata(&workspace, &workspace, &tree).unwrap());
        assert!(!workspace.join("source/deep\nname/.git").exists());
        for name in [".git", "target/.git", "cache/.git", "submodule/.git"] {
            assert!(workspace.join(name).is_dir(), "{name}");
        }
        assert!(!remove_nested_git_metadata(&workspace, &workspace, &tree).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn reset_never_follows_source_directory_or_git_metadata_symlinks() {
        let scratch = crate::test_helpers::CanonicalScratchDir::new("nested-git-reset-symlink");
        let workspace = scratch.join("workspace");
        repository(&workspace);
        fs::create_dir_all(workspace.join("source/deep")).unwrap();
        fs::write(workspace.join("source/deep/input"), "source").unwrap();
        git(&workspace, &["add", "."]).unwrap();
        let tree = git(&workspace, &["write-tree"]).unwrap();
        let outside = scratch.join("outside");
        fs::rename(workspace.join("source"), &outside).unwrap();
        repository(&outside);
        repository(&outside.join("deep"));
        std::os::unix::fs::symlink(&outside, workspace.join("source")).unwrap();
        assert!(!remove_nested_git_metadata(&workspace, &workspace, &tree).unwrap());
        assert!(outside.join(".git").is_dir());
        assert!(outside.join("deep/.git").is_dir());

        fs::remove_file(workspace.join("source")).unwrap();
        fs::create_dir_all(workspace.join("source/deep")).unwrap();
        std::os::unix::fs::symlink(outside.join(".git"), workspace.join("source/.git")).unwrap();
        assert!(remove_nested_git_metadata(&workspace, &workspace, &tree).unwrap());
        assert!(outside.join(".git").is_dir());
        assert!(fs::symlink_metadata(workspace.join("source/.git")).is_err());
    }
}
