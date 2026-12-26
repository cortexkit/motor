use super::{command, from_git, output_bytes, runner_owned, shown_name, Index};
use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    fs,
    hash::{Hash, Hasher},
    io::{self, Write},
    path::Path,
    process::Stdio,
};

/// Give the snapshot index the names of files the caller renamed only in upper
/// and lower case.
///
/// The snapshot index starts from HEAD. On a disk that ignores case (the usual
/// one on macOS) the old name still finds the file, so `git add -A` would keep
/// it, and would also put new files into the folder's old name. The job then
/// runs where case matters. As for a commit, the caller's own index decides.
pub(super) fn adopt_staged_renames(path: &Path, head: &str, index: &Index) -> io::Result<()> {
    let ignores_case = command(path)
        .args(["config", "--type=bool", "--get", "core.ignorecase"])
        .output()?;
    if ignores_case.stdout.trim_ascii() != b"true" {
        return Ok(());
    }
    let changes = output_bytes(command(path).args([
        "diff-index",
        "--cached",
        "--no-renames",
        "--diff-filter=AD",
        "-z",
        head,
    ]))?;
    let mut added = HashMap::new();
    let mut deleted = Vec::new();
    // Each record is ":<old mode> <new mode> <old id> <new id> <status>", then
    // the path.
    let mut fields = changes.split(|&byte| byte == 0);
    while let (Some(record), Some(name)) = (fields.next(), fields.next()) {
        if record.ends_with(b"A") {
            added.insert(name.to_ascii_lowercase(), name);
        } else {
            let record: Vec<_> = record.split(|&byte| byte == b' ').collect();
            let [mode, _, object, ..] = record[..] else {
                return Err(io::Error::other("cannot read the staged changes"));
            };
            deleted.push((mode.strip_prefix(b":").unwrap_or(mode), object, name));
        }
    }
    let mut removals = Vec::new();
    let mut additions = Vec::new();
    for (mode, object, old) in deleted {
        let Some(new) = added.get(&old.to_ascii_lowercase()) else {
            continue;
        };
        removals.extend([b"0 ", object, b"\t", old, b"\0"].concat());
        additions.extend([mode, b" ", object, b"\t", *new, b"\0"].concat());
    }
    if removals.is_empty() {
        return Ok(());
    }
    // Remove every old name first: two names that differ only in case must not
    // meet in an index that ignores case.
    removals.append(&mut additions);
    update_index(path, index, &[], &removals)
}

/// How the notice about files that share one place on the disk begins.
pub(crate) const SHARED_FILES_LABEL: &str = "one file on this disk: ";

/// A false positive only costs another look at Git's index. Keep a short
/// hash per path rather than a second copy of every file name.
pub(super) fn may_share<'a>(mut names: impl Iterator<Item = &'a std::path::PathBuf>) -> bool {
    let mut seen = HashSet::with_capacity(names.size_hint().0);
    names.any(|name| {
        let mut hash = DefaultHasher::new();
        name.to_string_lossy().to_lowercase().hash(&mut hash);
        !seen.insert(hash.finish())
    })
}

#[test]
fn only_possible_aliases_need_another_index_check() {
    let paths =
        ["src/Öne.rs", "other/öne.rs", "src/two.rs", "SRC/öne.rs"].map(std::path::PathBuf::from);
    assert!(!may_share(paths[..3].iter()));
    assert!(may_share(paths.iter()));
}

/// Two or more committed files whose names differ only in upper and lower case, on a
/// disk that has room for one of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SharedFiles {
    names: Vec<String>,
    /// The name that gets what the caller changed.
    changed: Option<String>,
}

/// One line for the job's caller. It fits into the detail of a progress record, which
/// has at most 120 bytes.
pub(crate) fn notice(shared: &[SharedFiles]) -> Option<String> {
    let end = |name: &str| {
        let mut start = name.len().saturating_sub(24);
        while !name.is_char_boundary(start) {
            start += 1;
        }
        match start {
            0 => name.to_owned(),
            start => format!("..{}", &name[start..]),
        }
    };
    let [first, second, ..] = &shared.first()?.names[..] else {
        return None;
    };
    let more = match shared.len() {
        1 => String::new(),
        count => format!(" (+{})", count - 1),
    };
    let taken = match shared.iter().any(|shared| shared.changed.is_some()) {
        false => "both go as committed",
        true => "one goes as committed",
    };
    Some(format!(
        "{SHARED_FILES_LABEL}{} and {}{more}; {taken}",
        end(first),
        end(second)
    ))
}

