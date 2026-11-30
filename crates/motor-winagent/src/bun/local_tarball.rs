use super::{Refusal, RefusalKind, refuse};
use std::path::PathBuf;

pub(super) fn has_suffix(path: &str) -> bool {
    path.ends_with(".tgz") || path.ends_with(".tar.gz")
}

/// Normalize a lockfile path without ever stepping above its project directory.
pub fn local_tarball_path(path: &str) -> Option<PathBuf> {
    if !has_suffix(path) || path.starts_with('/') || path.contains([':', '\\']) {
        return None;
    }
    let mut relative = PathBuf::new();
    for part in path.split('/') {
        match part {
            "" | "." => (),
            ".." if relative.pop() => (),
            ".." => return None,
            name if !super::is_node_modules(name.as_ref()) => {
                crate::validate_component(name).ok()?;
                relative.push(name);
            }
            _ => return None,
        }
    }
    Some(relative)
}

pub(super) fn refusal(kind: RefusalKind, project: &str, name: &str) -> Refusal {
    let mut refusal = refuse(kind, project, name, "");
    refusal.registry_origin = Box::default();
    refusal
}

pub(super) fn unsupported(project: &str, name: &str, resolution: &str) -> Refusal {
    let detail = if resolution.starts_with("github:") {
        "GitHub dependency source"
    } else if ["git:", "git+", "git@", "ssh:"]
        .iter()
        .any(|prefix| resolution.starts_with(prefix))
    {
        "Git dependency source"
    } else if resolution.starts_with("https://") || resolution.starts_with("http://") {
        "remote URL dependency source"
    } else if has_suffix(resolution) {
        "local tarball must be a relative path inside the Bun project"
    } else {
        "unrecognized dependency source"
    };
    refusal(RefusalKind::BunSourceUnsupported, project, name).detail(detail)
}

pub(super) fn verified_bytes(
    project: &str,
    directory: &std::path::Path,
    package: &super::Package,
    path: &str,
) -> Result<Vec<u8>, Refusal> {
    let source_error = || {
        refusal(RefusalKind::BunSourceUnsupported, project, &package.name)
            .detail("local tarball must be a bounded regular file inside the Bun project")
    };
    let relative = local_tarball_path(path).ok_or_else(source_error)?;
    let bytes = super::read_bounded(&directory.join(relative), super::MAX_BLOB_BYTES)
        .map_err(|_| source_error())?;
    if !package.integrity.verify(&bytes) {
        return Err(
            refusal(RefusalKind::BunIntegrityMismatch, project, &package.name)
                .detail("local tarball does not match the SHA-512 integrity in bun.lock"),
        );
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::{LockedPackage, read_lock};
    use serde_json::{Value, json};

    const SHA512: &str = "sha512-b2qjtCHGTSz6QFl3fjCPVFErwrxDJSIoG5VxXIb9i+ccE2VEG+/pSZSB2ncwdrT9wiZ7Er6xnMJStYlcKwvQ7w==";

    fn read(row: Value) -> Result<Vec<LockedPackage>, Refusal> {
        read_lock(
            "m/project",
            &json!({
                "lockfileVersion": 2,
                "workspaces": {"": {"dependencies": {"alias": "file:inputs/local.tgz"}}},
                "packages": {"alias": row},
            })
            .to_string(),
        )
    }

    #[test]
    fn parses_three_element_local_lock_row_and_normalizes_inside_project() {
        for path in [
            "inputs/local.tgz",
            "./inputs/../inputs/local.tar.gz",
            "1.2.3.tgz",
        ] {
            let rows =
                read(json!([format!("@scope/dep@{path}"), {"bin": "cli.js"}, SHA512])).unwrap();
            let row = &rows[0];
            assert_eq!(row.package.placement, "alias");
            assert_eq!(row.package.local_tarball(), Some(path));
            assert!(row.package.windows);
            assert_eq!(row.package.bins, ["cli.js"]);
            assert!(row.url.is_empty());
        }
        assert_eq!(
            local_tarball_path("./inputs/../inputs/local.tar.gz"),
            Some(PathBuf::from("inputs/local.tar.gz"))
        );
        let rows = read(json!(["dep@1.2.3-pre.tgz", "", {}, SHA512])).unwrap();
        assert!(rows[0].package.local_tarball().is_none());
    }

    #[test]
    fn refuses_unsupported_tarball_paths_and_source_forms() {
        for (path, description) in [
            ("a/../../project/local.tgz", "local tarball"),
            ("/root/local.tgz", "local tarball"),
            ("//server/share/local.tgz", "local tarball"),
            ("C:/inputs/local.tgz", "local tarball"),
            (r"inputs\local.tgz", "local tarball"),
            ("node_modules/local.tgz", "local tarball"),
            ("inputs/local.tar", "unrecognized dependency source"),
            ("git+https://example.test/dep.tgz", "Git dependency source"),
            ("github:org/dep", "GitHub dependency source"),
            (
                "https://example.test/dep.tgz",
                "remote URL dependency source",
            ),
        ] {
            let error = read(json!([format!("dep@{path}"), {}, SHA512])).unwrap_err();
            assert_eq!(error.kind, RefusalKind::BunSourceUnsupported, "{path}");
            assert!(error.to_string().contains(description), "{error}");
        }
        let error = read(json!([
            "dep@inputs/dep.tgz",
            "https://example.test/dep.tgz",
            {},
            SHA512
        ]))
        .unwrap_err();
        assert_eq!(error.kind, RefusalKind::BunSourceUnsupported);
        assert!(error.detail.contains("URL field"));
    }

    #[test]
    fn requires_sha512_on_local_tarball_rows() {
        for row in [
            json!(["dep@inputs/dep.tgz", {}]),
            json!([
                "dep@inputs/dep.tgz",
                {},
                "sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ="
            ]),
        ] {
            let error = read(row).unwrap_err();
            assert_eq!(error.kind, RefusalKind::BunIntegrityMissing);
        }
    }
}
