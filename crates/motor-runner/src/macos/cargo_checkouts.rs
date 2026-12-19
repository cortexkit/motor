//! Chooses which Git checkouts from the runner's shared Cargo home a job needs.
//!
//! The shared Cargo home keeps a checkout of every Git dependency any job has
//! fetched, which grows into hundreds of thousands of files. A job only needs
//! the checkouts its own Cargo graphs use, so staging clones just those. The
//! list comes from `cargo metadata`, which reads manifests the job controls, so
//! every path it reports is checked before it can name a runner directory.
use crate::storage::invalid;
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io,
    path::{Component, Path, PathBuf},
};

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    source: Option<String>,
    manifest_path: String,
}

/// Returns the checkout directories, relative to `cargo_home` and always of the
/// form `git/checkouts/<checkout>/<revision>`, that hold the Git packages of
/// one `cargo metadata --format-version 1` document.
///
/// `cargo_home` must be the canonical Cargo home the metadata was produced
/// with. A package's manifest path is used only when it is absolute, has no
/// `.` or `..` parts, and lies strictly inside such a checkout directory;
/// every other path is ignored, so the result never names anything outside
/// `git/checkouts`. A document that cannot be parsed is an error.
pub(super) fn git_checkouts(metadata: &[u8], cargo_home: &Path) -> io::Result<BTreeSet<PathBuf>> {
    let metadata: Metadata = serde_json::from_slice(metadata).map_err(invalid)?;
    Ok(metadata
        .packages
        .iter()
        .filter(|package| {
            package
                .source
                .as_deref()
                .is_some_and(|source| source.starts_with("git+"))
        })
        .filter_map(|package| checkout_directory(Path::new(&package.manifest_path), cargo_home))
        .collect())
}