/// An entry of the index or of a tree: `<mode> <object>`, and the name.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry<'a> {
    mode: &'a [u8],
    object: &'a [u8],
    name: &'a [u8],
}

/// Keep files apart whose names differ only in case, if the caller's disk has only one
/// file for them. Git reads that file under each of the names. So one of them would get
/// the other's content, although the caller changed neither. A name keeps what is
/// committed, unless the file on the disk has a content that none of them has.
pub(super) fn separate(path: &Path, head: &str, index: &Index) -> io::Result<Vec<SharedFiles>> {
    separate_with(path, head, index, exact_name)
}

fn separate_with(
    path: &Path,
    head: &str,
    index: &Index,
    exact_name: impl Fn(&Path, &Path) -> io::Result<Option<bool>>,
) -> io::Result<Vec<SharedFiles>> {
    let listed = output_bytes(
        command(path)
            .env("GIT_INDEX_FILE", &index.0)
            .args(["ls-files", "-s", "-z"]),
    )?;
    // Two passes, because nearly every checkout has no colliding names.
    let folded = |name: &[u8]| String::from_utf8_lossy(name).to_lowercase();
    let key = |name: &[u8]| {
        let mut hasher = DefaultHasher::new();
        folded(name).hash(&mut hasher);
        hasher.finish()
    };
    let mut seen = HashSet::new();
    let mut twice: HashSet<_> = entries(&listed)
        .map(|entry| key(entry.name))
        .filter(|key| !seen.insert(*key))
        .collect();
    // When core.ignorecase is false, Git for Windows' filesystem cache can
    // report a differently cased path as missing, even though it opens on disk.
    let deleted = deleted_paths(path, head, Some(index))?;
    let deleted: HashSet<_> = deleted
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty() && !runner_owned(name) && seen.contains(&key(name)))
        .collect();
    twice.extend(deleted.iter().map(|name| key(name)));
    drop(seen);
    if twice.is_empty() {
        return Ok(Vec::new());
    }
    let mut groups = HashMap::<_, Vec<Entry>>::new();
    for entry in entries(&listed).filter(|entry| twice.contains(&key(entry.name))) {
        groups.entry(folded(entry.name)).or_default().push(entry);
    }
    let committed = output_bytes(command(path).args(["ls-tree", "-r", "-z", head]))?;
    let committed: HashMap<_, _> = entries(&committed)
        .filter(|entry| twice.contains(&key(entry.name)))
        .map(|entry| (entry.name, entry))
        .collect();
    if !deleted.is_empty() {
        // A deletion staged by the caller is not a missing alias to recover.
        let staged = deleted_paths(path, head, None)?;
        let staged: HashSet<_> = staged.split(|&byte| byte == 0).collect();
        for name in deleted.iter().filter(|name| !staged.contains(*name)) {
            let Some(entry) = committed.get(name) else {
                continue;
            };
            if let Some(group) = groups.get_mut(&folded(name)) {
                if exact_name(path, &from_git(name))? == Some(false) {
                    // Use the committed blob as a placeholder for the entry Git dropped.
                    group.push(*entry);
                }
            }
        }
    }
    let (mut shared, mut updates) = (Vec::new(), Vec::new());
    let mut groups: Vec<_> = groups
        .into_values()
        .filter(|group| group.len() > 1)
        .map(|mut group| {
            group.sort_unstable_by_key(|entry| entry.name);
            group
        })
        .collect();
    groups.sort_unstable_by_key(|group| group[0].name);
    for group in groups {
        let committed: Option<Vec<_>> = group
            .iter()
            .map(|entry| committed.get(entry.name).copied())
            .collect();
        // A name that isn't committed is new, or a rename that the caller made.
        let Some(committed) = committed else { continue };
        let exact = group
            .iter()
            .map(|entry| exact_name(path, &from_git(entry.name)))
            .collect::<io::Result<Vec<_>>>()?;
        // On a disk where case matters, a name either has a file of its own or none.
        if !exact.contains(&Some(false)) {
            continue;
        }
        // At least one name still in the snapshot index must open on disk.
        if !group
            .iter()
            .zip(&exact)
            .any(|(entry, exact)| exact.is_some() && !deleted.contains(entry.name))
        {
            continue;
        }
        let mut wanted = committed.clone();
        let changed = changed_content(&group, &committed, &exact);
        if let Some((position, content)) = changed {
            wanted[position].mode = content.mode;
            wanted[position].object = content.object;
        }
        for (listed, wanted) in group.iter().zip(&wanted) {
            if listed != wanted || deleted.contains(listed.name) {
                for part in [wanted.mode, b" ", wanted.object, b"\t", wanted.name, b"\0"] {
                    updates.extend_from_slice(part);
                }
            }
        }
        let name = |entry: &Entry| shown_name(&String::from_utf8_lossy(entry.name));
        shared.push(SharedFiles {
            names: group.iter().map(name).collect(),
            changed: changed.map(|(position, _)| name(&group[position])),
        });
    }
    if !updates.is_empty() {
        // An index that ignores case would take the names for one file again.
        update_index(path, index, &["-c", "core.ignorecase=false"], &updates)?;
    }
    Ok(shared)
}

