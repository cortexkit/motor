use super::{command, git_input, output_bytes, Index};
use std::{collections::HashMap, io, path::Path};

/// Give the snapshot index the file kinds that only the caller's index knows.
///
/// Git compares the executable bit with the disk only when `core.filemode` is
/// on, and links only when `core.symlinks` is on. Git for Windows turns both off,
/// because an ordinary Windows disk has neither. `git add -A` then takes them
/// from the snapshot index, which starts from HEAD, and misses what the caller
/// staged since, for example with `git update-index --chmod=+x`. As for a
/// commit, the caller's own index decides.
///
/// `snapshot` is the snapshot index as `git ls-files -s -z` prints it.
pub(super) fn adopt_staged(path: &Path, index: &Index, snapshot: &[u8]) -> io::Result<()> {
    let settings = command(path)
        .args([
            "config",
            "--type=bool",
            "--get-regexp",
            r"^core\.(filemode|symlinks)$",
        ])
        .output()?;
    let settings = String::from_utf8_lossy(&settings.stdout);
    // A later line overrides an earlier one, as the settings files do.
    let off = |name| {
        settings
            .lines()
            .filter_map(|line| line.split_once(' '))
            .rfind(|(key, _)| *key == name)
            .is_some_and(|(_, value)| value == "false")
    };
    let (no_executable, no_links) = (off("core.filemode"), off("core.symlinks"));
    if !no_executable && !no_links {
        return Ok(());
    }
    let staged = output_bytes(command(path).args(["ls-files", "-s", "-z"]))?;
    let staged: HashMap<_, _> = entries(&staged)
        .map(|entry| (entry.name, entry.mode))
        .collect();
    let link: &[u8] = b"120000";
    let files: [&[u8]; 2] = [b"100644", b"100755"];
    let mut changes = Vec::new();
    for entry in entries(snapshot) {
        let Some(&mode) = staged.get(entry.name) else {
            continue;
        };
        let adopt = if files.contains(&entry.mode) && files.contains(&mode) {
            no_executable
        } else {
            no_links
                && (entry.mode == link && files.contains(&mode)
                    || files.contains(&entry.mode) && mode == link)
        };
        if adopt && mode != entry.mode {
            changes.extend([mode, b" ", entry.object, b"\t", entry.name, b"\0"].concat());
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    let result = git_input(
        command(path)
            .env("GIT_INDEX_FILE", &index.0)
            .args(["update-index", "-z", "--index-info"]),
        &changes,
    )?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "cannot set the kinds of snapshot files: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(())
}

struct Entry<'a> {
    mode: &'a [u8],
    object: &'a [u8],
    name: &'a [u8],
}

/// The entries of `git ls-files -s -z`, `<mode> <object> <stage>\t<name>`,
/// without those of an unfinished merge.
fn entries(listed: &[u8]) -> impl Iterator<Item = Entry<'_>> {
    listed.split(|&byte| byte == 0).filter_map(|entry| {
        let tab = entry.iter().position(|&byte| byte == b'\t')?;
        let mut fields = entry[..tab].split(|&byte| byte == b' ');
        let (mode, object) = (fields.next()?, fields.next()?);
        (fields.next()? == b"0").then_some(Entry {
            mode,
            object,
            name: &entry[tab + 1..],
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::{command, git, output, snapshot, tests::repository};
    use std::{fs, path::Path};

    fn commit(checkout: &Path) {
        git(checkout, &["add", "-A"]).unwrap();
        git(
            checkout,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "change",
            ],
        )
        .unwrap();
    }

    #[test]
    fn staged_executable_bits_count_where_the_disk_has_none() {
        let (_scratch, checkout, spool, _) = repository();
        git(&checkout, &["config", "core.filemode", "false"]).unwrap();
        for name in ["run.sh", "was.sh", "plain.sh"] {
            fs::write(checkout.join(name), "echo\n").unwrap();
        }
        git(&checkout, &["add", "-A"]).unwrap();
        git(&checkout, &["update-index", "--chmod=+x", "was.sh"]).unwrap();
        commit(&checkout);
        fs::write(checkout.join("added.sh"), "echo added\n").unwrap();
        git(&checkout, &["add", "added.sh"]).unwrap();
        git(
            &checkout,
            &["update-index", "--chmod=+x", "run.sh", "added.sh"],
        )
        .unwrap();
        // The content on the disk still wins over the staged one.
        fs::write(checkout.join("run.sh"), "echo changed\n").unwrap();
        fs::write(checkout.join("untracked.sh"), "echo\n").unwrap();
        let before = git(&checkout, &["ls-files", "-s"]).unwrap();

        let tree = || {
            snapshot(&checkout, "test".into(), &spool, 0, false)
                .unwrap()
                .tree_hash
        };
        let modes = |tree: &str| {
            git(&checkout, &["ls-tree", "-r", tree])
                .unwrap()
                .lines()
                .map(|line| format!("{} {}", &line[3..6], line.split_once('\t').unwrap().1))
                .collect::<Vec<_>>()
        };
        let first = tree();
        assert_eq!(
            modes(&first),
            [
                "755 added.sh",
                "644 plain.sh",
                "755 run.sh",
                "644 source.txt",
                "644 untracked.sh",
                "755 was.sh"
            ]
        );
        assert_eq!(
            git(&checkout, &["show", &format!("{first}:run.sh")]).unwrap(),
            "echo changed"
        );
        assert_eq!(git(&checkout, &["ls-files", "-s"]).unwrap(), before);

        git(&checkout, &["update-index", "--chmod=-x", "was.sh"]).unwrap();
        assert!(modes(&tree()).contains(&"644 was.sh".into()));
    }

    #[test]
    fn a_link_stays_a_link_where_it_is_a_text_file_on_the_disk() {
        let (_scratch, checkout, spool, _) = repository();
        git(&checkout, &["config", "core.symlinks", "false"]).unwrap();
        let link = |name: &str, target: &str| {
            fs::write(checkout.join(name), target).unwrap();
            let object = output(
                command(&checkout)
                    .args(["hash-object", "-w", "--no-filters"])
                    .arg(name),
            )
            .unwrap();
            let entry = format!("120000,{object},{name}");
            git(&checkout, &["update-index", "--add", "--cacheinfo", &entry]).unwrap();
        };
        link("committed", "source.txt");
        git(
            &checkout,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "link",
            ],
        )
        .unwrap();
        link("staged", "source.txt");

        let tree = snapshot(&checkout, "test".into(), &spool, 0, false)
            .unwrap()
            .tree_hash;
        let listed = git(&checkout, &["ls-tree", "-r", &tree]).unwrap();
        for name in ["committed", "staged"] {
            let line = listed.lines().find(|line| line.ends_with(name)).unwrap();
            assert!(line.starts_with("120000 blob "), "{line}");
        }
    }
}
