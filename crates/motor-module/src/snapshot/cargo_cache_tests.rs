use super::*;
use cortexkit_test_support::ScratchDir;

#[test]
fn a_dependency_is_found_whatever_the_case_of_its_name() {
    let scratch = ScratchDir::new("motor-cargo-cache-case");
    let home = scratch.join("cargo");
    // Cargo writes an address on GitHub in lower case before it names the folder.
    let folder = home.join("git/db/shared-lib-0123456789abcdef");
    fs::create_dir_all(&folder).unwrap();
    git(&folder, &["init", "-q", "--bare"]).unwrap();
    let tree = git(&folder, &["write-tree"]).unwrap();
    let commit = output(command(&folder).envs(SNAPSHOT_IDENTITY).args([
        "commit-tree",
        &tree,
        "-m",
        "locked",
    ]))
    .unwrap();
    let url = "ssh://git@github.com/Acme/Shared-Lib.git";
    let other = "1".repeat(40);
    let sources = BTreeMap::from([(url.to_owned(), vec![commit.clone(), other.clone()])]);
    let found = cached_commits(&home, &sources);
    assert_eq!(found[&(url, commit.as_str())].repository, folder);
    // The commit decides, not the name alone.
    assert!(!found.contains_key(&(url, other.as_str())));
}

#[test]
fn a_dependency_with_missing_files_is_named() {
    let scratch = ScratchDir::new("motor-cargo-cache-incomplete");
    let (home, spool) = (scratch.join("cargo"), scratch.join("spool"));
    let folder = home.join("git/db/shared-lib-0123456789abcdef");
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir(&spool).unwrap();
    git(&folder, &["init", "-q", "--bare"]).unwrap();
    // A commit whose folder never arrived.
    let text = format!(
        "tree {}\nauthor A <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\nlocked\n",
        "1".repeat(40)
    );
    fs::write(folder.join("commit"), text).unwrap();
    let hash = ["hash-object", "--literally", "-w", "-t", "commit", "commit"];
    let commit = git(&folder, &hash).unwrap();
    let url = "https://example.invalid/shared-lib.git";
    let sources = BTreeMap::from([(url.to_owned(), vec![commit.clone()])]);
    let error = dependency_bundles(
        &sources,
        Some(&[]),
        false,
        &home,
        &crate::git_dependency_cache::Cache::new(&scratch.join("state")),
        &spool,
        &mut Vec::new(),
        Uuid::nil(),
        false,
    )
    .unwrap_err();
    // Only this error's text reaches the person whose job is refused.
    assert!(error
        .get_ref()
        .unwrap()
        .is::<crate::git_dependency_cache::FetchFailure>());
    let text = error.to_string();
    assert!(
        text.contains(&format!("{url} at {commit} can't be read")),
        "{text}"
    );
    assert!(text.contains("cargo fetch"), "{text}");
}
