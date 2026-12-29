use super::{check_untracked_content, git, tests::repository, Failure, GIT_COMMANDS};
use std::{fs, path::Path};

const FIRST_COMMIT: &str =
    "this branch has no commits. Make a first commit before starting a remote build.";

fn init_unborn(checkout: &Path) {
    fs::create_dir(checkout).unwrap();
    git(checkout, &["init", "-q", "-b", "first-commit"]).unwrap();
}

fn assert_first_commit(failure: Failure, label: &str) {
    assert_eq!(failure.tree_hash, None);
    assert_eq!(failure.check, format!("{label}: {FIRST_COMMIT}"));
}

#[test]
fn unborn_main_checkout_names_the_remedy() {
    let (scratch, _, spool, _) = repository();
    let checkout = scratch.join("empty-main");
    init_unborn(&checkout);

    let failure = check_untracked_content([checkout.as_path()].into_iter(), &spool).unwrap_err();
    assert_first_commit(failure, "main checkout empty-main");
}

#[test]
fn unborn_sibling_checkout_escapes_and_bounds_its_numbered_label() {
    let (scratch, main, spool, _) = repository();
    let other = scratch.join("other");
    git(
        main.as_path(),
        &["worktree", "add", "--detach", other.to_str().unwrap()],
    )
    .unwrap();
    let name = format!("sibling{}", "\u{202e}".repeat(30));
    let sibling = scratch.join(&name);
    init_unborn(&sibling);

    let failure = check_untracked_content(
        [main.as_path(), other.as_path(), sibling.as_path()].into_iter(),
        &spool,
    )
    .unwrap_err();
    assert_eq!(failure.tree_hash, None);
    assert!(
        failure
            .check
            .starts_with(r"sibling checkout #2 sibling\u{202e}"),
        "{}",
        failure.check
    );
    assert!(
        failure.check.ends_with(&format!("…: {FIRST_COMMIT}")),
        "{}",
        failure.check
    );
    assert!(
        !failure
            .check
            .contains(main.parent().unwrap().to_str().unwrap()),
        "{}",
        failure.check
    );
    assert!(!failure.check.contains('\u{202e}'), "{}", failure.check);
}

#[test]
fn unborn_checkout_is_diagnosed_with_a_file_named_head() {
    let (scratch, _, spool, _) = repository();
    let checkout = scratch.join("empty-main");
    init_unborn(&checkout);
    fs::write(checkout.join("HEAD"), "not a Git ref\n").unwrap();

    let check = || check_untracked_content([checkout.as_path()].into_iter(), &spool).unwrap_err();
    assert_first_commit(check(), "main checkout empty-main");
    git(&checkout, &["add", "--", "HEAD"]).unwrap();
    assert_first_commit(check(), "main checkout empty-main");
}

#[test]
fn broken_and_nonlocal_refs_keep_the_existing_preflight_errors() {
    let (scratch, _, spool, _) = repository();
    let checkout = scratch.join("not-unborn");
    init_unborn(&checkout);

    let check = || check_untracked_content([checkout.as_path()].into_iter(), &spool).unwrap_err();
    let assert_rev_parse_error = || {
        let error = git(&checkout, &["rev-parse", "HEAD"]).unwrap_err();
        let failure = check();
        assert_eq!(failure.tree_hash, None);
        assert_eq!(
            failure.check,
            format!("cannot inspect untracked snapshot files: {error}")
        );
    };

    git(&checkout, &["symbolic-ref", "HEAD", "refs/tags/absent"]).unwrap();
    assert_rev_parse_error();

    git(
        &checkout,
        &["symbolic-ref", "HEAD", "refs/heads/first-commit"],
    )
    .unwrap();
    let branch = checkout.join(".git/refs/heads/first-commit");
    fs::write(&branch, "not an object id\n").unwrap();
    assert_rev_parse_error();

    fs::write(checkout.join(".git/HEAD"), "not a ref or object id\n").unwrap();
    assert_rev_parse_error();
}

#[test]
fn missing_object_keeps_the_existing_read_tree_error() {
    let (_scratch, checkout, spool, head) = repository();
    let branch = git(&checkout, &["symbolic-ref", "HEAD"]).unwrap();
    let missing = "1".repeat(head.len());
    fs::write(checkout.join(".git").join(branch), format!("{missing}\n")).unwrap();

    let error = git(&checkout, &["read-tree", &missing]).unwrap_err();
    let failure = check_untracked_content([checkout.as_path()].into_iter(), &spool).unwrap_err();
    assert_eq!(failure.tree_hash, None);
    assert_eq!(
        failure.check,
        format!("cannot inspect untracked snapshot files: {error}")
    );
}

#[test]
fn committed_checkout_needs_no_extra_probes_even_with_a_file_named_head() {
    let (_scratch, checkout, spool, _) = repository();
    let check = || {
        let before = GIT_COMMANDS.get();
        check_untracked_content([checkout.as_path()].into_iter(), &spool).unwrap();
        assert_eq!(GIT_COMMANDS.get() - before, 3);
    };
    check();

    fs::write(checkout.join("HEAD"), "not a Git ref\n").unwrap();
    check();
    git(&checkout, &["add", "--", "HEAD"]).unwrap();
    git(
        &checkout,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "track HEAD file",
        ],
    )
    .unwrap();
    check();
}
