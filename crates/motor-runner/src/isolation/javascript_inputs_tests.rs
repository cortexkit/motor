use super::*;
use cortexkit_test_support::ScratchDir;
use std::os::unix::fs::symlink;

fn write(checkout: &Path, path: &str, text: &str) {
    let path = checkout.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn tracked(checkout: &Path) -> JavascriptTree {
    checked(Command::new("git").args(["init", "-q"]).arg(checkout)).unwrap();
    checked(
        Command::new("git")
            .arg("-C")
            .arg(checkout)
            .args(["add", "-f", "."]),
    )
    .unwrap();
    let tree = workspace::git(checkout, &["write-tree"]).unwrap();
    javascript_tracked_tree(checkout, &tree).unwrap()
}

/// The install key of the project in `directory`.
fn key(checkout: &Path, directory: &str) -> io::Result<String> {
    let tracked = tracked(checkout);
    let found = discover_javascript_installs(&tracked.paths);
    let install = found
        .installs
        .iter()
        .find(|install| install.directory == Path::new(directory))
        .unwrap();
    javascript_cache_key(checkout, "repository", &tracked, install, b"v1", b"v1")
}

/// Checks that a change of `file` alone gives the project in `directory` another
/// key, or none if `counts` is false.
fn check(checkout: &Path, directory: &str, file: &str, counts: bool) {
    let before = key(checkout, directory).unwrap();
    let text = fs::read_to_string(checkout.join(file)).unwrap();
    fs::write(checkout.join(file), format!("{text} ")).unwrap();
    let changed = key(checkout, directory).unwrap() != before;
    assert_eq!(changed, counts, "{file} for {directory:?}");
    fs::write(checkout.join(file), text).unwrap();
    assert_eq!(key(checkout, directory).unwrap(), before);
}

/// The lockfile names a patch but not its content, so whoever edits a patch
/// would get the package with the old one.
#[test]
fn a_changed_bun_patch_gives_another_install_key() {
    let scratch = ScratchDir::new("js-patch-key");
    let manifest = |patch: &str| {
        serde_json::json!({
            "workspaces": ["packages/*"],
            "patchedDependencies": {"dep@1.0.0": patch},
        })
        .to_string()
    };
    write(&scratch, "package.json", &manifest("patches/dep.patch"));
    write(&scratch, "bun.lock", "lock");
    write(&scratch, "patches/dep.patch", "one");
    write(&scratch, "patches/unused.patch", "one");
    // A member with a lockfile of its own is patched as the workspace says. What
    // a member itself names is ignored by Bun, so it may be missing.
    write(
        &scratch,
        "packages/a/package.json",
        &manifest("nowhere.patch"),
    );
    write(&scratch, "packages/b/package.json", "{}");
    write(&scratch, "packages/b/bun.lock", "lock");
    check(&scratch, "", "patches/dep.patch", true);
    check(&scratch, "", "patches/unused.patch", false);
    check(&scratch, "packages/b", "patches/dep.patch", true);

    write(&scratch, "package.json", &manifest("patches/missing.patch"));
    let error = key(&scratch, "").unwrap_err();
    assert!(is_javascript_install_failure(&error), "{error}");
    assert!(
        error.to_string().contains("patches/missing.patch"),
        "{error}"
    );
}

/// Motor doesn't read a `package.yaml`, so any file can be a dependency of it.
#[test]
fn a_pnpm_member_that_motor_cannot_read_ties_the_install_to_the_whole_tree() {
    let scratch = ScratchDir::new("js-unread-member");
    write(&scratch, "package.json", "{}");
    write(&scratch, "pnpm-lock.yaml", "lock");
    write(
        &scratch,
        "pnpm-workspace.yaml",
        "packages:\n  - packages/*\n",
    );
    write(&scratch, "docs/package.yaml", "name: docs");
    write(&scratch, "vendor/lib/index.js", "one");
    check(&scratch, "", "vendor/lib/index.js", false);
    write(&scratch, "packages/a/package.yaml", "name: a");
    check(&scratch, "", "vendor/lib/index.js", true);
}

#[test]
fn files_that_steer_a_manager_are_in_its_install_key() {
    let scratch = ScratchDir::new("js-steering-key");
    write(
        &scratch,
        ".npmrc",
        "git=./tools/git\n; see docs/notes.txt\n",
    );
    write(&scratch, "tools/git", "one");
    write(&scratch, "docs/notes.txt", "one");
    write(&scratch, "docs/other.txt", "one");
    write(
        &scratch,
        "shared/npmrc",
        "script-shell=\"../tools/shell\"\n",
    );
    write(&scratch, "tools/shell", "one");
    for (directory, lockfile) in [
        ("npm", "package-lock.json"),
        ("bun", "bun.lock"),
        ("pnpm", "pnpm-lock.yaml"),
    ] {
        write(&scratch, &format!("{directory}/package.json"), "{}");
        write(&scratch, &format!("{directory}/{lockfile}"), "lock");
        for file in [
            "npm-shrinkwrap.json",
            ".env.production",
            ".pnpmfile.cjs",
            "package.yaml",
            "member/pnpm-lock.yaml",
        ] {
            write(&scratch, &format!("{directory}/{file}"), "text");
        }
        symlink("../shared/npmrc", scratch.join(directory).join(".npmrc")).unwrap();
        // A setting's file, also behind a link, relative to it or the project.
        check(&scratch, directory, "tools/git", true);
        check(&scratch, directory, "shared/npmrc", true);
        check(&scratch, directory, "tools/shell", true);
        check(&scratch, directory, "docs/notes.txt", true);
        check(&scratch, directory, "docs/other.txt", false);
        // Each manager's own files, and not those of the others.
        for (file, manager) in [
            ("npm-shrinkwrap.json", "npm"),
            (".env.production", "bun"),
            (".pnpmfile.cjs", "pnpm"),
            ("package.yaml", "pnpm"),
            ("member/pnpm-lock.yaml", "pnpm"),
        ] {
            let counts = manager == directory;
            check(&scratch, directory, &format!("{directory}/{file}"), counts);
        }
    }
}
