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
