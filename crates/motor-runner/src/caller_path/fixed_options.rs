//! Startup checks of the options that turn on fixed checkout paths.
use std::{collections::BTreeSet, io};

/// Whether `subject` names an account that may appear in a checkout path:
/// `acct:` or `org:` and a 26-character Crockford base32 identity. The path
/// component is built from it, so nothing else is accepted.
pub(crate) fn valid_account(subject: &str) -> bool {
    subject
        .strip_prefix("acct:")
        .or_else(|| subject.strip_prefix("org:"))
        .is_some_and(|id| {
            id.len() == 26
                && id.bytes().all(|b| {
                    matches!(b, b'0'..=b'9' | b'A'..=b'H' | b'J'..=b'K' | b'M'..=b'N' | b'P'..=b'T' | b'V'..=b'Z')
                })
        })
}

/// With `account_per_job` (the Boat profile) the subject may be missing: one
/// image serves every account there, and each job's verified lease names its
/// own. Every other runner serves the account it was started for and must name
/// it here.
pub(crate) fn check(
    repositories: &[String],
    account_subject: Option<&str>,
    account_per_job: bool,
    isolate_jobs: bool,
) -> io::Result<()> {
    if repositories.is_empty() {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    for root in repositories {
        if (root != "*" && !root.starts_with('/'))
            || root.chars().any(char::is_whitespace)
            || !seen.insert(root)
            || (root == "*" && repositories.len() != 1)
        {
            return Err(io::Error::other(
                "--fixed-path-repository requires distinct absolute roots without whitespace, or * alone",
            ));
        }
    }
    if !account_subject.map_or(account_per_job, valid_account) {
        return Err(io::Error::other(
            "--fixed-path-repository requires --account-subject with an acct: or org: Crockford base32 identity",
        ));
    }
    if !isolate_jobs {
        return Err(io::Error::other(
            "--fixed-path-repository requires job isolation",
        ));
    }
    Ok(())
}
