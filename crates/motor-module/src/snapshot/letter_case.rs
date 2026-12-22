use super::{command, output_bytes, Index};
use std::{
    collections::HashMap,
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
    let mut child = command(path)
        .env("GIT_INDEX_FILE", &index.0)
        .args(["update-index", "-z", "--index-info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&removals)?;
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
    use std::fs;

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
}
