use super::*;
use cortexkit_test_support::ScratchDir;

#[test]
fn a_folder_that_git_refuses_is_refused_with_gits_own_reason() {
    let scratch = ScratchDir::new("motor-validate-git-says");
    let folder = scratch.to_str().unwrap();
    git(&scratch, &["init", "-q"]).unwrap();
    validate(folder, folder, folder).unwrap();
    // Git reads the settings of a repository before anything else. Its error has the
    // same form as the one for a folder of another account, which a test can't make.
    fs::write(scratch.join(".git/config"), "[core\n").unwrap();
    let error = validate(folder, folder, folder).unwrap_err().to_string();
    assert!(
        error.starts_with("key has no repository toplevel (Git: fatal: bad config line 1"),
        "{error}"
    );
    assert_eq!(error.lines().count(), 1, "{error}");
}

#[test]
fn gits_reason_is_one_short_line() {
    let said = |text: &str| git_says(&io::Error::other(text.to_owned()));
    assert_eq!(
        said(concat!(
            "fatal: detected dubious ownership in repository at 'D:/zähler'\n",
            "To add an exception for this directory, call:\n"
        )),
        " (Git: fatal: detected dubious ownership in repository at 'D:/zähler')"
    );
    assert_eq!(said("\n  a\tb\u{1b}[31m\r\nmore"), " (Git: a b [31m)");
    assert_eq!(said(""), "");
    let long = said(&"ä".repeat(5_000));
    assert!(long.ends_with("...)"));
    assert!(long.chars().count() < 320);
}
