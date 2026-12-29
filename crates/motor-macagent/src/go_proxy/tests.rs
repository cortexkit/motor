use super::*;
use cortexkit_test_support::ScratchDir;
use std::{
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
};

#[test]
fn private_go_proxy_owned_by_the_job_retains_its_modes_and_readable_files() {
    let scratch = ScratchDir::new("guest-go-proxy-private");
    let share = scratch.join("cargo-home");
    let proxy = share.join("go-proxy");
    let module = proxy.join("github.com/!owner/pkg/@v");
    fs::create_dir_all(&module).unwrap();
    fs::set_permissions(&proxy, fs::Permissions::from_mode(0o700)).unwrap();
    let pin = module.join("v1.0.0.mod");
    fs::write(&pin, "module github.com/Owner/pkg\n").unwrap();
    fs::set_permissions(&pin, fs::Permissions::from_mode(0o600)).unwrap();
    let meta = fs::metadata(&pin).unwrap();
    // A user who already owns the files can use their owner bits, regardless
    // of the group. The handoff must not attempt a gratuitous chown.
    claim(&File::open(&share).unwrap(), meta.uid(), meta.gid() + 1).unwrap();
    assert_eq!(fs::metadata(&pin).unwrap().gid(), meta.gid());
    assert_eq!(fs::metadata(&pin).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(&proxy).unwrap().mode() & 0o777, 0o700);
    assert_eq!(
        fs::read_to_string(pin).unwrap(),
        "module github.com/Owner/pkg\n"
    );
}

#[test]
fn go_proxy_handoff_refuses_internal_links_without_touching_the_target() {
    let scratch = ScratchDir::new("guest-go-proxy-link");
    let share = scratch.join("cargo-home");
    let proxy = share.join("go-proxy");
    fs::create_dir_all(&proxy).unwrap();
    let target = scratch.join("target");
    fs::write(&target, b"outside the share").unwrap();
    let meta = fs::metadata(&target).unwrap();
    let share = File::open(share).unwrap();
    let link = proxy.join("link");
    for hard_link in [false, true] {
        if hard_link {
            fs::hard_link(&target, &link).unwrap();
        } else {
            symlink(&target, &link).unwrap();
        }
        let error = claim(&share, meta.uid() + 1, meta.gid() + 1).unwrap_err();
        assert_eq!(error.to_string(), "unsafe staged Go proxy");
        let after = fs::metadata(&target).unwrap();
        assert_eq!(
            (after.uid(), after.gid(), after.mode()),
            (meta.uid(), meta.gid(), meta.mode())
        );
        assert_eq!(fs::read(&target).unwrap(), b"outside the share");
        fs::remove_file(&link).unwrap();
    }
}
