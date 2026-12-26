use super::*;
use crate::Peer;
#[cfg(feature = "linux-root-tests")]
use std::ffi::CString;
use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::symlink},
};
#[cfg(feature = "linux-service-tests")]
use std::{os::unix::fs::MetadataExt, process::Command};

fn scratch(name: &str) -> PathBuf {
    let p = cortexkit_test_support::scratch_root()
        .join(format!("vm-helper-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn trust_refusal_names_the_exact_path_owner_and_mode() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let path = scratch("trust-diagnostic");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
    let metadata = std::fs::symlink_metadata(&path).unwrap();
    let error = fs::trusted(&path, &metadata).unwrap_err().0;
    assert!(error.contains(&format!("path={}", path.display())));
    assert!(error.contains(&format!("uid={}", metadata.uid())));
    assert!(error.contains(&format!("gid={}", metadata.gid())));
    assert!(error.contains("mode=0777"));
    assert!(error.contains("symlink=false"));
    std::fs::remove_dir(path).unwrap();
}

#[test]
fn trust_refusal_names_the_symlink_not_its_target() {
    let root = scratch("trust-link");
    let path = root.join("loader");
    symlink("real-loader", &path).unwrap();
    let metadata = std::fs::symlink_metadata(&path).unwrap();
    let error = fs::trusted(&path, &metadata).unwrap_err().0;
    assert!(error.contains(&format!("path={}", path.display())));
    assert!(error.contains("symlink=true"));
    assert!(error.contains("mode=0777"));
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(root).unwrap();
}
fn peer() -> Peer {
    Peer {
        uid: unsafe { libc::geteuid() },
        gid: unsafe { libc::getegid() },
    }
}

#[test]
fn fresh_boundary_is_private_and_existing_jail_is_refused() {
    use std::os::unix::fs::MetadataExt;
    let base = scratch("private-jail");
    let jail = base.join("job-0");
    create_boundary(&jail).unwrap();
    assert_eq!(std::fs::metadata(&jail).unwrap().mode() & 0o777, 0o700);
    std::fs::write(jail.join("canary"), "untouched").unwrap();
    assert!(create_boundary(&jail).is_err());
    assert_eq!(
        std::fs::read_to_string(jail.join("canary")).unwrap(),
        "untouched"
    );
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn beneath_refuses_parent_traversal() {
    let base = scratch("traversal");
    std::fs::create_dir(base.join("dir")).unwrap();
    std::fs::write(base.join("canary"), "untouched").unwrap();
    let dir = File::open(base.join("dir")).unwrap();
    assert!(fs::beneath(dir.as_raw_fd(), "../canary", libc::O_RDONLY, 0).is_err());
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn peer_credentials_and_agent_fd_transfer_use_real_unix_sockets() {
    let (mut helper, runner) = UnixStream::pair().unwrap();
    assert_eq!(server::peer(&helper).unwrap().uid, peer().uid);
    let (agent, mut guest) = UnixStream::pair().unwrap();
    server::send_response(
        &mut helper,
        crate::Response {
            reply: crate::Reply::Relay { fd_count: 1 },
            fds: vec![agent.into()],
        },
    )
    .unwrap();
    let mut bytes = [0u8; 256];
    let mut control = [0usize; 16];
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&control);
    use std::os::fd::FromRawFd;
    let (n, fd) = unsafe {
        let n = libc::recvmsg(runner.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
        assert!(n > 0);
        assert_eq!(msg.msg_flags & libc::MSG_CTRUNC, 0);
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        assert!(!cmsg.is_null());
        assert_eq!((*cmsg).cmsg_type, libc::SCM_RIGHTS);
        (n as usize, *(libc::CMSG_DATA(cmsg).cast::<i32>()))
    };
    assert!(std::str::from_utf8(&bytes[..n])
        .unwrap()
        .contains("\"fd_count\":1"));
    let mut received = unsafe { UnixStream::from_raw_fd(fd) };
    guest.write_all(b"agent").unwrap();
    let mut response = [0; 5];
    received.read_exact(&mut response).unwrap();
    assert_eq!(&response, b"agent");
}

#[test]
#[cfg(feature = "linux-root-tests")]
fn beneath_refuses_cross_device_mount() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let base = scratch("cross-device");
    let mount = base.join("mounted");
    std::fs::create_dir(&mount).unwrap();
    let target = CString::new(mount.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(
        unsafe {
            libc::mount(
                c"tmpfs".as_ptr(),
                target.as_ptr(),
                c"tmpfs".as_ptr(),
                0,
                std::ptr::null(),
            )
        },
        0
    );
    std::fs::write(mount.join("canary"), "untouched").unwrap();
    let dir = File::open(&base).unwrap();
    let refused = fs::beneath(dir.as_raw_fd(), "mounted/canary", libc::O_RDONLY, 0).is_err();
    fs::unmount(&mount).unwrap();
    std::fs::remove_dir_all(base).unwrap();
    assert!(refused);
}

#[test]
#[cfg(feature = "linux-service-tests")]
fn official_jailer_creates_documented_root() {
    assert_eq!(unsafe { libc::geteuid() }, 0);
    let jailer = std::env::var_os("MOTOR_VM_TEST_JAILER")
        .expect("set MOTOR_VM_TEST_JAILER to the official jailer");
    let fixture = std::env::var_os("MOTOR_VM_TEST_FIRECRACKER")
        .expect("set MOTOR_VM_TEST_FIRECRACKER to the static no-KVM fixture named firecracker");
    let base = scratch("jailer-layout");
    // The fixture writes /root-observed inside its root and exits. Verify the
    // artifact produced by jailer, not just the helper's path calculation.
    let status = Command::new(jailer)
        .args([
            "--id",
            "job-0",
            "--uid",
            "200000",
            "--gid",
            "200000",
            "--chroot-base-dir",
        ])
        .arg(&base)
        .arg("--exec-file")
        .arg(fixture)
        .status()
        .unwrap();
    assert!(status.success());
    let root = base.join("firecracker/job-0/root");
    assert!(root.join("firecracker").is_file());
    let observed = std::fs::read_to_string(root.join("root-observed")).unwrap();
    assert_eq!(observed, "uid=200000 gid=200000 root=/\n");
    assert_eq!(
        std::fs::metadata(root.join("root-observed")).unwrap().uid(),
        200000
    );
    std::fs::remove_dir_all(base).unwrap();
}
