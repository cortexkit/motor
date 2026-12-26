//! Deleting the data of accounts that an older version removed.
//!
//! Older versions kept one long-lived VM per account. Removing an account
//! moved its disk and records to `removed/<name>-<unix seconds>` under the
//! storage root and deleted them days later. Nothing creates such folders
//! now; this deletes the ones that are left.
use crate::Result;
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};

/// How long removed data waits before it is deleted. The public privacy page
/// promises that a departed customer's disk is deleted within 30 days of the
/// account closing.
pub const QUARANTINE_S: u64 = 7 * 24 * 60 * 60;

/// Deletes the folders at least `QUARANTINE_S` old, judged by the removal time
/// in their name, and returns them. A removal that never moved the account's
/// data is kept and reported: its saved records are the only trace of data
/// that is still in place.
pub fn purge(root: &Path, now_s: u64) -> Result<Vec<PathBuf>> {
    let removed = root.join("removed");
    let entries = match fs::read_dir(&removed) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut purged = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if !fs::symlink_metadata(&path)?.is_dir() {
            continue;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let Some((account, removed_at)) = name.rsplit_once('-') else {
            continue;
        };
        let Ok(removed_at) = removed_at.parse::<u64>() else {
            continue;
        };
        if account.is_empty() || now_s.saturating_sub(removed_at) < QUARANTINE_S {
            continue;
        }
        let home = root.join("tenants").join(account);
        if !path.join("complete").exists() && !path.join("home").exists() && home.exists() {
            eprintln!(
                "{account}: removal at {removed_at} never moved its data, which is still at {}",
                home.display()
            );
            continue;
        }
        fs::remove_dir_all(&path)?;
        eprintln!(
            "{account}: deleted the data removed at {removed_at}: {}",
            path.display()
        );
        purged.push(path);
    }
    if !purged.is_empty() {
        File::open(&removed)?.sync_all()?;
    }
    Ok(purged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_deletes_only_finished_removals_at_least_seven_days_old() {
        let root = cortexkit_test_support::ScratchDir::new("removal-purge");
        let removed = root.join("removed");
        assert!(purge(root.path(), QUARANTINE_S).unwrap().is_empty());
        for folder in ["a-1000/home", "b-1000", "c-1001/home", "manual", "d-1000"] {
            fs::create_dir_all(removed.join(folder)).unwrap();
        }
        // `b` had no data to move; the data of `d` never moved.
        fs::write(removed.join("b-1000/complete"), "1\n").unwrap();
        fs::create_dir_all(root.join("tenants/d")).unwrap();
        fs::write(removed.join("notes-1"), "keep").unwrap();
        assert!(purge(root.path(), 999 + QUARANTINE_S).unwrap().is_empty());
        let mut purged = purge(root.path(), 1000 + QUARANTINE_S).unwrap();
        purged.sort();
        assert_eq!(purged, [removed.join("a-1000"), removed.join("b-1000")]);
        for kept in ["c-1001/home", "manual", "d-1000", "notes-1"] {
            assert!(removed.join(kept).exists(), "{kept}");
        }
        assert!(root.join("tenants/d").exists());
    }
}