fn deleted_paths(path: &Path, head: &str, index: Option<&Index>) -> io::Result<Vec<u8>> {
    let mut cmd = command(path);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", &index.0);
    }
    output_bytes(cmd.args([
        "diff-index",
        "--cached",
        "--no-renames",
        "--diff-filter=D",
        "--name-only",
        "-z",
        head,
    ]))
}

fn entries(listed: &[u8]) -> impl Iterator<Item = Entry<'_>> {
    // `<mode> <object> <stage>\t<name>` of an index, and `<mode> <type> <object>\t<name>`
    // of a tree.
    listed.split(|&byte| byte == 0).filter_map(|record| {
        let tab = record.iter().position(|&byte| byte == b'\t')?;
        let mut fields = record[..tab].split(|&byte| byte == b' ');
        let (mode, second, third) = (fields.next()?, fields.next()?, fields.next()?);
        let object = if second == b"blob" || second == b"commit" {
            third
        } else {
            second
        };
        (mode != b"160000").then_some(Entry {
            mode,
            object,
            name: &record[tab + 1..],
        })
    })
}

/// The content that the caller gave the file on the disk, and the name that gets it.
/// There is none if the content is committed under one of the names. Git can have read
/// it under any of them, but it belongs to the name that the file has on the disk.
fn changed_content<'a>(
    group: &[Entry<'a>],
    committed: &[Entry],
    exact: &[Option<bool>],
) -> Option<(usize, Entry<'a>)> {
    let read = group.iter().position(|listed| {
        committed
            .iter()
            .all(|committed| committed.object != listed.object)
    })?;
    let own = exact.iter().position(|exact| *exact == Some(true));
    Some((own.unwrap_or(read), group[read]))
}

/// Whether the disk has a file under this name, and has it in the same letters.
fn exact_name(root: &Path, name: &Path) -> io::Result<Option<bool>> {
    match fs::symlink_metadata(root.join(name)) {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error),
    }
    let mut folder = root.to_path_buf();
    for part in name {
        let mut found = false;
        for entry in fs::read_dir(&folder)? {
            if entry?.file_name() == part {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(Some(false));
        }
        folder.push(part);
    }
    Ok(Some(true))
}