fn checkout_directory(manifest: &Path, cargo_home: &Path) -> Option<PathBuf> {
    // `Path::components` drops interior `.` parts but keeps `..`, so refuse any
    // part that is not a plain name before comparing prefixes.
    if !manifest.is_absolute()
        || manifest
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return None;
    }
    let mut parts = manifest.strip_prefix(cargo_home).ok()?.components();
    let mut name = || match parts.next() {
        Some(Component::Normal(name)) if !name.as_encoded_bytes().contains(&0) => Some(name),
        _ => None,
    };
    let (git, checkouts, checkout, revision) = (name()?, name()?, name()?, name()?);
    // The manifest must lie inside the revision directory, never be it.
    name()?;
    (git == "git" && checkouts == "checkouts")
        .then(|| Path::new("git/checkouts").join(checkout).join(revision))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/state/prep-cargo";

    fn document(packages: &[(Option<&str>, &str)]) -> Vec<u8> {
        let packages: Vec<_> = packages
            .iter()
            .map(|(source, manifest)| {
                serde_json::json!({
                    "name": "demo",
                    "version": "0.1.0",
                    "source": source,
                    "manifest_path": manifest,
                })
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "packages": packages,
            "workspace_members": [],
            "version": 1,
        }))
        .unwrap()
    }

    fn select(packages: &[(Option<&str>, &str)]) -> Vec<String> {
        git_checkouts(&document(packages), Path::new(HOME))
            .unwrap()
            .into_iter()
            .map(|path| path.to_str().unwrap().to_owned())
            .collect()
    }

    const GIT: Option<&str> = Some("git+https://example.invalid/dep?rev=abc#abcdef0");

    #[test]
    fn git_packages_select_their_revision_directory() {
        assert_eq!(
            select(&[
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/Cargo.toml"
                ),
                // A workspace member in a subdirectory of the same checkout.
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/other-3c4d/1234567/crates/inner/Cargo.toml"
                ),
            ]),
            [
                "git/checkouts/dep-1a2b/abcdef0",
                "git/checkouts/other-3c4d/1234567"
            ]
        );
    }

    #[test]
    fn registry_and_path_packages_are_ignored() {
        assert_eq!(
            select(&[
                (
                    Some("registry+https://github.com/rust-lang/crates.io-index"),
                    "/state/prep-cargo/registry/src/index.crates.io-6f17d22bba15001f/serde-1.0.0/Cargo.toml",
                ),
                (
                    Some("sparse+https://index.crates.io/"),
                    "/state/prep-cargo/git/checkouts/looks-like/git/Cargo.toml",
                ),
                (None, "/workspace/Cargo.toml"),
                // A path package inside the checkout area is still not a Git package.
                (None, "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/Cargo.toml"),
            ]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn duplicates_are_merged() {
        assert_eq!(
            select(&[
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/Cargo.toml"
                ),
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/a/Cargo.toml"
                ),
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/b/Cargo.toml"
                ),
            ]),
            ["git/checkouts/dep-1a2b/abcdef0"]
        );
    }

    #[test]
    fn nested_roots_combine_into_one_set() {
        let home = Path::new(HOME);
        let mut all = BTreeSet::new();
        for packages in [
            &[
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/Cargo.toml",
                ),
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/dep-1a2b/fedcba9/Cargo.toml",
                ),
            ][..],
            &[
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/Cargo.toml",
                ),
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/tool-9f8e/7654321/Cargo.toml",
                ),
            ][..],
        ] {
            all.extend(git_checkouts(&document(packages), home).unwrap());
        }
        assert_eq!(
            all,
            BTreeSet::from(
                [
                    "git/checkouts/dep-1a2b/abcdef0",
                    "git/checkouts/dep-1a2b/fedcba9",
                    "git/checkouts/tool-9f8e/7654321",
                ]
                .map(PathBuf::from)
            )
        );
    }

    #[test]
    fn deeper_manifests_select_only_the_revision_directory() {
        assert_eq!(
            select(&[(
                GIT,
                "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/x/y/z/Cargo.toml"
            )]),
            ["git/checkouts/dep-1a2b/abcdef0"]
        );
    }

    #[test]
    fn unsafe_or_misplaced_paths_are_refused() {
        for manifest in [
            // Outside the Cargo home, or only sharing a name prefix with it.
            "/etc/Cargo.toml",
            "/state/prep-cargo-other/git/checkouts/dep/abcdef0/Cargo.toml",
            "/state/git/checkouts/dep/abcdef0/Cargo.toml",
            // Not absolute.
            "state/prep-cargo/git/checkouts/dep/abcdef0/Cargo.toml",
            "git/checkouts/dep/abcdef0/Cargo.toml",
            // Parent-directory parts anywhere, including ones that would
            // still resolve inside a checkout.
            "/state/prep-cargo/git/checkouts/../../../etc/x/Cargo.toml",
            "/state/prep-cargo/git/checkouts/dep/../dep/abcdef0/Cargo.toml",
            "/state/prep-cargo/git/checkouts/dep/abcdef0/../../../db/x/Cargo.toml",
            "/state/prep-cargo/git/checkouts/../checkouts/dep/abcdef0/Cargo.toml",
            "/state/../state/prep-cargo/git/checkouts/dep/abcdef0/Cargo.toml",
            "/state/prep-cargo/git/checkouts/../../Cargo.toml",
            // Shallower than `<checkout>/<revision>/<manifest>`.
            "/state/prep-cargo/git/checkouts/dep/Cargo.toml",
            "/state/prep-cargo/git/checkouts/dep",
            "/state/prep-cargo/git/checkouts/Cargo.toml",
            "/state/prep-cargo/git/checkouts",
            "/state/prep-cargo/git/checkouts/dep/abcdef0",
            "/state/prep-cargo/git/checkouts/dep/abcdef0/",
            "/state/prep-cargo",
            // Other parts of the Cargo home.
            "/state/prep-cargo/git/db/dep-1a2b/abcdef0/Cargo.toml",
            "/state/prep-cargo/git/db/dep-1a2b/x/y/Cargo.toml",
            "/state/prep-cargo/registry/checkouts/dep/abcdef0/Cargo.toml",
            "/state/prep-cargo/other/checkouts/dep/abcdef0/Cargo.toml",
            // Names Cargo never writes and the directory helpers cannot open.
            "/state/prep-cargo/git/checkouts/de\0p/abcdef0/Cargo.toml",
            "",
        ] {
            assert_eq!(
                select(&[(GIT, manifest)]),
                Vec::<String>::new(),
                "{manifest:?}"
            );
        }
    }

    #[test]
    fn refused_paths_do_not_hide_valid_ones() {
        assert_eq!(
            select(&[
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/../../../etc/x/Cargo.toml"
                ),
                (
                    GIT,
                    "/state/prep-cargo/git/checkouts/dep-1a2b/abcdef0/Cargo.toml"
                ),
                (GIT, "/state/prep-cargo/git/db/dep-1a2b/abcdef0/Cargo.toml"),
            ]),
            ["git/checkouts/dep-1a2b/abcdef0"]
        );
    }

    #[test]
    fn unreadable_documents_are_errors() {
        for document in [
            &b"not json"[..],
            b"{}",
            b"{\"packages\":[{\"source\":null}]}",
        ] {
            assert!(git_checkouts(document, Path::new(HOME)).is_err());
        }
    }
}
