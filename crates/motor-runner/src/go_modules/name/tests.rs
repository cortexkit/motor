use super::escape_pin;

#[test]
fn accepts_go_path_major_conventions() {
    for (path, version) in [
        ("golang.org/x/net", "v0.21.0"),
        ("github.com/Owner/repo", "v1.2.3"),
        ("github.com/Owner/repo", "v2.3.4+incompatible"),
        ("github.com/Owner/repo/v2", "v2.3.4-rc.1"),
        ("github.com/Owner/repo/v25", "v25.3.4"),
        ("github.com/Owner/repo/v", "v1.2.3"),
        ("github.com/Owner/repo/v2beta", "v1.2.3"),
        ("github.com/Owner/repo.v2", "v1.2.3"),
        ("gopkg.in/yaml.v0", "v0.3.4"),
        ("gopkg.in/yaml.v2", "v2.3.4"),
        ("gopkg.in/yaml.v2-unstable", "v2.3.4"),
        ("gopkg.in/check.v1", "v0.0.0-20161208181325-20d25e280405"),
        (
            "gopkg.in/check.v1-unstable",
            "v0.0.0-20161208181325-20d25e280405",
        ),
    ] {
        assert!(escape_pin(path, version).is_some(), "{path}@{version}");
    }
}

#[test]
fn rejects_malformed_or_mismatched_go_path_majors() {
    for (path, version) in [
        ("github.com/Owner/repo", "v2.3.4"),
        ("GitHub.com/Owner/repo", "v1.2.3"),
        ("github.com/Owner/repo/v2", "v1.2.3"),
        ("github.com/Owner/repo/v2", "v3.2.1+incompatible"),
        ("github.com/Owner/repo/v0", "v0.2.3"),
        ("github.com/Owner/repo/v1", "v1.2.3"),
        ("github.com/Owner/repo/v02", "v2.3.4"),
        ("github.com/Owner/repo/v2.0", "v2.3.4"),
        ("gopkg.in/yaml", "v1.2.3"),
        ("gopkg.in/yaml.v0-unstable", "v0.3.4"),
        ("gopkg.in/yaml.v02", "v2.3.4"),
        ("gopkg.in/yaml.v2-unstable", "v1.2.3"),
        ("gopkg.in/yaml.v1", "v0.1.0"),
        ("gopkg.in/yaml.v2", "v0.0.0-20240102123456-0123456789ab"),
    ] {
        assert!(escape_pin(path, version).is_none(), "{path}@{version}");
    }
}

#[test]
fn bounds_escaped_module_path_segments() {
    let prefix = format!("github.com/{}/", "A".repeat(127));
    let fits = format!("{prefix}{}x", "B".repeat(127));
    let escaped = escape_pin(&fits, "v1.0.0").unwrap();
    assert_eq!(escaped.path.rsplit('/').next().unwrap().len(), 255);
    let too_long = format!("github.com/{}/repo", "A".repeat(128));
    assert!(escape_pin(&too_long, "v1.0.0").is_none());
}

#[test]
fn bounds_escaped_version_with_info_extension() {
    let path = "github.com/Owner/repo";
    let fits = format!("v1.0.0-{}x", "A".repeat(121));
    let escaped = escape_pin(path, &fits).unwrap();
    assert_eq!(format!("{}.info", escaped.version).len(), 255);
    let too_long = format!("v1.0.0-{}", "A".repeat(122));
    assert!(escape_pin(path, &too_long).is_none());
}

#[test]
fn bounds_escaped_relative_proxy_path_with_info_extension() {
    let prefix = format!("github.com/{}/{}/", "A".repeat(125), "b".repeat(250));
    let fits = format!("{prefix}{}c", "c".repeat(239));
    let escaped = escape_pin(&fits, "v1.0.0").unwrap();
    assert_eq!(
        format!("{}/@v/{}.info", escaped.path, escaped.version).len(),
        768
    );
    let too_long = format!("{prefix}{}C", "c".repeat(239));
    assert!(escape_pin(&too_long, "v1.0.0").is_none());
}