/// Gives entries to `git update-index --index-info`.
fn update_index(path: &Path, index: &Index, settings: &[&str], entries: &[u8]) -> io::Result<()> {
    let mut child = command(path)
        .env("GIT_INDEX_FILE", &index.0)
        .args(settings)
        .args(["update-index", "-z", "--index-info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(entries)?;
    }
    let result = child.wait_with_output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "cannot rename snapshot files: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{git, snapshot, tests::repository};
    use super::{command, output_bytes, separate_with, Index, SharedFiles};
    use std::{fs, path::Path};

    #[test]
    fn a_folder_renamed_only_in_case_keeps_its_new_name_and_new_files() {
        let (_scratch, checkout, spool, _) = repository();
        let commit = [
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "change",
        ];
        fs::create_dir(checkout.join("LICENSES")).unwrap();
        fs::write(checkout.join("LICENSES/one.txt"), "one\n").unwrap();
        fs::write(checkout.join("gone.txt"), "gone\n").unwrap();
        git(&checkout, &["add", "-A"]).unwrap();
        git(&checkout, &commit).unwrap();
        // Git sets this itself where the disk ignores case. Set it here so that
        // the test also covers a disk that doesn't.
        git(&checkout, &["config", "core.ignorecase", "true"]).unwrap();
        git(&checkout, &["mv", "LICENSES", "moving"]).unwrap();
        git(&checkout, &["mv", "moving", "licenses"]).unwrap();
        fs::write(checkout.join("licenses/two.txt"), "two\n").unwrap();
        git(&checkout, &["add", "licenses/two.txt"]).unwrap();
        // Neither of these is staged.
        fs::write(checkout.join("licenses/one.txt"), "changed\n").unwrap();
        fs::write(checkout.join("licenses/three.txt"), "three\n").unwrap();
        git(&checkout, &["rm", "-q", "gone.txt"]).unwrap();
        let before = git(&checkout, &["status", "--porcelain=v1"]).unwrap();

        let tree = snapshot(&checkout, "test".into(), &spool, 0, false)
            .unwrap()
            .tree_hash;

        assert_eq!(
            git(&checkout, &["ls-tree", "-r", "--name-only", &tree]).unwrap(),
            "licenses/one.txt\nlicenses/three.txt\nlicenses/two.txt\nsource.txt"
        );
        assert_eq!(
            git(&checkout, &["show", &format!("{tree}:licenses/one.txt")]).unwrap(),
            "changed"
        );
        assert_eq!(
            git(&checkout, &["status", "--porcelain=v1"]).unwrap(),
            before
        );
    }

    /// Commits `upper` as `Foo.rs` and `lower` as `foo.rs`, whatever the disk can hold.
    fn commit_both(checkout: &Path) {
        git(checkout, &["config", "core.ignorecase", "false"]).unwrap();
        for (name, text) in [("Foo.rs", "upper\n"), ("foo.rs", "lower\n")] {
            let source = checkout.join("text");
            fs::write(&source, text).unwrap();
            let blob = git(checkout, &["hash-object", "-w", "text"]).unwrap();
            fs::remove_file(source).unwrap();
            let entry = format!("100644,{blob},{name}");
            git(checkout, &["update-index", "--add", "--cacheinfo", &entry]).unwrap();
        }
        let tree = git(checkout, &["write-tree"]).unwrap();
        let identity = [
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
        ];
        let commit = ["commit-tree", &tree, "-m", "both"];
        let commit = git(checkout, &[&identity[..], &commit[..]].concat()).unwrap();
        git(checkout, &["update-ref", "HEAD", &commit]).unwrap();
    }

    fn blob(checkout: &Path, tree: &str, name: &str) -> Option<Vec<u8>> {
        output_bytes(command(checkout).args(["cat-file", "blob", &format!("{tree}:{name}")])).ok()
    }

    #[test]
    fn a_colliding_entry_dropped_from_the_snapshot_index_is_recovered() {
        for (aliases, staged, text, upper, lower, changed) in [
            (true, false, "upper\n", Some("upper\n"), "lower\n", None),
            (
                true,
                false,
                "mine\n",
                Some("upper\n"),
                "mine\n",
                Some("foo.rs"),
            ),
            (false, false, "mine\n", None, "mine\n", None),
            (true, true, "mine\n", None, "mine\n", None),
        ] {
            let (_scratch, checkout, spool, _) = repository();
            commit_both(&checkout);
            let head = git(&checkout, &["rev-parse", "HEAD"]).unwrap();
            let index = Index(spool.join("snapshot-index"));
            let temp = |args: &[&str]| {
                output_bytes(
                    command(&checkout)
                        .env("GIT_INDEX_FILE", &index.0)
                        .args(args),
                )
            };
            temp(&["read-tree", &head]).unwrap();
            temp(&["update-index", "--force-remove", "--", "Foo.rs"]).unwrap();
            if staged {
                git(
                    &checkout,
                    &["update-index", "--force-remove", "--", "Foo.rs"],
                )
                .unwrap();
            }
            fs::write(checkout.join("foo.rs"), text).unwrap();
            temp(&["add", "--", "foo.rs"]).unwrap();

            // Model a disk on which the dropped spelling still opens the surviving file.
            let shared = separate_with(&checkout, &head, &index, |_, name| {
                Ok(if name == Path::new("foo.rs") {
                    Some(true)
                } else {
                    assert_eq!(name, Path::new("Foo.rs"));
                    aliases.then_some(false)
                })
            })
            .unwrap();
            let tree = temp(&["write-tree"]).unwrap();
            let tree = str::from_utf8(&tree).unwrap().trim_end();
            let contents = |name| blob(&checkout, tree, name);
            assert_eq!(contents("Foo.rs").as_deref(), upper.map(str::as_bytes));
            assert_eq!(contents("foo.rs").as_deref(), Some(lower.as_bytes()));
            let expected: Vec<_> = upper
                .map(|_| SharedFiles {
                    names: vec!["Foo.rs".into(), "foo.rs".into()],
                    changed: changed.map(str::to_owned),
                })
                .into_iter()
                .collect();
            assert_eq!(shared, expected);
        }
    }

    #[test]
    fn two_files_that_share_one_place_on_the_disk_keep_their_own_contents() {
        let (_scratch, checkout, spool, _) = repository();
        commit_both(&checkout);
        fs::write(checkout.join("Probe"), "").unwrap();
        let ignores_case = checkout.join("pROBE").exists();
        fs::remove_file(checkout.join("Probe")).unwrap();
        for (number, (on_disk, text, upper, lower)) in [
            // The file that Git wrote last, the other one's after a pull that changed
            // only that, and one that the caller changed.
            ("foo.rs", "lower\n", "upper\n", "lower\n"),
            ("foo.rs", "upper\n", "upper\n", "lower\n"),
            ("foo.rs", "mine\n", "upper\n", "mine\n"),
            ("Foo.rs", "lower\n", "upper\n", "lower\n"),
            ("Foo.rs", "mine\n", "mine\n", "lower\n"),
        ]
        .into_iter()
        .enumerate()
        {
            // Git finds out by itself whether the disk ignores case. A checkout that
            // was copied from another computer can still have the wrong setting.
            let settings: &[&str] = if ignores_case {
                &["true", "false"]
            } else {
                &["false"]
            };
            for setting in settings {
                git(&checkout, &["config", "core.ignorecase", setting]).unwrap();
                let _ = fs::remove_file(checkout.join("Foo.rs"));
                let _ = fs::remove_file(checkout.join("foo.rs"));
                fs::write(checkout.join(on_disk), text).unwrap();
                let captured = snapshot(&checkout, "test".into(), &spool, number, false).unwrap();
                let contents = |name| blob(&checkout, &captured.tree_hash, name);
                let case = format!("{on_disk} {text:?} {setting}");
                if ignores_case {
                    assert_eq!(
                        contents("Foo.rs").as_deref(),
                        Some(upper.as_bytes()),
                        "{case}"
                    );
                    assert_eq!(
                        contents("foo.rs").as_deref(),
                        Some(lower.as_bytes()),
                        "{case}"
                    );
                    assert_eq!(captured.shared_files.len(), 1, "{case}");
                    let changed = (text == "mine\n").then(|| on_disk.to_owned());
                    assert_eq!(captured.shared_files[0].changed, changed, "{case}");
                } else {
                    // Here the caller deleted the other file.
                    assert_eq!(
                        contents(on_disk).as_deref(),
                        Some(text.as_bytes()),
                        "{case}"
                    );
                    let other = if on_disk == "foo.rs" {
                        "Foo.rs"
                    } else {
                        "foo.rs"
                    };
                    assert_eq!(contents(other), None, "{case}");
                    assert!(captured.shared_files.is_empty(), "{case}");
                }
            }
        }
    }

    #[test]
    fn a_shared_file_goes_to_the_name_it_has_on_the_disk_only_if_it_changed() {
        use super::{changed_content, Entry};
        let entry = |object, name| Entry {
            mode: b"100644",
            object,
            name,
        };
        let committed = [entry(b"1", b"A"), entry(b"2", b"a")];
        for (listed, exact, expected) in [
            // Git read the one file for both names, or only for one of them.
            ([b"1", b"1"], [Some(false), Some(true)], None),
            ([b"2", b"2"], [Some(false), Some(true)], None),
            ([b"3", b"3"], [Some(false), Some(true)], Some(1)),
            ([b"3", b"3"], [Some(true), Some(false)], Some(0)),
            ([b"1", b"3"], [Some(false), Some(true)], Some(1)),
            ([b"3", b"2"], [Some(false), Some(true)], Some(1)),
            // The name on the disk is written in a third way.
            ([b"1", b"3"], [Some(false), Some(false)], Some(1)),
        ] {
            let listed = [entry(listed[0], b"A"), entry(listed[1], b"a")];
            let changed = changed_content(&listed, &committed, &exact);
            assert_eq!(changed.map(|(position, _)| position), expected);
            assert!(changed.is_none_or(|(_, content)| content.object == b"3"));
        }
    }

    #[test]
    fn the_notice_fits_into_a_progress_record() {
        use super::{notice, SharedFiles};
        let shared = |name: &str, changed| SharedFiles {
            names: vec![name.to_uppercase(), name.into()],
            changed,
        };
        assert_eq!(notice(&[]), None);
        assert_eq!(
            notice(&[shared("foo.rs", None)]).unwrap(),
            "one file on this disk: FOO.RS and foo.rs; both go as committed"
        );
        let long = shared(&"ü/".repeat(200), Some("x".into()));
        let text = notice(&vec![long; 12_345]).unwrap();
        assert!(text.len() <= 120, "{} {text}", text.len());
        assert!(text.ends_with(" (+12344); one goes as committed"), "{text}");
    }
}
