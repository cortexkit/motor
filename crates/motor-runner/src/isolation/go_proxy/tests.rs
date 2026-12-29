use super::*;
use crate::workspace;
use cortexkit_test_support::ScratchDir;
use std::{fs, os::unix::fs::symlink, sync::Arc, time::Duration};

mod isolated;

fn write_tree(repo: &Path) -> String {
    workspace::git(repo, &["init", "--quiet"]).unwrap();
    workspace::git(repo, &["add", "--", "."]).unwrap();
    workspace::git(repo, &["write-tree"]).unwrap()
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

#[test]
fn file_proxy_url_escapes_job_home_and_list_separators() {
    let home = Path::new("/job/höme #%,?|");
    let value = file_proxy_url(home).unwrap();
    assert_eq!(value, "file:///job/h%C3%B6me%20%23%25%2C%3F%7C/go-proxy");
    assert_eq!(
        url::Url::parse(&value).unwrap().to_file_path().unwrap(),
        home.join("go-proxy")
    );
    assert!(file_proxy_url(Path::new("relative/home")).is_err());
}

#[test]
fn trusted_snapshot_cwd_and_vendor_choose_off_without_preparing_other_modules() {
    let repo = ScratchDir::new("linux-go-snapshot");
    let home = ScratchDir::new("linux-go-home");
    let repo = repo.path();
    let home = home.path();
    fs::create_dir_all(repo.join("nested/vendor")).unwrap();
    let pinned_requirement = "go 1.17\nrequire github.com/motor/test v1.0.0\n";
    fs::write(
        repo.join("go.mod"),
        format!("module client.test/root\n{pinned_requirement}"),
    )
    .unwrap();
    fs::write(
        repo.join("nested/go.mod"),
        format!("module client.test/nested\n{pinned_requirement}"),
    )
    .unwrap();
    fs::write(repo.join("nested/vendor/modules.txt"), "vendor marker").unwrap();
    let tree = write_tree(repo);
    fs::remove_dir_all(repo.join("nested/vendor")).unwrap();
    fs::write(repo.join("nested/go.mod"), "not a manifest").unwrap();

    let objects = repo.join(".git");
    let mut warnings = Vec::new();
    for (cwd, warns) in [("nested", false), ("", true)] {
        let exposed = GoSnapshot::new(host(&objects), Path::new(cwd), deadline())
            .prepare(&tree, home, Path::new("/motor-home"), &mut warnings)
            .unwrap();
        assert_eq!(exposed, "off");
        assert_eq!(warnings.len(), usize::from(warns));
        assert!(fs::read_dir(home).unwrap().next().is_none());
    }
    assert!(warnings[0].starts_with("warning: Go proxy preparation incomplete: "));
    assert_eq!(warnings[0].lines().count(), 1);
}

#[test]
fn cancelling_linux_go_preparation_or_expiring_setup_is_fatal() {
    let home = ScratchDir::new("linux-go-stopped");
    let setup = Arc::new(setup_control::SetupControl::new());
    setup.stop(setup_control::StopReason::JobEnded);
    for (scope, deadline, kind) in [
        (setup, deadline(), io::ErrorKind::Interrupted),
        (
            Arc::new(setup_control::SetupControl::new()),
            Instant::now(),
            io::ErrorKind::TimedOut,
        ),
    ] {
        let mut warnings = Vec::new();
        let error = setup_control::scope(scope, || {
            GoSnapshot::new(host(home.path()), Path::new(""), deadline).prepare(
                "",
                home.path(),
                Path::new("/motor-home"),
                &mut warnings,
            )
        })
        .unwrap_err();
        assert_eq!(error.kind(), kind);
        assert!(warnings.is_empty());
        assert!(fs::read_dir(home.path()).unwrap().next().is_none());
    }
}

#[test]
fn linux_go_preparation_refuses_existing_proxy_even_if_it_is_a_dangling_link() {
    let home = ScratchDir::new("linux-go-occupied");
    let proxy = home.path().join("go-proxy");
    symlink("nowhere", &proxy).unwrap();
    let mut warnings = Vec::new();
    let error = GoSnapshot::new(host(home.path()), Path::new(""), deadline())
        .prepare("", home.path(), Path::new("/motor-home"), &mut warnings)
        .unwrap_err();
    assert_eq!(error.to_string(), "unsafe Go proxy staging");
    assert!(warnings.is_empty());
    assert_eq!(fs::read_link(proxy).unwrap(), Path::new("nowhere"));
}
